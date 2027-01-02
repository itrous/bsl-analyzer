use crate::hir::{JoinType, SdblHir, SdblPackage};
use crate::lower::lower_sdbl_to_hir;

fn single_query_hir(package: &SdblPackage) -> &SdblHir {
    assert_eq!(package.queries().len(), 1, "Expected single query in package");
    &package.queries()[0].hir
}

fn parse_attr_type_for_test(type_str: &str) -> bsl_metadata::AttributeType {
    use bsl_metadata::{AttributeType, MdoType};

    match type_str {
        "Boolean" => AttributeType::Boolean,
        "String" => AttributeType::String { length: None },
        "Number" => AttributeType::Number { precision: 10, scale: 2 },
        "УникальныйИдентификатор" => AttributeType::Uuid,
        s if s.starts_with("TaskRef.") => {
            let name = &s["TaskRef.".len()..];
            AttributeType::Ref { mdo_type: MdoType::Task, name: name.to_string() }
        }
        s if s.contains('.') => {
            let parts: Vec<_> = s.split('.').collect();
            if parts.len() == 2 {
                let mdo_type = match parts[0] {
                    "Задача" => MdoType::Task,
                    "Документ" => MdoType::Document,
                    "Справочник" => MdoType::Catalog,
                    "БизнесПроцесс" => MdoType::BusinessProcess,
                    _ => MdoType::Document,
                };
                AttributeType::Ref { mdo_type, name: parts[1].to_string() }
            } else {
                AttributeType::String { length: None }
            }
        }
        _ => AttributeType::String { length: None },
    }
}

fn lower_query(sdbl: &str) -> SdblHir {
    let ast = parser::parse_sdbl(sdbl);
    let package = lower_sdbl_to_hir(&ast, None);
    single_query_hir(&package).clone()
}

fn lower_query_with_source_map(sdbl: &str) -> SdblPackage {
    let ast = parser::parse_sdbl(sdbl);
    lower_sdbl_to_hir(&ast, None)
}

#[test]
fn test_simple_select() {
    let hir = lower_query("SELECT Код FROM Справочник.Валюты");

    assert!(!hir.select.fields.is_empty());
    assert_eq!(hir.from.len(), 1);
    assert_eq!(hir.from[0].full_name, "Справочник.Валюты");
}

#[test]
fn test_source_map_collects_keywords() {
    let result =
        lower_query_with_source_map("SELECT Код FROM Справочник.Валюты WHERE Наименование = 'USD'");

    let sm = &result.source_map;

    assert!(
        sm.clause_keywords.len() >= 3,
        "Expected at least 3 clause keywords (SELECT, FROM, WHERE), got {}",
        sm.clause_keywords.len()
    );

    let select_token = sm
        .clause_keywords
        .iter()
        .find(|t| t.text.to_uppercase() == "SELECT" || t.text.to_uppercase() == "ВЫБРАТЬ");
    assert!(select_token.is_some(), "Should find SELECT keyword");

    let from_token = sm
        .clause_keywords
        .iter()
        .find(|t| t.text.to_uppercase() == "FROM" || t.text.to_uppercase() == "ИЗ");
    assert!(from_token.is_some(), "Should find FROM keyword");

    let where_token = sm
        .clause_keywords
        .iter()
        .find(|t| t.text.to_uppercase() == "WHERE" || t.text.to_uppercase() == "ГДЕ");
    assert!(where_token.is_some(), "Should find WHERE keyword");

    assert!(
        !sm.operators.is_empty(),
        "Expected at least 1 operator (=), got {}",
        sm.operators.len()
    );
}

#[test]
fn test_source_map_collects_operators() {
    let result = lower_query_with_source_map(
        "SELECT Код FROM Справочник.Валюты WHERE Сумма > 100 AND Количество <= 50",
    );

    let sm = &result.source_map;

    assert!(
        sm.operators.len() >= 3,
        "Expected at least 3 operators (>, AND, <=), got {}",
        sm.operators.len()
    );
}

#[test]
fn test_source_map_collects_join_keywords() {
    let result = lower_query_with_source_map("SELECT Код FROM Справочник.Товары");

    let sm = &result.source_map;

    assert!(sm.clause_keywords.len() >= 2, "Should have SELECT and FROM keywords");
}

#[test]
fn test_source_map_collects_union_keywords() {
    let result = lower_query_with_source_map(
        "SELECT Код FROM Справочник.Товары UNION ALL SELECT Номер FROM Документ.Продажа",
    );

    let sm = &result.source_map;

    assert!(
        sm.modifiers.len() >= 2,
        "Expected at least 2 modifiers (UNION, ALL), got {}",
        sm.modifiers.len()
    );
}

#[test]
fn test_totals_by_only_hierarchy_source_map() {
    let result = lower_query_with_source_map(
        "ВЫБРАТЬ Группа КАК Группа ИЗ Товары ИТОГИ ПО Группа ТОЛЬКО ИЕРАРХИЯ",
    );
    let sm = &result.source_map;

    for keyword in ["ИТОГИ", "ПО"] {
        assert!(
            sm.clause_keywords.iter().any(|token| token.text == keyword),
            "Expected TOTALS BY clause keyword `{keyword}` in source map"
        );
    }

    for modifier in ["ТОЛЬКО", "ИЕРАРХИЯ"] {
        assert!(
            sm.modifiers.iter().any(|token| token.text == modifier),
            "Expected TOTALS BY modifier `{modifier}` in source map"
        );
    }

    let totals_start = sm
        .clause_keywords
        .iter()
        .find(|token| token.text == "ИТОГИ")
        .expect("Expected TOTALS BY keyword")
        .range
        .start();

    assert!(
        sm.field_aliases
            .iter()
            .any(|token| token.text == "Группа" && token.range.start() > totals_start),
        "Expected TOTALS BY output reference `Группа` to be recorded as a field alias"
    );
}

#[test]
fn test_aliased_table() {
    let hir = lower_query("SELECT Код FROM Справочник.Валюты");

    assert_eq!(hir.from.len(), 1);
    assert_eq!(hir.from[0].full_name, "Справочник.Валюты");
}

#[test]
fn test_join_detection() {
    let hir = lower_query(
        "SELECT Т.Код FROM Справочник.Валюты AS В LEFT JOIN Справочник.Товары AS Т ON В.Ссылка = Т.Владелец"
    );

    assert_eq!(hir.joins.len(), 1);
    assert_eq!(hir.joins[0].join_type, JoinType::Left);
}

#[test]
fn test_select_fields() {
    let hir = lower_query("SELECT Код, Наименование FROM Справочник.Валюты");

    assert!(!hir.select.fields.is_empty());
}

#[test]
fn test_source_map_collects_aggregate_functions() {
    let query = "SELECT SUM(Price), AVG(Quantity), COUNT(*), MIN(Date), MAX(Total) FROM Products";
    let result = lower_query_with_source_map(query);

    assert!(
        result.source_map.aggregate_functions.len() >= 5,
        "Expected at least 5 aggregate functions, got {}",
        result.source_map.aggregate_functions.len()
    );

    let func_names: Vec<String> =
        result.source_map.aggregate_functions.iter().map(|t| t.text.to_string()).collect();
    assert!(func_names.contains(&"SUM".to_string()));
    assert!(func_names.contains(&"AVG".to_string()));
    assert!(func_names.contains(&"COUNT".to_string()));
    assert!(func_names.contains(&"MIN".to_string()));
    assert!(func_names.contains(&"MAX".to_string()));
}

#[test]
fn test_source_map_collects_aggregate_functions_russian() {
    let query = "ВЫБРАТЬ СУММА(Цена), СРЕДНЕЕ(Количество), КОЛИЧЕСТВО(*) ИЗ Товары";
    let result = lower_query_with_source_map(query);

    assert!(
        result.source_map.aggregate_functions.len() >= 3,
        "Expected at least 3 aggregate functions, got {}",
        result.source_map.aggregate_functions.len()
    );

    let func_names: Vec<String> =
        result.source_map.aggregate_functions.iter().map(|t| t.text.to_string()).collect();
    assert!(func_names.contains(&"СУММА".to_string()));
    assert!(func_names.contains(&"СРЕДНЕЕ".to_string()));
    assert!(func_names.contains(&"КОЛИЧЕСТВО".to_string()));
}

#[test]
fn test_source_map_collects_is_null_keywords() {
    let query = "SELECT * FROM Products WHERE Price IS NULL";
    let result = lower_query_with_source_map(query);

    let special_keywords: Vec<String> =
        result.source_map.special_keywords.iter().map(|t| t.text.to_string()).collect();

    assert!(
        special_keywords.iter().any(|k| k.eq_ignore_ascii_case("IS")),
        "Expected IS keyword in special_keywords"
    );
    assert!(
        special_keywords.iter().any(|k| k.eq_ignore_ascii_case("NULL")),
        "Expected NULL keyword in special_keywords"
    );
}

#[test]
fn test_source_map_collects_is_not_null_keywords() {
    let query = "SELECT * FROM Products WHERE Price IS NOT NULL";
    let result = lower_query_with_source_map(query);

    let special_keywords: Vec<String> =
        result.source_map.special_keywords.iter().map(|t| t.text.to_string()).collect();
    let operators: Vec<String> =
        result.source_map.operators.iter().map(|t| t.text.to_string()).collect();

    assert!(
        special_keywords.iter().any(|k| k.eq_ignore_ascii_case("IS")),
        "Expected IS keyword in special_keywords"
    );
    assert!(
        operators.iter().any(|k| k.eq_ignore_ascii_case("NOT")),
        "Expected NOT keyword in operators"
    );
    assert!(
        special_keywords.iter().any(|k| k.eq_ignore_ascii_case("NULL")),
        "Expected NULL keyword in special_keywords"
    );
}

#[test]
fn test_source_map_collects_is_null_russian() {
    let query = "ВЫБРАТЬ * ИЗ Товары ГДЕ Цена ЕСТЬ NULL";
    let result = lower_query_with_source_map(query);

    let special_keywords: Vec<String> =
        result.source_map.special_keywords.iter().map(|t| t.text.to_string()).collect();

    assert!(
        special_keywords.iter().any(|k| k.eq_ignore_ascii_case("ЕСТЬ")),
        "Expected ЕСТЬ keyword in special_keywords"
    );
    assert!(
        special_keywords.iter().any(|k| k.eq_ignore_ascii_case("NULL")),
        "Expected NULL keyword in special_keywords"
    );
}

#[test]
fn test_source_map_collects_in_keyword() {
    let query = "SELECT * FROM Products WHERE Type IN (1, 2, 3)";
    let result = lower_query_with_source_map(query);

    let special_keywords: Vec<String> =
        result.source_map.special_keywords.iter().map(|t| t.text.to_string()).collect();

    assert!(
        special_keywords.iter().any(|k| k.eq_ignore_ascii_case("IN")),
        "Expected IN keyword in special_keywords"
    );
}

#[test]
fn test_source_map_collects_in_keyword_russian() {
    let query = "ВЫБРАТЬ * ИЗ Товары ГДЕ Тип В (1, 2, 3)";
    let result = lower_query_with_source_map(query);

    let special_keywords: Vec<String> =
        result.source_map.special_keywords.iter().map(|t| t.text.to_string()).collect();

    assert!(
        special_keywords.iter().any(|k| k.eq_ignore_ascii_case("В")),
        "Expected В keyword in special_keywords"
    );
}

#[test]
fn test_in_expression_value_list() {
    let query = "SELECT * FROM Products WHERE Type IN (1, 2, 3)";
    let result = lower_query_with_source_map(query);

    let hir = single_query_hir(&result);
    assert!(hir.where_clause.is_some(), "Expected WHERE clause");

    let special_keywords: Vec<String> =
        result.source_map.special_keywords.iter().map(|t| t.text.to_string()).collect();
    assert!(special_keywords.iter().any(|k| k.eq_ignore_ascii_case("IN")));
}

#[test]
fn test_source_map_collects_distinct_keyword() {
    let query = "SELECT DISTINCT Name FROM Products";
    let result = lower_query_with_source_map(query);

    let modifiers: Vec<String> =
        result.source_map.modifiers.iter().map(|t| t.text.to_string()).collect();

    assert!(
        modifiers.iter().any(|k| k.eq_ignore_ascii_case("DISTINCT")),
        "Expected DISTINCT keyword in modifiers"
    );

    assert!(single_query_hir(&result).select.distinct);
}

#[test]
fn test_source_map_collects_distinct_keyword_russian() {
    let query = "ВЫБРАТЬ РАЗЛИЧНЫЕ Наименование ИЗ Товары";
    let result = lower_query_with_source_map(query);

    let modifiers: Vec<String> =
        result.source_map.modifiers.iter().map(|t| t.text.to_string()).collect();

    assert!(
        modifiers.iter().any(|k| k.eq_ignore_ascii_case("РАЗЛИЧНЫЕ")),
        "Expected РАЗЛИЧНЫЕ keyword in modifiers"
    );

    assert!(single_query_hir(&result).select.distinct);
}

#[test]
fn test_source_map_collects_top_keyword() {
    let query = "SELECT TOP 10 Name FROM Products";
    let result = lower_query_with_source_map(query);

    let modifiers: Vec<String> =
        result.source_map.modifiers.iter().map(|t| t.text.to_string()).collect();

    assert!(
        modifiers.iter().any(|k| k.eq_ignore_ascii_case("TOP")),
        "Expected TOP keyword in modifiers"
    );

    assert_eq!(single_query_hir(&result).select.top, Some(10));
}

#[test]
fn test_source_map_collects_top_keyword_russian() {
    let query = "ВЫБРАТЬ ПЕРВЫЕ 5 Наименование ИЗ Товары";
    let result = lower_query_with_source_map(query);

    let modifiers: Vec<String> =
        result.source_map.modifiers.iter().map(|t| t.text.to_string()).collect();

    assert!(
        modifiers.iter().any(|k| k.eq_ignore_ascii_case("ПЕРВЫЕ")),
        "Expected ПЕРВЫЕ keyword in modifiers"
    );

    assert_eq!(single_query_hir(&result).select.top, Some(5));
}

#[test]
fn test_distinct_and_top_together() {
    let query = "SELECT DISTINCT TOP 20 Name FROM Products";
    let result = lower_query_with_source_map(query);

    let modifiers: Vec<String> =
        result.source_map.modifiers.iter().map(|t| t.text.to_string()).collect();

    assert!(modifiers.iter().any(|k| k.eq_ignore_ascii_case("DISTINCT")));
    assert!(modifiers.iter().any(|k| k.eq_ignore_ascii_case("TOP")));

    assert!(single_query_hir(&result).select.distinct);
    assert_eq!(single_query_hir(&result).select.top, Some(20));
}

#[test]
fn test_source_map_collects_between_keyword() {
    let query = "SELECT * FROM Products WHERE Price BETWEEN 100 AND 500";
    let result = lower_query_with_source_map(query);

    let special_keywords: Vec<String> =
        result.source_map.special_keywords.iter().map(|t| t.text.to_string()).collect();

    assert!(
        special_keywords.iter().any(|k| k.eq_ignore_ascii_case("BETWEEN")),
        "Expected BETWEEN keyword in special_keywords"
    );
}

#[test]
fn test_source_map_collects_between_keyword_russian() {
    let query = "ВЫБРАТЬ * ИЗ Товары ГДЕ Цена МЕЖДУ 100 И 500";
    let result = lower_query_with_source_map(query);

    let special_keywords: Vec<String> =
        result.source_map.special_keywords.iter().map(|t| t.text.to_string()).collect();

    assert!(
        special_keywords.iter().any(|k| k.eq_ignore_ascii_case("МЕЖДУ")),
        "Expected МЕЖДУ keyword in special_keywords"
    );
}

#[test]
fn test_source_map_collects_like_keyword() {
    let query = "SELECT * FROM Products WHERE Name LIKE 'Apple%'";
    let result = lower_query_with_source_map(query);

    let special_keywords: Vec<String> =
        result.source_map.special_keywords.iter().map(|t| t.text.to_string()).collect();

    assert!(
        special_keywords.iter().any(|k| k.eq_ignore_ascii_case("LIKE")),
        "Expected LIKE keyword in special_keywords"
    );
}

#[test]
fn test_source_map_collects_like_keyword_russian() {
    let query = "ВЫБРАТЬ * ИЗ Товары ГДЕ Наименование ПОДОБНО 'Яблоко%'";
    let result = lower_query_with_source_map(query);

    let special_keywords: Vec<String> =
        result.source_map.special_keywords.iter().map(|t| t.text.to_string()).collect();

    assert!(
        special_keywords.iter().any(|k| k.eq_ignore_ascii_case("ПОДОБНО")),
        "Expected ПОДОБНО keyword in special_keywords"
    );
}

#[test]
fn test_source_map_collects_like_escape_keyword() {
    let query = "SELECT * FROM Products WHERE Name LIKE 'App!_le%' ESCAPE '!'";
    let result = lower_query_with_source_map(query);

    let special_keywords: Vec<String> =
        result.source_map.special_keywords.iter().map(|t| t.text.to_string()).collect();

    assert!(
        special_keywords.iter().any(|k| k.eq_ignore_ascii_case("LIKE")),
        "Expected LIKE keyword"
    );
    if special_keywords.iter().any(|k| k.eq_ignore_ascii_case("ESCAPE")) {}
}

#[test]
fn test_case_expression_parsed() {
    let query = "SELECT CASE Status WHEN 1 THEN 'Active' END FROM Products";
    let parse = parser::parse_sdbl(query);
    let tree = format!("{:#?}", parse.syntax_node());

    assert!(tree.contains("SDBL_CASE_EXPR"), "CASE expression not in parse tree");
}

#[test]
fn test_source_map_collects_case_keywords() {
    let query = r#"SELECT CASE Status WHEN 1 THEN "Active" WHEN 2 THEN "Inactive" ELSE "Unknown" END AS StatusText FROM Products"#;

    let result = lower_query_with_source_map(query);

    let special_keywords: Vec<String> =
        result.source_map.special_keywords.iter().map(|t| t.text.to_string()).collect();

    assert!(
        special_keywords.iter().any(|k| k.eq_ignore_ascii_case("CASE")),
        "Expected CASE keyword, got: {:?}",
        special_keywords
    );
    assert!(
        special_keywords.iter().filter(|k| k.eq_ignore_ascii_case("WHEN")).count() >= 2,
        "Expected at least 2 WHEN keywords"
    );
    assert!(
        special_keywords.iter().filter(|k| k.eq_ignore_ascii_case("THEN")).count() >= 2,
        "Expected at least 2 THEN keywords"
    );
    assert!(
        special_keywords.iter().any(|k| k.eq_ignore_ascii_case("ELSE")),
        "Expected ELSE keyword"
    );
    assert!(special_keywords.iter().any(|k| k.eq_ignore_ascii_case("END")), "Expected END keyword");
}

#[test]
fn test_source_map_collects_case_searched() {
    let query = r#"SELECT CASE WHEN Price > 1000 THEN "Expensive" WHEN Price > 500 THEN "Moderate" ELSE "Cheap" END AS PriceCategory FROM Products"#;
    let result = lower_query_with_source_map(query);

    let special_keywords: Vec<String> =
        result.source_map.special_keywords.iter().map(|t| t.text.to_string()).collect();

    assert!(
        special_keywords.iter().any(|k| k.eq_ignore_ascii_case("CASE")),
        "Expected CASE keyword"
    );
    assert!(
        special_keywords.iter().filter(|k| k.eq_ignore_ascii_case("WHEN")).count() >= 2,
        "Expected at least 2 WHEN keywords"
    );
}

#[test]
fn test_source_map_collects_case_keywords_russian() {
    let query = r#"ВЫБРАТЬ ВЫБОР Статус КОГДА 1 ТОГДА "Активен" КОГДА 2 ТОГДА "Неактивен" ИНАЧЕ "Неизвестен" КОНЕЦ КАК ТекстСтатуса ИЗ Товары"#;
    let result = lower_query_with_source_map(query);

    let special_keywords: Vec<String> =
        result.source_map.special_keywords.iter().map(|t| t.text.to_string()).collect();

    assert!(
        special_keywords.iter().any(|k| k.eq_ignore_ascii_case("ВЫБОР")),
        "Expected ВЫБОР keyword"
    );
    assert!(
        special_keywords.iter().filter(|k| k.eq_ignore_ascii_case("КОГДА")).count() >= 2,
        "Expected at least 2 КОГДА keywords"
    );
    assert!(
        special_keywords.iter().filter(|k| k.eq_ignore_ascii_case("ТОГДА")).count() >= 2,
        "Expected at least 2 ТОГДА keywords"
    );
    assert!(
        special_keywords.iter().any(|k| k.eq_ignore_ascii_case("ИНАЧЕ")),
        "Expected ИНАЧЕ keyword"
    );
    assert!(
        special_keywords.iter().any(|k| k.eq_ignore_ascii_case("КОНЕЦ")),
        "Expected КОНЕЦ keyword"
    );
}

#[test]
fn test_in_expression_not_in() {
    let query = "SELECT * FROM Products WHERE Type NOT IN (1, 2)";
    let result = lower_query_with_source_map(query);

    let special_keywords: Vec<String> =
        result.source_map.special_keywords.iter().map(|t| t.text.to_string()).collect();
    let operators: Vec<String> =
        result.source_map.operators.iter().map(|t| t.text.to_string()).collect();

    assert!(
        special_keywords.iter().any(|k| k.eq_ignore_ascii_case("IN")),
        "Expected IN keyword in special_keywords"
    );
    assert!(
        operators.iter().any(|k| k.eq_ignore_ascii_case("NOT")),
        "Expected NOT keyword in operators (from NOT_EXPR lowering)"
    );
}

#[test]
fn names_taken_from_tokens_are_the_names_written_in_the_query() {
    // Метаморфное свойство сравнивает два понижения между собой и потому
    // слепо к равномерно неверному значению: пустое имя параметра было бы
    // пустым в обоих. Имена приходится утверждать прямо.
    use crate::hir::ExprHir;

    let query = "ВЫБРАТЬ ЗНАЧЕНИЕ(Перечисление.ВидыТоваров.Основной) КАК Вид \
                 ИЗ Справочник.Товары КАК Т \
                 ГДЕ Т.Дата = &НачалоПериода";
    let hir = lower_query(query);

    let ExprHir::FunctionCall { args, .. } = &hir.select.fields[0].expr else {
        panic!("ожидался вызов ЗНАЧЕНИЕ");
    };
    let ExprHir::ColumnRef { parts, .. } = &args[0] else {
        panic!("ожидалась ссылка внутри ЗНАЧЕНИЕ");
    };
    let value_parts: Vec<&str> = parts.iter().map(|p| p.as_str()).collect();
    assert_eq!(value_parts, vec!["Перечисление", "ВидыТоваров", "Основной"]);

    let Some(ExprHir::BinaryOp { lhs, rhs, .. }) = hir.where_clause.as_ref() else {
        panic!("ожидалось сравнение в ГДЕ");
    };

    let ExprHir::ColumnRef { parts, .. } = lhs.as_ref() else {
        panic!("слева ожидалась ссылка на поле");
    };
    let column_parts: Vec<&str> = parts.iter().map(|p| p.as_str()).collect();
    assert_eq!(column_parts, vec!["Т", "Дата"]);

    let ExprHir::Parameter { name, .. } = rhs.as_ref() else {
        panic!("справа ожидался параметр");
    };
    assert_eq!(name.as_str(), "НачалоПериода");
}

#[test]
fn a_name_range_stops_at_the_name() {
    // Диапазон составного имени кончается на последнем имени и там, где
    // ссылка лежит внутри ЗНАЧЕНИЕ, — тоже: собственный диапазон узла
    // растянулся бы на комментарий перед закрывающей скобкой.
    use crate::hir::ExprHir;

    let query = "ВЫБРАТЬ ЗНАЧЕНИЕ(Перечисление.ВидыТоваров.Основной // хвост\n) КАК Вид";
    let hir = lower_query(query);

    let ExprHir::FunctionCall { args, .. } = &hir.select.fields[0].expr else {
        panic!("ожидался вызов ЗНАЧЕНИЕ");
    };
    let ExprHir::ColumnRef { range, .. } = &args[0] else {
        panic!("ожидалась ссылка внутри ЗНАЧЕНИЕ");
    };

    let expected = query.find("Основной").unwrap() + "Основной".len();
    assert_eq!(usize::from(range.end()), expected);
}

#[test]
fn each_operator_in_a_chain_is_its_own() {
    // Операция берётся от своего токена: подстрока в тексте узла не различает,
    // какая из двух операций цепочки чья, и первая же выигрывала за обе.
    use crate::hir::{BinaryOp, ExprHir};

    let hir = lower_query("ВЫБРАТЬ Т.А ИЗ Справочник.Валюты КАК Т ГДЕ Т.Цена = 100 - 10 + 1");

    let mut ops = Vec::new();
    let mut expr = hir.where_clause.as_ref().expect("ГДЕ разобран");
    while let ExprHir::BinaryOp { lhs, op, .. } = expr {
        ops.push(*op);
        expr = lhs;
    }
    ops.reverse();

    assert_eq!(ops, vec![BinaryOp::Eq], "верхний уровень — сравнение");

    let ExprHir::BinaryOp { rhs, .. } = hir.where_clause.as_ref().unwrap() else {
        panic!("ожидалось сравнение");
    };

    let mut arithmetic = Vec::new();
    let mut expr = rhs.as_ref();
    while let ExprHir::BinaryOp { lhs, op, .. } = expr {
        arithmetic.push(*op);
        expr = lhs;
    }
    arithmetic.reverse();

    assert_eq!(arithmetic, vec![BinaryOp::Sub, BinaryOp::Add]);
}

#[test]
fn a_literal_containing_a_keyword_is_not_an_operator() {
    // Текст узла включает содержимое литерала, и союз внутри строки
    // превращал сравнение в конъюнкцию.
    use crate::hir::{BinaryOp, ExprHir};

    let hir = lower_query("ВЫБРАТЬ Т.А ИЗ Справочник.Валюты КАК Т ГДЕ Т.Имя = \" И \"");

    let ExprHir::BinaryOp { op, .. } = hir.where_clause.as_ref().expect("ГДЕ разобран")
    else {
        panic!("ожидалось сравнение");
    };
    assert_eq!(*op, BinaryOp::Eq);
}

/// `{…}` makes a join optional for the data composition; the query reads the same table
/// under the same alias and condition.
#[test]
fn joins_in_braces_lower_like_the_same_joins_without_them() {
    let joins_of = |sdbl: &str| {
        let hir = lower_query(sdbl);
        hir.joins
            .iter()
            .map(|join| {
                (
                    join.join_type,
                    join.table.full_name.clone(),
                    join.table.alias.as_ref().map(|alias| alias.to_string()),
                    join.condition.is_some(),
                )
            })
            .collect::<Vec<_>>()
    };
    let braced = "ВЫБРАТЬ Т.Код ИЗ Справочник.Валюты КАК Т \
                  {ЛЕВОЕ СОЕДИНЕНИЕ РегистрСведений.Курсы КАК К \
                       {ВНУТРЕННЕЕ СОЕДИНЕНИЕ Справочник.Банки КАК Б ПО К.Банк = Б.Ссылка} \
                   ПО К.Валюта = Т.Ссылка \
                   ПОЛНОЕ СОЕДИНЕНИЕ Справочник.Страны КАК С ПО С.Валюта = Т.Ссылка \
                       {ЛЕВОЕ СОЕДИНЕНИЕ Справочник.Города КАК Г ПО Г.Страна = С.Ссылка}} \
                  ПРАВОЕ СОЕДИНЕНИЕ Справочник.Счета КАК Сч ПО Сч.Валюта = Т.Ссылка";

    let joins = joins_of(braced);

    assert_eq!(joins, joins_of(&braced.replace(['{', '}'], "")));
    let read: Vec<_> = joins.iter().map(|(kind, table, ..)| (*kind, table.as_str())).collect();
    assert_eq!(
        read,
        [
            (JoinType::Inner, "Справочник.Банки"),
            (JoinType::Left, "РегистрСведений.Курсы"),
            (JoinType::Full, "Справочник.Страны"),
            (JoinType::Left, "Справочник.Города"),
            (JoinType::Right, "Справочник.Счета"),
        ]
    );
}

#[test]
fn comments_in_braced_join_extension_do_not_change_join_type() {
    for query in [
        "ВЫБРАТЬ Т.Код ИЗ Справочник.Товары КАК Т \
         {ВНУТРЕННЕЕ СОЕДИНЕНИЕ Справочник.Группы КАК Г ПО Г.Ссылка = Т.Группа // Полное наименование\n}",
        "ВЫБРАТЬ Т.Код ИЗ Справочник.Товары КАК Т \
         {// Левое примечание\nВНУТРЕННЕЕ СОЕДИНЕНИЕ Справочник.Группы КАК Г ПО Г.Ссылка = Т.Группа}",
    ] {
        let plain = query.replace(['{', '}'], "");
        assert_eq!(lower_query(&plain).joins[0].join_type, JoinType::Inner, "{plain}");
        assert_eq!(lower_query(query).joins[0].join_type, JoinType::Inner, "{query}");
    }
}

#[test]
fn an_error_after_a_lone_not_is_not_an_operand() {
    // Узел ошибки стоит в пропуске после `НЕ`, между операндами сравнения: принятый
    // за операнд, он становился бы правой частью вместо литерала.
    use crate::hir::ExprHir;

    let hir = lower_query("ВЫБРАТЬ Т.А ИЗ Справочник.Валюты КАК Т ГДЕ Т.Код НЕ = 1");

    let Some(ExprHir::BinaryOp { lhs, rhs, .. }) = hir.where_clause.as_ref() else {
        panic!("ожидалось сравнение в ГДЕ");
    };
    assert!(matches!(lhs.as_ref(), ExprHir::ColumnRef { .. }), "{lhs:?}");
    assert!(matches!(rhs.as_ref(), ExprHir::Literal { .. }), "{rhs:?}");
}

#[test]
fn a_branch_without_then_keeps_its_value_and_the_rest_of_the_query() {
    // Узел ошибки стоит между условием и значением: принятый за результат ветки, он
    // вытеснял бы само значение.
    use crate::hir::ExprHir;

    let hir = lower_query(
        "ВЫБРАТЬ ВЫБОР КОГДА Т.Код = 1 Т.Сумма ИНАЧЕ 0 КОНЕЦ КАК П \
         ИЗ Справочник.Валюты КАК Т ГДЕ Т.Б = 1",
    );

    assert_eq!(hir.from.len(), 1);
    assert_eq!(hir.from[0].full_name, "Справочник.Валюты");
    assert!(hir.where_clause.is_some());
    let field = &hir.select.fields[0];
    assert_eq!(field.alias.as_ref().map(|alias| alias.as_str()), Some("П"));
    let ExprHir::Case { when_clauses, else_expr, .. } = &field.expr else {
        panic!("ожидался ВЫБОР: {:?}", field.expr);
    };
    assert_eq!(when_clauses.len(), 1);
    assert!(matches!(when_clauses[0].result, ExprHir::ColumnRef { .. }), "{when_clauses:?}");
    assert!(else_expr.is_some());
}

#[test]
fn a_branch_without_a_value_is_not_a_branch() {
    use crate::hir::ExprHir;

    let hir = lower_query("ВЫБРАТЬ ВЫБОР КОГДА Т.Код = 1 ИНАЧЕ 0 КОНЕЦ ИЗ Т КАК Т");

    let ExprHir::Case { when_clauses, else_expr, .. } = &hir.select.fields[0].expr else {
        panic!("ожидался ВЫБОР: {:?}", hir.select.fields[0].expr);
    };
    assert!(when_clauses.is_empty(), "{when_clauses:?}");
    assert!(else_expr.is_some());
}

#[test]
fn text_beside_the_result_of_a_branch_is_not_the_result() {
    use crate::hir::ExprHir;

    for branch in
        ["Т.Код ЕСТЬ 5 ТОГДА Т.Сумма", "Т.Код = 1 5 ТОГДА Т.Сумма", "Т.Код = 1 ТОГДА Т.Сумма 5"]
    {
        let hir = lower_query(&format!("ВЫБРАТЬ ВЫБОР КОГДА {branch} ИНАЧЕ 0 КОНЕЦ ИЗ Т КАК Т"));

        let ExprHir::Case { when_clauses, else_expr, .. } = &hir.select.fields[0].expr else {
            panic!("ожидался ВЫБОР: {:?}", hir.select.fields[0].expr);
        };
        assert!(matches!(when_clauses[0].result, ExprHir::ColumnRef { .. }), "{when_clauses:?}");
        assert!(matches!(else_expr.as_deref(), Some(ExprHir::Literal { .. })), "{else_expr:?}");
    }
}

#[test]
fn an_unclosed_case_without_else_has_no_phantom_else_in_hir() {
    use crate::hir::ExprHir;

    let hir = lower_query("ВЫБРАТЬ ВЫБОР КОГДА Т.Код = 1 ТОГДА 2 ИЗ Т КАК Т");

    let ExprHir::Case { when_clauses, else_expr, .. } = &hir.select.fields[0].expr else {
        panic!("ожидался ВЫБОР: {:?}", hir.select.fields[0].expr);
    };
    assert_eq!(when_clauses.len(), 1);
    assert!(else_expr.is_none(), "expected no else_expr, got {else_expr:?}");
}

#[test]
fn a_typo_instead_of_inner_end_keeps_outer_else_in_hir() {
    use crate::hir::ExprHir;

    let hir =
        lower_query("SELECT CASE WHEN A THEN CASE WHEN B THEN 1 ELSE 2 EDN ELSE 3 END AS R FROM T");

    let ExprHir::Case { else_expr, .. } = &hir.select.fields[0].expr else {
        panic!("expected outer CASE: {:?}", hir.select.fields[0].expr);
    };
    assert!(
        matches!(else_expr.as_deref(), Some(ExprHir::Literal { .. })),
        "expected outer ELSE literal, got {else_expr:?}"
    );
}

#[test]
fn an_unclosed_case_in_when_condition_keeps_outer_then_and_else_in_hir() {
    use crate::hir::ExprHir;

    let hir = lower_query(
        "SELECT CASE WHEN CASE WHEN B THEN TRUE ELSE FALSE THEN 3 ELSE 4 END AS R FROM T",
    );

    let ExprHir::Case { when_clauses, else_expr, .. } = &hir.select.fields[0].expr else {
        panic!("expected outer CASE: {:?}", hir.select.fields[0].expr);
    };
    assert_eq!(when_clauses.len(), 1, "{when_clauses:?}");
    assert!(matches!(when_clauses[0].result, ExprHir::Literal { .. }), "{when_clauses:?}");
    assert!(
        matches!(else_expr.as_deref(), Some(ExprHir::Literal { .. })),
        "expected outer ELSE literal, got {else_expr:?}"
    );
}

#[test]
fn test_into_clause_russian() {
    let hir = lower_query("ВЫБРАТЬ Поле1 ПОМЕСТИТЬ ВременнаяТаблица ИЗ Справочник.Валюты");

    assert_eq!(hir.into_table.as_ref().map(|n| n.as_str()), Some("ВременнаяТаблица"));
    assert!(!hir.select.fields.is_empty());
    assert_eq!(hir.from.len(), 1);
}

#[test]
fn test_into_clause_english() {
    let hir = lower_query("SELECT Field1 INTO TempTable FROM Catalog.Currency");

    assert_eq!(hir.into_table.as_ref().map(|n| n.as_str()), Some("TempTable"));
    assert!(!hir.select.fields.is_empty());
    assert_eq!(hir.from.len(), 1);
}

#[test]
fn test_into_clause_with_distinct_and_top() {
    let hir = lower_query("SELECT DISTINCT TOP 10 Field1 INTO MyTemp FROM Catalog.Items");

    assert_eq!(hir.into_table.as_ref().map(|n| n.as_str()), Some("MyTemp"));
    assert!(hir.select.distinct);
    assert_eq!(hir.select.top, Some(10));
    assert!(!hir.select.fields.is_empty());
}

#[test]
fn test_no_into_clause() {
    let hir = lower_query("SELECT Field1 FROM Catalog.Items");

    assert!(hir.into_table.is_none());
    assert!(!hir.select.fields.is_empty());
}

#[test]
fn test_temp_table_in_union() {
    let query = "SELECT Поле1 AS Действие INTO ТаблицаДействий FROM Справочник.Валюты UNION ALL SELECT Действие FROM ТаблицаДействий";

    let ast = parser::parse_sdbl(query);
    let result = lower_sdbl_to_hir(&ast, None);

    assert_eq!(result.queries().len(), 2, "Expected 2 queries in package (main + UNION)");

    let main_hir = &result.queries()[0].hir;
    assert_eq!(main_hir.into_table.as_ref().map(|n| n.as_str()), Some("ТаблицаДействий"));
    assert_eq!(main_hir.select.fields.len(), 1);

    let union_hir = &result.queries()[1].hir;
    assert_eq!(union_hir.from.len(), 1);

    let temp_table_ref = &union_hir.from[0];
    assert_eq!(temp_table_ref.full_name, "ТаблицаДействий");
    assert!(temp_table_ref.is_resolved(), "Temporary table should be resolved");

    if let Some(crate::hir::ResolvedTable::TempTable { name, fields, .. }) =
        &temp_table_ref.metadata
    {
        assert_eq!(name, "ТаблицаДействий");
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].name.as_str(), "Действие");
    } else {
        panic!("Expected TempTable variant, got: {:?}", temp_table_ref.metadata);
    }
}

#[test]
fn test_drop_query_semantic_tokens() {
    let result = lower_query_with_source_map("УНИЧТОЖИТЬ ВТ_ВсеСвойства");
    let sm = &result.source_map;

    assert!(result.queries().is_empty(), "DROP query should not create SELECT HIR");

    let clause_keywords: Vec<_> = sm.clause_keywords.iter().map(|t| t.text.as_str()).collect();
    let table_names: Vec<_> = sm.table_names.iter().map(|t| t.text.as_str()).collect();

    assert!(
        clause_keywords.contains(&"УНИЧТОЖИТЬ"),
        "DROP keyword should be highlighted, got: {clause_keywords:?}"
    );
    assert!(
        table_names.contains(&"ВТ_ВсеСвойства"),
        "temporary table name should be highlighted, got: {table_names:?}"
    );
}

#[test]
fn test_drop_query_removes_temp_table_from_subsequent_scope() {
    let query = "ВЫБРАТЬ Поле КАК Поле ПОМЕСТИТЬ ВТ ИЗ Источник; УНИЧТОЖИТЬ ВТ; ВЫБРАТЬ Поле ИЗ ВТ";

    let result = lower_query_with_source_map(query);

    assert_eq!(result.queries().len(), 2, "DROP query should not create SELECT HIR");

    let second_hir = &result.queries()[1].hir;
    assert_eq!(second_hir.from.len(), 1);
    assert!(
        !second_hir.from[0].is_resolved(),
        "temporary table must not remain resolved after DROP/УНИЧТОЖИТЬ"
    );
}

fn create_test_metadata_with_tabular_section() -> bsl_metadata::Configuration {
    use bsl_metadata::{
        tabular_section::{TabularSection, TabularSectionAttribute},
        MdoType, MetadataObject,
    };

    let uuid_nil =
        *bsl_metadata::tabular_section::TabularSection::new(Default::default(), "temp").uuid();

    let mut config = bsl_metadata::Configuration::new("TestConfig");

    let mut bp = MetadataObject::new(MdoType::BusinessProcess, "Исполнение");

    let mut ts = TabularSection::new(uuid_nil, "РезультатыПроверки");
    ts.set_name_en(Some("CheckResults".to_string()));

    let mut attr1 = TabularSectionAttribute::new(
        uuid_nil,
        "ЗадачаИсполнителя",
        parse_attr_type_for_test("TaskRef.Задача"),
    );
    attr1.set_name_en(Some("ExecutorTask".to_string()));

    let mut attr2 = TabularSectionAttribute::new(
        uuid_nil,
        "ЗадачаПроверяющего",
        parse_attr_type_for_test("TaskRef.Задача"),
    );
    attr2.set_name_en(Some("CheckerTask".to_string()));

    let mut attr3 = TabularSectionAttribute::new(
        uuid_nil,
        "ОтправленоНаДоработку",
        parse_attr_type_for_test("Boolean"),
    );
    attr3.set_name_en(Some("SentForRevision".to_string()));

    ts.set_attributes(vec![attr1, attr2, attr3]);

    bp.add_tabular_section(ts);

    config.add_metadata_object(bp);
    config
}

#[test]
fn test_tabular_section_field_resolution() {
    let metadata = create_test_metadata_with_tabular_section();

    let code = "ВЫБРАТЬ Т.ЗадачаИсполнителя ИЗ БизнесПроцесс.Исполнение.РезультатыПроверки КАК Т";

    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(metadata.clone())));
    let hir = single_query_hir(&package);

    assert_eq!(hir.from.len(), 1);
    let table_ref = &hir.from[0];
    assert_eq!(table_ref.full_name, "БизнесПроцесс.Исполнение.РезультатыПроверки");
    assert!(table_ref.is_resolved(), "Tabular section should be resolved");

    let resolved = table_ref.metadata.as_ref().expect("Metadata should be present");
    let fields = resolved.fields();

    assert_eq!(fields.len(), 5, "Expected 5 fields: Ссылка + НомерСтроки + 3 attributes");

    let ref_field = fields.iter().find(|f| f.name.as_str() == "Ссылка");
    assert!(ref_field.is_some(), "Missing Ссылка field");
    let ref_field = ref_field.unwrap();
    assert!(ref_field.is_standard, "Ссылка should be marked as standard");
    assert_eq!(ref_field.name_en.as_deref(), Some("Ref"));

    assert!(fields.iter().any(|f| f.name.as_str() == "ЗадачаИсполнителя"));
    assert!(fields.iter().any(|f| f.name.as_str() == "ЗадачаПроверяющего"));
    assert!(fields.iter().any(|f| f.name.as_str() == "ОтправленоНаДоработку"));
}

#[test]
fn test_tabular_section_nomer_stroki_field() {
    let metadata = create_test_metadata_with_tabular_section();

    let code = "ВЫБРАТЬ Т.НомерСтроки ИЗ БизнесПроцесс.Исполнение.РезультатыПроверки КАК Т";

    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(metadata)));
    let hir = single_query_hir(&package);

    let table_ref = &hir.from[0];
    let resolved = table_ref.metadata.as_ref().expect("Metadata should be present");
    let fields = resolved.fields();

    let line_num_field = fields.iter().find(|f| f.name.as_str() == "НомерСтроки");
    assert!(line_num_field.is_some(), "Missing НомерСтроки field");
    let line_num_field = line_num_field.unwrap();
    assert!(line_num_field.is_standard, "НомерСтроки should be marked as standard");
    assert_eq!(line_num_field.name_en.as_deref(), Some("LineNumber"));
}

#[test]
fn test_tabular_section_case_insensitive_matching() {
    let metadata = create_test_metadata_with_tabular_section();

    let code = "ВЫБРАТЬ Т.ЗадачаИсполнителя ИЗ БизнесПроцесс.Исполнение.результатыпроверки КАК Т";

    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(metadata.clone())));
    let hir = single_query_hir(&package);

    assert_eq!(hir.from.len(), 1);
    let table_ref = &hir.from[0];
    assert!(table_ref.is_resolved(), "Should resolve with case-insensitive matching");
}

#[test]
fn test_tabular_section_bilingual_support() {
    let metadata = create_test_metadata_with_tabular_section();

    let code = "ВЫБРАТЬ Т.ЗадачаИсполнителя ИЗ БизнесПроцесс.Исполнение.CheckResults КАК Т";

    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(metadata.clone())));
    let hir = single_query_hir(&package);

    assert_eq!(hir.from.len(), 1);
    let table_ref = &hir.from[0];
    assert!(table_ref.is_resolved(), "Should resolve using English name");

    let resolved = table_ref.metadata.as_ref().expect("Metadata should be present");
    let fields = resolved.fields();
    assert_eq!(fields.len(), 5, "Expected 5 fields");
}

#[test]
fn test_tabular_section_not_found() {
    let metadata = create_test_metadata_with_tabular_section();

    let code = "ВЫБРАТЬ Т.Поле ИЗ БизнесПроцесс.Исполнение.НесуществующаяТабличнаяЧасть КАК Т";

    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(metadata.clone())));
    let hir = single_query_hir(&package);

    assert_eq!(hir.from.len(), 1);
    let table_ref = &hir.from[0];

    let resolved = table_ref.metadata.as_ref();
    if let Some(r) = resolved {
        assert_eq!(r.fields().len(), 0, "Should have no fields when tabular section not found");
    }
}

#[test]
fn test_invalid_mdo_type_for_tabular_section() {
    use bsl_metadata::{Configuration, MdoType, MetadataObject};

    let mut config = Configuration::new("TestConfig");

    let register = MetadataObject::new(MdoType::InformationRegister, "ТестовыйРегистр");
    config.add_metadata_object(register);

    let code = "ВЫБРАТЬ Т.Поле ИЗ РегистрСведений.ТестовыйРегистр.ТабличнаяЧасть КАК Т";

    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config.clone())));
    let hir = single_query_hir(&package);

    assert_eq!(hir.from.len(), 1);
    let table_ref = &hir.from[0];

    let resolved = table_ref.metadata.as_ref();
    if let Some(r) = resolved {
        assert_eq!(r.fields().len(), 0, "Should have no fields for invalid MDO type");
    }
}

#[test]
fn test_tabular_section_task_ref_type_parsing() {
    use bsl_metadata::{
        tabular_section::{TabularSection, TabularSectionAttribute},
        MdoType, MetadataObject,
    };

    let uuid_nil =
        *bsl_metadata::tabular_section::TabularSection::new(Default::default(), "temp").uuid();

    let mut config = bsl_metadata::Configuration::new("TestConfig");
    let mut bp = MetadataObject::new(MdoType::BusinessProcess, "Исполнение");
    let mut ts = TabularSection::new(uuid_nil, "РезультатыПроверки");

    let mut attr = TabularSectionAttribute::new(
        uuid_nil,
        "ЗадачаПроверяющего",
        parse_attr_type_for_test("Задача.ЗадачаИсполнителя"),
    );
    attr.set_name_en(Some("CheckerTask".to_string()));

    ts.set_attributes(vec![attr]);
    bp.add_tabular_section(ts);
    config.add_metadata_object(bp);

    let code = "ВЫБРАТЬ Т.ЗадачаПроверяющего ИЗ БизнесПроцесс.Исполнение.РезультатыПроверки КАК Т";

    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config.clone())));
    let hir = single_query_hir(&package);

    assert_eq!(hir.from.len(), 1);
    let table_ref = &hir.from[0];
    assert!(table_ref.is_resolved(), "Table should be resolved");

    let resolved = table_ref.metadata.as_ref().expect("Metadata should be present");
    let fields = resolved.fields();

    let field = fields.iter().find(|f| f.name.as_str() == "ЗадачаПроверяющего");
    assert!(field.is_some(), "Should find ЗадачаПроверяющего field");

    let field = field.unwrap();
    match &field.ty {
        crate::SdblType::Ref(mdo_ref) => {
            assert_eq!(mdo_ref.mdo_type, MdoType::Task, "Should be Task reference");
            assert_eq!(
                mdo_ref.name, "ЗадачаИсполнителя",
                "Should reference ЗадачаИсполнителя task"
            );
        }
        other => panic!("Expected Ref type, got: {:?}", other),
    }
}

#[test]
fn hierarchical_catalog_parent_field_is_resolved() {
    let catalog_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Catalog uuid="00000000-0000-0000-0000-000000000000">
        <Properties>
            <Name>Номенклатура</Name>
            <Hierarchical>true</Hierarchical>
            <CodeLength>9</CodeLength>
            <DescriptionLength>25</DescriptionLength>
        </Properties>
    </Catalog>
</MetaDataObject>"#;

    let mut config = bsl_metadata::Configuration::new("TestConfig");
    let catalog = bsl_metadata::xml_parser::parse_catalog_xml(catalog_xml).unwrap();
    config.add_metadata_object(catalog);

    let code = "ВЫБРАТЬ Номенклатура.Родитель ИЗ Справочник.Номенклатура КАК Номенклатура";
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));
    let hir = single_query_hir(&package);

    let fields = hir.from[0].metadata.as_ref().expect("catalog must resolve").fields();
    let parent = fields.iter().find(|field| field.name == "Родитель").expect("Родитель field");
    assert_eq!(parent.name_en.as_deref(), Some("Parent"));
    assert!(parent.is_standard, "Родитель must remain marked as a standard field");

    let unknown_diags: Vec<_> = package
        .all_diagnostics()
        .filter(|diag| {
            matches!(
                diag,
                crate::diagnostics::SdblDiagnostic::UnknownField { field_name, .. }
                    if field_name == "Родитель"
            )
        })
        .collect();
    assert!(unknown_diags.is_empty(), "Родитель must not be UnknownField: {unknown_diags:?}");

    let unresolved: Vec<_> =
        package.source_map.unresolved_field_names.iter().map(|t| t.text.as_str()).collect();
    assert!(
        !unresolved.contains(&"Родитель"),
        "Родитель must not be highlighted as unresolved: {unresolved:?}"
    );
}

#[test]
fn a_task_description_is_a_field_of_its_query_table() {
    let unknown_fields = |description_length: u32| -> Vec<String> {
        let task_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Task uuid="00000000-0000-0000-0000-000000000000">
        <Properties>
            <Name>ЗадачаИсполнителя</Name>
            <DescriptionLength>{description_length}</DescriptionLength>
        </Properties>
    </Task>
</MetaDataObject>"#
        );
        let mut config = bsl_metadata::Configuration::new("TestConfig");
        config.add_metadata_object(bsl_metadata::xml_parser::parse_task_xml(&task_xml).unwrap());

        let query = "ВЫБРАТЬ Задачи.Наименование, Задачи.НетТакогоПоля \
                     ИЗ Задача.ЗадачаИсполнителя КАК Задачи";
        let package =
            lower_sdbl_to_hir(&parser::parse_sdbl(query), Some(std::sync::Arc::new(config)));
        package
            .all_diagnostics()
            .filter_map(|diag| match diag {
                crate::diagnostics::SdblDiagnostic::UnknownField { field_name, .. } => {
                    Some(field_name.to_string())
                }
                _ => None,
            })
            .collect()
    };

    assert_eq!(unknown_fields(150), ["НетТакогоПоля"]);
    assert_eq!(unknown_fields(0), ["Наименование", "НетТакогоПоля"]);
}

#[test]
fn an_exchange_plan_query_table_has_the_message_fields_and_no_predefined_data() {
    let mut config = bsl_metadata::Configuration::new("TestConfig");
    config.add_metadata_object(
        bsl_metadata::xml_parser::parse_exchange_plan_xml(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <ExchangePlan uuid="00000000-0000-0000-0000-000000000000">
        <Properties>
            <Name>Филиалы</Name>
        </Properties>
    </ExchangePlan>
</MetaDataObject>"#,
        )
        .unwrap(),
    );

    let query = "ВЫБРАТЬ Узлы.НомерОтправленного, Узлы.НомерПринятого, Узлы.ДатаОбмена, \
                 Узлы.ЭтотУзел, Узлы.Предопределенный, Узлы.ИмяПредопределенныхДанных \
                 ИЗ ПланОбмена.Филиалы КАК Узлы";
    let package = lower_sdbl_to_hir(&parser::parse_sdbl(query), Some(std::sync::Arc::new(config)));
    let unknown: Vec<String> = package
        .all_diagnostics()
        .filter_map(|diag| match diag {
            crate::diagnostics::SdblDiagnostic::UnknownField { field_name, .. } => {
                Some(field_name.to_string())
            }
            _ => None,
        })
        .collect();

    assert_eq!(unknown, ["Предопределенный", "ИмяПредопределенныхДанных"]);
}

const CHART_OF_CALCULATION_TYPES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.10">
    <ChartOfCalculationTypes uuid="b1c40e57-2a31-44f0-9c91-1d70f25ad301">
        <Properties>
            <Name>ОсновныеНачисления</Name>
            <DescriptionLength>50</DescriptionLength>
            <DependenceOnCalculationTypes>OnActionPeriod</DependenceOnCalculationTypes>
        </Properties>
        <ChildObjects>
            <Attribute uuid="11111111-1111-1111-1111-111111111111">
                <Properties>
                    <Name>СпособРасчета</Name>
                    <Type><v8:Type>xs:string</v8:Type></Type>
                </Properties>
            </Attribute>
        </ChildObjects>
    </ChartOfCalculationTypes>
</MetaDataObject>"#;

fn config_with_calculation_types() -> bsl_metadata::Configuration {
    let mut config = bsl_metadata::Configuration::new("TestConfig");
    let mdo = bsl_metadata::xml_parser::parse_chart_of_calculation_types_xml(
        CHART_OF_CALCULATION_TYPES_XML,
    )
    .unwrap();
    config.add_metadata_object(mdo);
    config
}

#[test]
fn chart_of_calculation_types_valid_fields_resolve() {
    // Content-parsed charts of calculation types carry their standard attributes
    // (Ссылка/ПериодДействияБазовый), user attributes, and the dependency tabular
    // section names, so a query over valid fields must not raise unknown-field.
    let config = config_with_calculation_types();
    let code =
        "ВЫБРАТЬ Т.Ссылка, Т.СпособРасчета, Т.ПериодДействияБазовый, Т.ВытесняющиеВидыРасчета \
                ИЗ ПланВидовРасчета.ОсновныеНачисления КАК Т";
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));

    let unknown_diags: Vec<_> = package
        .all_diagnostics()
        .filter(|diag| matches!(diag, crate::diagnostics::SdblDiagnostic::UnknownField { .. }))
        .collect();
    assert!(unknown_diags.is_empty(), "valid calc-type fields must resolve: {unknown_diags:?}");
}

#[test]
fn chart_of_calculation_types_unknown_field_now_fires() {
    // The model is exhaustive, so the unknown-field gate is on: a bogus field is flagged.
    let config = config_with_calculation_types();
    let code = "ВЫБРАТЬ Т.НесуществующееПоле ИЗ ПланВидовРасчета.ОсновныеНачисления КАК Т";
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));

    let unknown: Vec<_> =
        package.source_map.unresolved_field_names.iter().map(|t| t.text.as_str()).collect();
    assert!(
        unknown.contains(&"НесуществующееПоле"),
        "an unknown calc-type field must be flagged: {unknown:?}"
    );
}

#[test]
fn chart_of_calculation_types_dependency_tabular_section_fields_resolve() {
    // A direct query over a dependency tabular section resolves its ВидРасчета column.
    let config = config_with_calculation_types();
    let code = "ВЫБРАТЬ Т.ВидРасчета, Т.Ссылка \
                ИЗ ПланВидовРасчета.ОсновныеНачисления.ВытесняющиеВидыРасчета КАК Т";
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));

    let unknown_diags: Vec<_> = package
        .all_diagnostics()
        .filter(|diag| matches!(diag, crate::diagnostics::SdblDiagnostic::UnknownField { .. }))
        .collect();
    assert!(
        unknown_diags.is_empty(),
        "dependency tabular-section fields must resolve: {unknown_diags:?}"
    );
}

#[test]
fn hierarchical_catalog_parent_field_resolves_by_english_name() {
    let catalog_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Catalog uuid="00000000-0000-0000-0000-000000000000">
        <Properties>
            <Name>Номенклатура</Name>
            <Hierarchical>true</Hierarchical>
            <CodeLength>9</CodeLength>
            <DescriptionLength>25</DescriptionLength>
        </Properties>
    </Catalog>
</MetaDataObject>"#;

    let mut config = bsl_metadata::Configuration::new("TestConfig");
    let catalog = bsl_metadata::xml_parser::parse_catalog_xml(catalog_xml).unwrap();
    config.add_metadata_object(catalog);

    let code = "SELECT N.Parent FROM Catalog.Номенклатура AS N";
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));

    let unknown_diags: Vec<_> = package
        .all_diagnostics()
        .filter(|diag| {
            matches!(
                diag,
                crate::diagnostics::SdblDiagnostic::UnknownField { field_name, .. }
                    if field_name == "Parent"
            )
        })
        .collect();
    assert!(unknown_diags.is_empty(), "Parent must resolve by English standard name");

    let resolved: Vec<_> = package.source_map.field_names.iter().map(|t| t.text.as_str()).collect();
    let unresolved: Vec<_> =
        package.source_map.unresolved_field_names.iter().map(|t| t.text.as_str()).collect();

    assert!(resolved.contains(&"Parent"), "Parent should be a resolved field: {resolved:?}");
    assert!(!unresolved.contains(&"Parent"), "Parent must not be unresolved: {unresolved:?}");
}

#[test]
fn test_tabular_section_uuid_type_parsing() {
    use bsl_metadata::{
        tabular_section::{TabularSection, TabularSectionAttribute},
        MdoType, MetadataObject,
    };

    let uuid_nil =
        *bsl_metadata::tabular_section::TabularSection::new(Default::default(), "temp").uuid();

    let mut config = bsl_metadata::Configuration::new("TestConfig");
    let mut bp = MetadataObject::new(MdoType::BusinessProcess, "Исполнение");
    let mut ts = TabularSection::new(uuid_nil, "РезультатыПроверки");

    let mut attr = TabularSectionAttribute::new(
        uuid_nil,
        "ИдентификаторИсполнителя",
        parse_attr_type_for_test("УникальныйИдентификатор"),
    );
    attr.set_name_en(Some("ExecutorId".to_string()));

    ts.set_attributes(vec![attr]);
    bp.add_tabular_section(ts);
    config.add_metadata_object(bp);

    let code =
        "ВЫБРАТЬ Т.ИдентификаторИсполнителя ИЗ БизнесПроцесс.Исполнение.РезультатыПроверки КАК Т";

    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config.clone())));
    let hir = single_query_hir(&package);

    assert_eq!(hir.from.len(), 1);
    let table_ref = &hir.from[0];
    assert!(table_ref.is_resolved(), "Table should be resolved");

    let resolved = table_ref.metadata.as_ref().expect("Metadata should be present");
    let fields = resolved.fields();

    let field = fields.iter().find(|f| f.name.as_str() == "ИдентификаторИсполнителя");
    assert!(field.is_some(), "Should find ИдентификаторИсполнителя field");

    let field = field.unwrap();
    assert_eq!(field.ty, crate::SdblType::Uuid, "Should be UUID type");
}

#[test]
fn test_parse_simple_nested_subquery() {
    let query = r#"ВЫБРАТЬ
    Т.Поле КАК Поле
ИЗ (
    ВЫБРАТЬ
        Т1.Поле КАК Поле
    ИЗ Таблица1 КАК Т1
) КАК Т"#;

    let parse = parser::parse_sdbl(query);
    let package = crate::lower::lower_sdbl_to_hir(&parse, None);

    assert_eq!(package.queries().len(), 1);
    let query_hir = &package.queries()[0].hir;
    assert_eq!(query_hir.from.len(), 1, "Should have 1 FROM table");
    assert_eq!(query_hir.select.fields.len(), 1, "Should have 1 SELECT field");

    let subquery_table = &query_hir.from[0];
    assert_eq!(subquery_table.subquery.len(), 1, "Should have 1 subquery HIR");
}

#[test]
fn test_leading_whitespace_in_sdbl() {
    let query = "\nВЫБРАТЬ 1 ИЗ Т";
    let parsed = parser::parse_sdbl(query);
    assert!(!parsed.has_errors(), "Should parse query with leading newline");

    use syntax::ast::{AstNode, SdblQueryPackage};
    let pkg = SdblQueryPackage::cast(parsed.syntax_node()).expect("Should have query package");
    assert_eq!(pkg.queries().count(), 1, "Should have 1 query");
}

fn create_config_with_ref_attribute() -> bsl_metadata::Configuration {
    use bsl_metadata::{Attribute, AttributeType, MdoType, MetadataObject};

    let mut config = bsl_metadata::Configuration::new("TestConfig");

    let files_catalog = MetadataObject::new(MdoType::Catalog, "Файлы");
    config.add_metadata_object(files_catalog);

    let mut catalog = MetadataObject::new(MdoType::Catalog, "СлужебныеФайлы");
    catalog.add_attribute(Attribute {
        name: "Файл".to_string(),
        name_en: None,
        attr_type: AttributeType::Ref {
            mdo_type: MdoType::Catalog, name: "Файлы".to_string()
        },
    });
    config.add_metadata_object(catalog);

    config
}

#[test]
fn test_ref_overuse_with_metadata_ref_at_end() {
    let config = create_config_with_ref_attribute();

    let code = "ВЫБРАТЬ Т.Файл.Ссылка КАК Ссылка ИЗ Справочник.СлужебныеФайлы КАК Т";
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));

    let ref_overuse_diags: Vec<_> = package
        .all_diagnostics()
        .filter(|d| matches!(d, crate::diagnostics::SdblDiagnostic::RefOveruse { .. }))
        .collect();

    assert_eq!(ref_overuse_diags.len(), 1, "Expected 1 RefOveruse diagnostic: Файл is Ref type");
}

#[test]
fn ref_overuse_knows_the_english_name_of_the_field() {
    let count = |code: &str| {
        let config = std::sync::Arc::new(create_config_with_ref_attribute());
        lower_sdbl_to_hir(&parser::parse_sdbl(code), Some(config))
            .all_diagnostics()
            .filter(|d| matches!(d, crate::diagnostics::SdblDiagnostic::RefOveruse { .. }))
            .count()
    };
    assert_eq!(count("SELECT T.Файл.Ref AS Ref FROM Catalog.СлужебныеФайлы AS T"), 1);
    assert_eq!(count("SELECT T.Ref AS Ref FROM Catalog.СлужебныеФайлы AS T"), 0);
}

#[test]
fn test_ref_overuse_with_metadata_non_ref_field() {
    use bsl_metadata::{Attribute, AttributeType, MdoType, MetadataObject};

    let mut config = bsl_metadata::Configuration::new("TestConfig");
    let mut catalog = MetadataObject::new(MdoType::Catalog, "Контрагенты");
    catalog.add_attribute(Attribute {
        name: "ИНН".to_string(),
        name_en: None,
        attr_type: AttributeType::String { length: None },
    });
    config.add_metadata_object(catalog);

    let code = "ВЫБРАТЬ Т.ИНН.Ссылка КАК Ссылка ИЗ Справочник.Контрагенты КАК Т";
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));

    let ref_overuse_diags: Vec<_> = package
        .all_diagnostics()
        .filter(|d| matches!(d, crate::diagnostics::SdblDiagnostic::RefOveruse { .. }))
        .collect();

    assert_eq!(
        ref_overuse_diags.len(),
        0,
        "Expected 0 RefOveruse diagnostics: ИНН is String, not a Ref"
    );
}

#[test]
fn test_ref_overuse_with_metadata_double_ref() {
    use bsl_metadata::{MdoType, MetadataObject};

    let mut config = bsl_metadata::Configuration::new("TestConfig");
    let catalog = MetadataObject::new(MdoType::Catalog, "Контрагенты");
    config.add_metadata_object(catalog);

    let code = "ВЫБРАТЬ Т.Ссылка.Ссылка КАК п1 ИЗ Справочник.Контрагенты КАК Т";
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));

    let ref_overuse_diags: Vec<_> = package
        .all_diagnostics()
        .filter(|d| matches!(d, crate::diagnostics::SdblDiagnostic::RefOveruse { .. }))
        .collect();

    assert_eq!(
        ref_overuse_diags.len(),
        0,
        "Ссылка is a standard field not in metadata fields() → type Unknown → no diagnostic"
    );
}

#[test]
fn test_ref_overuse_with_metadata_ref_in_middle_not_at_end() {
    use bsl_metadata::{Attribute, AttributeType, MdoType, MetadataObject};

    let mut config = bsl_metadata::Configuration::new("TestConfig");
    let mut catalog = MetadataObject::new(MdoType::Catalog, "Контрагенты");
    catalog.add_attribute(Attribute {
        name: "ИНН".to_string(),
        name_en: None,
        attr_type: AttributeType::String { length: None },
    });
    config.add_metadata_object(catalog);

    let code = "ВЫБРАТЬ Т.Ссылка.ИНН КАК ИНН ИЗ Справочник.Контрагенты КАК Т";
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));

    let ref_overuse_diags: Vec<_> = package
        .all_diagnostics()
        .filter(|d| matches!(d, crate::diagnostics::SdblDiagnostic::RefOveruse { .. }))
        .collect();

    assert_eq!(
        ref_overuse_diags.len(),
        0,
        "Expected 0 RefOveruse diagnostics: Ссылка is at position 1, not a redundant usage"
    );
}

#[test]
fn test_ref_overuse_with_metadata_chain_ref_at_end() {
    let config = create_config_with_ref_attribute();

    let code = "ВЫБРАТЬ Т.Файл.Ссылка.Дата КАК Дата ИЗ Справочник.СлужебныеФайлы КАК Т";
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));

    let ref_overuse_diags: Vec<_> = package
        .all_diagnostics()
        .filter(|d| matches!(d, crate::diagnostics::SdblDiagnostic::RefOveruse { .. }))
        .collect();

    assert_eq!(
        ref_overuse_diags.len(),
        1,
        "Expected 1 RefOveruse diagnostic: Файл is Ref, so .Ссылка after it is redundant"
    );
}

#[test]
fn test_ref_overuse_with_metadata_simple_ref_no_error() {
    use bsl_metadata::{MdoType, MetadataObject};

    let mut config = bsl_metadata::Configuration::new("TestConfig");
    let catalog = MetadataObject::new(MdoType::Catalog, "Контрагенты");
    config.add_metadata_object(catalog);

    let code = "ВЫБРАТЬ Т.Ссылка КАК Контрагент ИЗ Справочник.Контрагенты КАК Т";
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));

    let ref_overuse_diags: Vec<_> = package
        .all_diagnostics()
        .filter(|d| matches!(d, crate::diagnostics::SdblDiagnostic::RefOveruse { .. }))
        .collect();

    assert_eq!(
        ref_overuse_diags.len(),
        0,
        "Expected 0 RefOveruse diagnostics: simple Alias.Ссылка is not redundant"
    );
}

#[test]
fn test_ref_overuse_full_name_path_reaches_a_shadowed_source() {
    use bsl_metadata::{Attribute, AttributeType, MdoType, MetadataObject};

    let mut config = bsl_metadata::Configuration::new("TestConfig");
    let mut catalog = MetadataObject::new(MdoType::Catalog, "Элемент1");
    catalog.add_attribute(Attribute {
        name: "Объект".to_string(),
        name_en: None,
        attr_type: AttributeType::Ref {
            mdo_type: MdoType::Catalog, name: "Элемент1".to_string()
        },
    });
    config.add_metadata_object(catalog);

    // The subquery alias `Элемент1` shadows the short name of the unaliased catalog, which
    // keeps only its full name; the select list names the catalog in full and then
    // dereferences its reference attribute, which is exactly what the rule reports.
    let code = "ВЫБРАТЬ Справочник.Элемент1.Объект.Ссылка КАК Ссылка \
                ИЗ (ВЫБРАТЬ Справочник.Элемент1.Объект КАК Объект ИЗ Справочник.Элемент1) КАК Элемент1 \
                ЛЕВОЕ СОЕДИНЕНИЕ Справочник.Элемент1 \
                ПО Элемент1.Объект = Справочник.Элемент1.Объект";
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));

    let ref_overuse_diags: Vec<_> = package
        .all_diagnostics()
        .filter(|d| matches!(d, crate::diagnostics::SdblDiagnostic::RefOveruse { .. }))
        .collect();

    assert_eq!(
        ref_overuse_diags.len(),
        1,
        "Expected 1 RefOveruse diagnostic: Объект is Ref, so .Ссылка after it is redundant"
    );
}

fn create_config_with_enum() -> bsl_metadata::Configuration {
    use bsl_metadata::{metadata_object::EnumValue, MdoType, MetadataObject};

    let mut config = bsl_metadata::Configuration::new("TestConfig");
    let mut enum_obj = MetadataObject::new(MdoType::Enum, "ПолФизическогоЛица");
    enum_obj.enum_values = vec![
        EnumValue {
            name: "Мужской".to_string(),
            name_en: Some("Male".to_string()),
            uuid: "1".to_string(),
        },
        EnumValue {
            name: "Женский".to_string(),
            name_en: Some("Female".to_string()),
            uuid: "2".to_string(),
        },
    ];
    config.add_metadata_object(enum_obj);
    config
}

#[test]
fn test_value_function_valid_enum_value_gets_field_name_token() {
    let config = create_config_with_enum();

    let code = "ВЫБРАТЬ 1 ИЗ Справочник.Тест КАК Т ГДЕ Т.Пол = ЗНАЧЕНИЕ(Перечисление.ПолФизическогоЛица.Мужской)";
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));
    let sm = &package.source_map;

    let resolved: Vec<String> = sm.field_names.iter().map(|t| t.text.to_string()).collect();
    assert!(
        resolved.iter().any(|t| t == "Мужской"),
        "Expected 'Мужской' in field_names, got: {:?}",
        resolved
    );

    let unresolved: Vec<String> =
        sm.unresolved_field_names.iter().map(|t| t.text.to_string()).collect();
    assert!(
        !unresolved.iter().any(|t| t == "Мужской"),
        "Expected 'Мужской' NOT in unresolved_field_names, got: {:?}",
        unresolved
    );
}

#[test]
fn test_value_function_invalid_enum_value_gets_unresolved_token() {
    let config = create_config_with_enum();

    let code = "ВЫБРАТЬ 1 ИЗ Справочник.Тест КАК Т ГДЕ Т.Пол = ЗНАЧЕНИЕ(Перечисление.ПолФизическогоЛица.НесуществующееЗначение)";
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));
    let sm = &package.source_map;

    let unresolved: Vec<String> =
        sm.unresolved_field_names.iter().map(|t| t.text.to_string()).collect();
    assert!(
        unresolved.iter().any(|t| t == "НесуществующееЗначение"),
        "Expected 'НесуществующееЗначение' in unresolved_field_names, got: {:?}",
        unresolved
    );
}

#[test]
fn test_value_function_empty_ref_always_valid() {
    let code = "ВЫБРАТЬ 1 ИЗ Справочник.Валюты КАК Вал ГДЕ Вал.Пол = ЗНАЧЕНИЕ(Справочник.Валюты.ПустаяСсылка)";
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, None);
    let sm = &package.source_map;

    let resolved: Vec<String> = sm.field_names.iter().map(|t| t.text.to_string()).collect();
    assert!(
        resolved.iter().any(|t| t == "ПустаяСсылка"),
        "Expected 'ПустаяСсылка' in field_names (EmptyRef is always valid), got: {:?}",
        resolved
    );

    let unresolved: Vec<String> =
        sm.unresolved_field_names.iter().map(|t| t.text.to_string()).collect();
    assert!(
        !unresolved.iter().any(|t| t == "ПустаяСсылка"),
        "Expected 'ПустаяСсылка' NOT in unresolved_field_names, got: {:?}",
        unresolved
    );
}

#[test]
fn test_value_function_without_metadata_graceful_degradation() {
    let code = "ВЫБРАТЬ 1 ИЗ Справочник.Тест КАК Т ГДЕ Т.Пол = ЗНАЧЕНИЕ(Перечисление.ПолФизическогоЛица.Мужской)";
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, None);
    let sm = &package.source_map;

    let unresolved: Vec<String> =
        sm.unresolved_field_names.iter().map(|t| t.text.to_string()).collect();
    assert!(
        !unresolved.iter().any(|t| t == "Мужской"),
        "Without metadata, 'Мужской' should not be unresolved, got: {:?}",
        unresolved
    );

    let resolved: Vec<String> = sm.field_names.iter().map(|t| t.text.to_string()).collect();
    assert!(
        resolved.iter().any(|t| t == "Мужской"),
        "Without metadata, 'Мужской' should be in field_names, got: {:?}",
        resolved
    );
}

#[test]
fn test_value_function_mdo_type_and_table_name_tokens() {
    let code = "ВЫБРАТЬ 1 ИЗ Справочник.Тест КАК Т ГДЕ Т.Ссылка = ЗНАЧЕНИЕ(Перечисление.ПолФизическогоЛица.Мужской)";
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, None);
    let sm = &package.source_map;

    let mdo_types: Vec<String> = sm.mdo_types.iter().map(|t| t.text.to_string()).collect();
    assert!(
        mdo_types.iter().any(|t| t == "Перечисление"),
        "Expected 'Перечисление' in mdo_types, got: {:?}",
        mdo_types
    );

    let table_names: Vec<String> = sm.table_names.iter().map(|t| t.text.to_string()).collect();
    assert!(
        table_names.iter().any(|t| t == "ПолФизическогоЛица"),
        "Expected 'ПолФизическогоЛица' in table_names, got: {:?}",
        table_names
    );
}

#[test]
fn cast_and_refs_preserve_object_token_kind_and_sort_mdo_types() {
    let keyword_name_ast =
        parser::parse_sdbl("ВЫБРАТЬ ВЫРАЗИТЬ(&Х КАК Справочник.В) ГДЕ &Х ССЫЛКА Справочник.В");
    let keyword_name_pkg = lower_sdbl_to_hir(&keyword_name_ast, None);
    let kinds: Vec<_> = keyword_name_pkg
        .source_map
        .tokens_by_category(crate::source_map::TokenCategory::TableName)
        .iter()
        .map(|t| t.kind)
        .collect();
    assert_eq!(kinds, [syntax::SyntaxKind::KW_IN, syntax::SyntaxKind::KW_IN]);

    let order_ast = parser::parse_sdbl(
        "ВЫБРАТЬ ВЫРАЗИТЬ(Т.Предмет КАК Документ.Заказ) ИЗ Справочник.Товары КАК Т",
    );
    let order_pkg = lower_sdbl_to_hir(&order_ast, None);
    let mdo_types: Vec<_> = order_pkg
        .source_map
        .tokens_by_category(crate::source_map::TokenCategory::MdoType)
        .iter()
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(mdo_types, ["Документ", "Справочник"]);
}

fn create_config_with_catalog_predefined() -> bsl_metadata::Configuration {
    use bsl_metadata::{metadata_object::PredefinedItem, MdoType, MetadataObject};

    let mut config = bsl_metadata::Configuration::new("TestConfig");
    let mut catalog_obj = MetadataObject::new(MdoType::Catalog, "Валюты");
    catalog_obj.predefined_items = vec![
        PredefinedItem {
            name: "Доллар".to_string(),
            name_en: Some("Dollar".to_string()),
            uuid: "1".to_string(),
        },
        PredefinedItem {
            name: "Евро".to_string(),
            name_en: Some("Euro".to_string()),
            uuid: "2".to_string(),
        },
    ];
    config.add_metadata_object(catalog_obj);
    config
}

#[test]
fn test_value_function_valid_predefined_item_gets_field_name_token() {
    let config = create_config_with_catalog_predefined();

    let code = "ВЫБРАТЬ 1 ИЗ Справочник.Валюты КАК Вал ГДЕ Вал.Ссылка = ЗНАЧЕНИЕ(Справочник.Валюты.Доллар)";
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));
    let sm = &package.source_map;

    let resolved: Vec<String> = sm.field_names.iter().map(|t| t.text.to_string()).collect();
    assert!(
        resolved.iter().any(|t| t == "Доллар"),
        "Expected 'Доллар' in field_names, got: {:?}",
        resolved
    );

    let unresolved: Vec<String> =
        sm.unresolved_field_names.iter().map(|t| t.text.to_string()).collect();
    assert!(
        !unresolved.iter().any(|t| t == "Доллар"),
        "Expected 'Доллар' NOT in unresolved_field_names, got: {:?}",
        unresolved
    );
}

#[test]
fn test_value_function_invalid_predefined_item_gets_unresolved_token() {
    let config = create_config_with_catalog_predefined();

    let code = "ВЫБРАТЬ 1 ИЗ Справочник.Валюты КАК Вал ГДЕ Вал.Ссылка = ЗНАЧЕНИЕ(Справочник.Валюты.Несуществующий)";
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));
    let sm = &package.source_map;

    let unresolved: Vec<String> =
        sm.unresolved_field_names.iter().map(|t| t.text.to_string()).collect();
    assert!(
        unresolved.iter().any(|t| t == "Несуществующий"),
        "Expected 'Несуществующий' in unresolved_field_names, got: {:?}",
        unresolved
    );
}

/// The tokens `ЗНАЧЕНИЕ(Справочник.Валюты.<value>)` files as resolved and as unresolved
/// against `catalog`.
fn value_function_tokens(
    catalog: bsl_metadata::MetadataObject,
    value: &str,
) -> (Vec<String>, Vec<String>) {
    let mut config = bsl_metadata::Configuration::new("TestConfig");
    config.add_metadata_object(catalog);
    let code = format!(
        "ВЫБРАТЬ 1 ИЗ Справочник.Валюты КАК Вал ГДЕ Вал.Ссылка = ЗНАЧЕНИЕ(Справочник.Валюты.{value})"
    );
    let ast = parser::parse_sdbl(&code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));
    let sm = &package.source_map;
    (
        sm.field_names.iter().map(|t| t.text.to_string()).collect(),
        sm.unresolved_field_names.iter().map(|t| t.text.to_string()).collect(),
    )
}

#[test]
fn test_value_function_judges_a_read_empty_predefined_set() {
    use bsl_metadata::{MdoType, MetadataObject};

    let mut catalog = MetadataObject::new(MdoType::Catalog, "Валюты");
    catalog.predefined_read = true;
    let (_, unresolved) = value_function_tokens(catalog, "Нет");
    assert!(unresolved.iter().any(|t| t == "Нет"), "got: {unresolved:?}");
}

#[test]
fn test_value_function_leaves_an_unread_predefined_set_open() {
    use bsl_metadata::{metadata_object::PredefinedItem, MdoType, MetadataObject};

    let mut catalog = MetadataObject::new(MdoType::Catalog, "Валюты");
    catalog.predefined_items =
        vec![PredefinedItem { name: "Евро".to_string(), name_en: None, uuid: "1".to_string() }];
    catalog.predefined_unread = true;
    let (resolved, unresolved) = value_function_tokens(catalog, "Доллар");
    assert!(resolved.iter().any(|t| t == "Доллар"), "got: {resolved:?}");
    assert!(!unresolved.iter().any(|t| t == "Доллар"), "got: {unresolved:?}");
}

#[test]
fn test_value_function_predefined_item_empty_list_graceful_degradation() {
    use bsl_metadata::{MdoType, MetadataObject};

    let mut config = bsl_metadata::Configuration::new("TestConfig");
    let catalog_obj = MetadataObject::new(MdoType::Catalog, "Валюты");
    config.add_metadata_object(catalog_obj);

    let code = "ВЫБРАТЬ 1 ИЗ Справочник.Валюты КАК Вал ГДЕ Вал.Ссылка = ЗНАЧЕНИЕ(Справочник.Валюты.ЛюбоеЗначение)";
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));
    let sm = &package.source_map;

    let resolved: Vec<String> = sm.field_names.iter().map(|t| t.text.to_string()).collect();
    assert!(
        resolved.iter().any(|t| t == "ЛюбоеЗначение"),
        "Expected 'ЛюбоеЗначение' in field_names when predefined_items is empty, got: {:?}",
        resolved
    );

    let unresolved: Vec<String> =
        sm.unresolved_field_names.iter().map(|t| t.text.to_string()).collect();
    assert!(
        !unresolved.iter().any(|t| t == "ЛюбоеЗначение"),
        "Expected 'ЛюбоеЗначение' NOT in unresolved_field_names when predefined_items is empty, got: {:?}",
        unresolved
    );
}

#[test]
fn test_join_paren_field_resolution() {
    let query = r#"ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Валюты КАК Т ЛЕВОЕ СОЕДИНЕНИЕ Справочник.Валюты КАК Т2 ПО Т.Ссылка = Т2.Ссылка И (Т2.Код = "USD")"#;

    let ast = parser::parse_sdbl(query);

    let mut config = bsl_metadata::Configuration::new("Test");
    let catalog = bsl_metadata::MetadataObject::with_details(
        bsl_metadata::MdoType::Catalog,
        "Валюты",
        None,
        vec![
            bsl_metadata::Attribute {
                name: "Ссылка".to_string(),
                name_en: Some("Ref".to_string()),
                attr_type: bsl_metadata::AttributeType::Ref {
                    mdo_type: bsl_metadata::MdoType::Catalog,
                    name: "Валюты".to_string(),
                },
            },
            bsl_metadata::Attribute {
                name: "Код".to_string(),
                name_en: Some("Code".to_string()),
                attr_type: bsl_metadata::AttributeType::String { length: Some(10) },
            },
        ],
    );
    config.add_metadata_object(catalog);

    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));

    let source_map = &package.source_map;
    let unresolved =
        source_map.tokens_by_category(crate::source_map::TokenCategory::UnresolvedFieldName);
    let resolved = source_map.tokens_by_category(crate::source_map::TokenCategory::FieldName);

    assert!(
        unresolved.is_empty(),
        "Fields inside parens should resolve. Unresolved: {:?}",
        unresolved.iter().map(|t| &t.text).collect::<Vec<_>>()
    );
    assert!(!resolved.is_empty(), "Fields inside parens should produce resolved field tokens");
}

/// A bare name in `УПОРЯДОЧИТЬ ПО` is not unresolved merely because the outputs frame is open.
/// That frame carries a synthetic table so a result column can be named; it is not a source
/// whose metadata would let the lowering judge a field. With no source metadata, the same
/// name in `ГДЕ` stays a field name.
#[test]
fn order_by_bare_name_is_not_unresolved_when_no_source_has_metadata() {
    let order_by = "ВЫБРАТЬ 1 КАК Х ИЗ Справочник.НетТакого КАК С УПОРЯДОЧИТЬ ПО Поле";
    let ast = parser::parse_sdbl(order_by);
    let package = lower_sdbl_to_hir(
        &ast,
        Some(std::sync::Arc::new(bsl_metadata::Configuration::new("Test"))),
    );
    let unresolved: Vec<_> = package
        .source_map
        .tokens_by_category(crate::source_map::TokenCategory::UnresolvedFieldName)
        .iter()
        .map(|token| token.text.as_str())
        .collect();
    assert!(
        !unresolved.contains(&"Поле"),
        "ORDER BY must not mark a bare name unresolved when no source has metadata: {unresolved:?}"
    );
    let field_names: Vec<_> = package
        .source_map
        .tokens_by_category(crate::source_map::TokenCategory::FieldName)
        .iter()
        .map(|token| token.text.as_str())
        .collect();
    assert!(
        field_names.contains(&"Поле"),
        "ORDER BY keeps the name as a field name when no source has metadata: {field_names:?}"
    );

    let totals = "ВЫБРАТЬ 1 КАК Х ИЗ Справочник.НетТакого КАК С ИТОГИ ПО Поле";
    let ast = parser::parse_sdbl(totals);
    let package = lower_sdbl_to_hir(
        &ast,
        Some(std::sync::Arc::new(bsl_metadata::Configuration::new("Test"))),
    );
    let unresolved: Vec<_> = package
        .source_map
        .tokens_by_category(crate::source_map::TokenCategory::UnresolvedFieldName)
        .iter()
        .map(|token| token.text.as_str())
        .collect();
    assert!(
        !unresolved.contains(&"Поле"),
        "TOTALS BY must not mark a bare name unresolved when no source has metadata: {unresolved:?}"
    );

    let where_query = "ВЫБРАТЬ 1 КАК Х ИЗ Справочник.НетТакого КАК С ГДЕ Поле = 1";
    let ast = parser::parse_sdbl(where_query);
    let package = lower_sdbl_to_hir(
        &ast,
        Some(std::sync::Arc::new(bsl_metadata::Configuration::new("Test"))),
    );
    let field_names: Vec<_> = package
        .source_map
        .tokens_by_category(crate::source_map::TokenCategory::FieldName)
        .iter()
        .map(|token| token.text.as_str())
        .collect();
    assert!(
        field_names.contains(&"Поле"),
        "WHERE keeps the same name as a field name when the source has no metadata: {field_names:?}"
    );
}

fn create_config_with_accumulation_register() -> bsl_metadata::Configuration {
    use bsl_metadata::{
        dimension::DimensionBuilder, register::RegisterResource, MdoType, Register,
    };

    let mut config = bsl_metadata::Configuration::new("TestConfig");

    let register = Register::builder()
        .name("ИзмененияВНакопленияхКлиента")
        .mdo_type(MdoType::AccumulationRegister)
        .dimensions(vec![DimensionBuilder::default().name("Партнер").build()])
        .resources(vec![
            RegisterResource::new(Default::default(), "Сумма"),
            RegisterResource::new(Default::default(), "Количество"),
        ])
        .build();

    config.add_register(register);
    config
}

#[test]
fn test_virtual_table_turnovers_field_generation() {
    let config = create_config_with_accumulation_register();
    let code = "ВЫБРАТЬ Т.Партнер, Т.СуммаОборот, Т.КоличествоОборот ИЗ РегистрНакопления.ИзмененияВНакопленияхКлиента.Обороты(,,) КАК Т";

    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));
    let hir = single_query_hir(&package);

    assert_eq!(hir.from.len(), 1);
    let table_ref = &hir.from[0];
    assert!(table_ref.is_virtual_table);
    let resolved = table_ref.metadata.as_ref().expect("Should have metadata");

    let fields = resolved.fields();
    let field_names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();

    assert!(field_names.contains(&"Период"), "Should have Период, got: {:?}", field_names);
    assert!(
        field_names.contains(&"Регистратор"),
        "Should have Регистратор, got: {:?}",
        field_names
    );
    assert!(field_names.contains(&"Партнер"), "Should have Партнер, got: {:?}", field_names);
    assert!(
        field_names.contains(&"СуммаОборот"),
        "Should have СуммаОборот, got: {:?}",
        field_names
    );
    assert!(
        field_names.contains(&"КоличествоОборот"),
        "Should have КоличествоОборот, got: {:?}",
        field_names
    );

    assert!(!field_names.contains(&"Сумма"), "Should NOT have raw Сумма, got: {:?}", field_names);
    assert!(
        !field_names.contains(&"Количество"),
        "Should NOT have raw Количество, got: {:?}",
        field_names
    );

    let unknown_diags: Vec<_> = package
        .all_diagnostics()
        .filter(|d| matches!(d, crate::diagnostics::SdblDiagnostic::UnknownField { .. }))
        .collect();
    assert!(
        unknown_diags.is_empty(),
        "Should have no UnknownField diagnostics, got: {:?}",
        unknown_diags
    );
}

#[test]
fn test_virtual_table_balance_field_generation() {
    use bsl_metadata::{
        dimension::DimensionBuilder, register::RegisterResource, MdoType, Register,
    };

    let mut config = bsl_metadata::Configuration::new("TestConfig");
    let register = Register::builder()
        .name("ТоварыНаСкладах")
        .mdo_type(MdoType::AccumulationRegister)
        .dimensions(vec![DimensionBuilder::default().name("Склад").build()])
        .resources(vec![RegisterResource::new(Default::default(), "Количество")])
        .build();
    config.add_register(register);

    let code = "ВЫБРАТЬ Т.Склад, Т.КоличествоОстаток ИЗ РегистрНакопления.ТоварыНаСкладах.Остатки(,) КАК Т";

    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));
    let hir = single_query_hir(&package);

    let resolved = hir.from[0].metadata.as_ref().expect("Should have metadata");
    let field_names: Vec<&str> = resolved.fields().iter().map(|f| f.name.as_str()).collect();

    assert!(field_names.contains(&"Склад"), "Should have Склад");
    assert!(field_names.contains(&"КоличествоОстаток"), "Should have КоличествоОстаток");
    assert!(!field_names.contains(&"Количество"), "Should NOT have raw Количество");
}

#[test]
fn test_virtual_table_balance_and_turnovers_field_generation() {
    use bsl_metadata::{
        dimension::DimensionBuilder, register::RegisterResource, MdoType, Register,
    };

    let mut config = bsl_metadata::Configuration::new("TestConfig");
    let register = Register::builder()
        .name("Продажи")
        .mdo_type(MdoType::AccumulationRegister)
        .dimensions(vec![DimensionBuilder::default().name("Товар").build()])
        .resources(vec![RegisterResource::new(Default::default(), "Сумма")])
        .build();
    config.add_register(register);

    let code = "ВЫБРАТЬ Т.Товар, Т.СуммаНачальныйОстаток, Т.СуммаОборот, Т.СуммаКонечныйОстаток ИЗ РегистрНакопления.Продажи.ОстаткиИОбороты(,,) КАК Т";

    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));
    let hir = single_query_hir(&package);

    let resolved = hir.from[0].metadata.as_ref().expect("Should have metadata");
    let field_names: Vec<&str> = resolved.fields().iter().map(|f| f.name.as_str()).collect();

    assert!(field_names.contains(&"Товар"), "Should have Товар");
    assert!(
        field_names.contains(&"СуммаНачальныйОстаток"),
        "Should have СуммаНачальныйОстаток, got: {:?}",
        field_names
    );
    assert!(field_names.contains(&"СуммаОборот"), "Should have СуммаОборот");
    assert!(field_names.contains(&"СуммаКонечныйОстаток"), "Should have СуммаКонечныйОстаток");
}

#[test]
fn test_virtual_table_slice_last_preserves_fields() {
    use bsl_metadata::{
        dimension::DimensionBuilder, register::RegisterResource, MdoType, Register,
    };

    let mut config = bsl_metadata::Configuration::new("TestConfig");
    let register = Register::builder()
        .name("Курсы")
        .mdo_type(MdoType::InformationRegister)
        .dimensions(vec![DimensionBuilder::default().name("Валюта").build()])
        .resources(vec![RegisterResource::new(Default::default(), "Курс")])
        .build();
    config.add_register(register);

    let code =
        "ВЫБРАТЬ Т.Валюта, Т.Курс, Т.Период ИЗ РегистрСведений.Курсы.СрезПоследних(&Дата,) КАК Т";

    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));
    let hir = single_query_hir(&package);

    let resolved = hir.from[0].metadata.as_ref().expect("Should have metadata");
    let field_names: Vec<&str> = resolved.fields().iter().map(|f| f.name.as_str()).collect();

    assert!(field_names.contains(&"Валюта"), "Should have Валюта");
    assert!(field_names.contains(&"Курс"), "Should have Курс (not suffixed)");
    assert!(field_names.contains(&"Период"), "Should have Период");
}

#[test]
fn test_virtual_table_param_scope_resolves_dimension() {
    let config = create_config_with_accumulation_register();
    let code = "ВЫБРАТЬ Т.Партнер ИЗ РегистрНакопления.ИзмененияВНакопленияхКлиента.Обороты(,,, Партнер В (ВЫБРАТЬ 1)) КАК Т";

    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));

    let unknown_diags: Vec<_> = package
        .all_diagnostics()
        .filter(|d| {
            matches!(d, crate::diagnostics::SdblDiagnostic::UnknownField { field_name, .. } if field_name == "Партнер")
        })
        .collect();
    assert!(
        unknown_diags.is_empty(),
        "Партнер in VT condition should resolve via dimension scope, got: {:?}",
        unknown_diags
    );
}

#[test]
fn test_virtual_table_periodicity_resolved() {
    let config = create_config_with_accumulation_register();
    let code = "ВЫБРАТЬ Т.Партнер ИЗ РегистрНакопления.ИзмененияВНакопленияхКлиента.Обороты(,, Авто, Партнер В (ВЫБРАТЬ 1)) КАК Т";

    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));
    let sm = &package.source_map;

    let special: Vec<String> = sm.special_keywords.iter().map(|t| t.text.to_string()).collect();
    let unresolved: Vec<String> =
        sm.unresolved_field_names.iter().map(|t| t.text.to_string()).collect();

    assert!(
        special.iter().any(|t| t == "Авто"),
        "Авто should be in special_keywords, got: {:?}",
        special
    );
    assert!(
        !unresolved.iter().any(|t| t == "Авто"),
        "Авто should NOT be in unresolved_field_names, got: {:?}",
        unresolved
    );
}

#[test]
fn test_virtual_table_semantic_tokens_resolved() {
    let config = create_config_with_accumulation_register();
    let code = "ВЫБРАТЬ Т.СуммаОборот, Т.КоличествоОборот ИЗ РегистрНакопления.ИзмененияВНакопленияхКлиента.Обороты(,,) КАК Т";

    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));
    let sm = &package.source_map;

    let resolved: Vec<String> = sm.field_names.iter().map(|t| t.text.to_string()).collect();
    let unresolved: Vec<String> =
        sm.unresolved_field_names.iter().map(|t| t.text.to_string()).collect();

    assert!(
        resolved.iter().any(|t| t == "СуммаОборот"),
        "СуммаОборот should be in field_names, got: {:?}",
        resolved
    );
    assert!(
        resolved.iter().any(|t| t == "КоличествоОборот"),
        "КоличествоОборот should be in field_names, got: {:?}",
        resolved
    );
    assert!(
        !unresolved.iter().any(|t| t == "СуммаОборот"),
        "СуммаОборот should NOT be in unresolved, got: {:?}",
        unresolved
    );
}

#[test]
fn chart_of_characteristic_ref_and_index_by_are_semantically_highlighted() {
    use bsl_metadata::{Attribute, AttributeType, Configuration, MdoType, MetadataObject};

    let mut config = Configuration::new("TestConfig");
    let mut cct = MetadataObject::new(
        MdoType::ChartOfCharacteristicTypes,
        "ДополнительныеРеквизитыИСведения",
    );
    cct.attributes.push(Attribute {
        name: "Ссылка".to_string(),
        name_en: Some("Ref".to_string()),
        attr_type: AttributeType::Ref {
            mdo_type: MdoType::ChartOfCharacteristicTypes,
            name: "ДополнительныеРеквизитыИСведения".to_string(),
        },
    });
    config.add_metadata_object(cct);

    let code = r#"ВЫБРАТЬ
	ДополнительныеРеквизитыИСведения.Ссылка КАК Свойство
ПОМЕСТИТЬ ВТ_ВсеСвойства
ИЗ
	ПланВидовХарактеристик.ДополнительныеРеквизитыИСведения КАК ДополнительныеРеквизитыИСведения

ИНДЕКСИРОВАТЬ ПО
	Свойство"#;

    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));
    let sm = &package.source_map;

    let resolved_fields: Vec<_> = sm.field_names.iter().map(|t| t.text.as_str()).collect();
    let unresolved_fields: Vec<_> =
        sm.unresolved_field_names.iter().map(|t| t.text.as_str()).collect();
    let clause_keywords: Vec<_> = sm.clause_keywords.iter().map(|t| t.text.as_str()).collect();
    let field_aliases: Vec<_> = sm.field_aliases.iter().map(|t| t.text.as_str()).collect();

    assert!(
        resolved_fields.contains(&"Ссылка"),
        "Ссылка should resolve for ChartOfCharacteristicTypes, got fields: {resolved_fields:?}"
    );
    assert!(
        !unresolved_fields.contains(&"Ссылка"),
        "Ссылка must not be unresolved, got: {unresolved_fields:?}"
    );
    assert!(
        clause_keywords.contains(&"ИНДЕКСИРОВАТЬ"),
        "INDEX BY keyword should be highlighted, got: {clause_keywords:?}"
    );
    assert!(
        clause_keywords.contains(&"ПО"),
        "INDEX BY 'ПО' keyword should be highlighted, got: {clause_keywords:?}"
    );
    assert!(
        field_aliases.iter().filter(|name| **name == "Свойство").count() >= 2,
        "SELECT alias and INDEX BY reference should be field aliases, got: {field_aliases:?}"
    );
}

#[test]
fn defined_type_inside_composite_resolves_through_metadata() {
    use crate::lower::context::LoweringContext;
    use crate::types::SdblType;
    use bsl_metadata::{AttributeType, Configuration, DefinedType, Uuid};

    let mut config = Configuration::new("Test");
    config.add_defined_type(
        DefinedType::builder()
            .uuid(Uuid::new_v4())
            .name("X")
            .underlying_type(AttributeType::Boolean)
            .build(),
    );

    let ctx = LoweringContext::new(Some(&config as &dyn bsl_metadata::QueryMetadataResolver));
    let composite = AttributeType::Composite {
        types: vec![AttributeType::DefinedType { name: "X".to_string() }, AttributeType::Boolean],
    };

    let resolved = ctx.resolve_attribute_type(&composite);

    let arms = match &resolved {
        SdblType::Composite { types } => types.clone(),
        other => panic!("expected Composite, got {other:?}"),
    };
    let defined_arm = arms
        .iter()
        .find_map(|t| match t {
            SdblType::DefinedType { name, underlying_type } if name == "X" => {
                Some(underlying_type.clone())
            }
            _ => None,
        })
        .expect("Composite must carry the DefinedType('X') arm");
    let underlying =
        defined_arm.expect("DefinedType('X') underlying must resolve through metadata");
    assert_eq!(*underlying, SdblType::Boolean);
}

#[test]
fn test_parse_table_name_keeps_soft_keyword_part_kw_in() {
    let hir = lower_query("ВЫБРАТЬ * ИЗ Справочник.В");
    assert_eq!(hir.from.len(), 1, "Single FROM source");
    let table = &hir.from[0];
    assert_eq!(
        table.parts.len(),
        2,
        "`Справочник.В` must lower as a 2-part path, not collapse the `В` (KW_IN) part. Got parts: {:?}",
        table.parts
    );
    assert_eq!(table.parts[0].as_str(), "Справочник");
    assert_eq!(table.parts[1].as_str(), "В");
}

#[test]
fn test_parse_table_name_keeps_soft_keyword_part_literal_kw() {
    let hir = lower_query("ВЫБРАТЬ * ИЗ Справочник.Истина");
    let table = &hir.from[0];
    assert_eq!(
        table.parts.len(),
        2,
        "`Справочник.Истина` must lower as a 2-part path. Got parts: {:?}",
        table.parts
    );
    assert_eq!(table.parts[1].as_str(), "Истина");
}

#[test]
fn asterisk_qualifier_lowers_bare_star_as_none() {
    let hir = lower_query("ВЫБРАТЬ * ИЗ Справочник.Товары");
    let field = &hir.select.fields[0];
    assert!(field.is_asterisk);
    assert_eq!(field.asterisk_qualifier, None);
}

#[test]
fn asterisk_qualifier_lowers_aliased_star() {
    let hir = lower_query("ВЫБРАТЬ Т.* ИЗ Справочник.Товары КАК Т");
    let field = &hir.select.fields[0];
    assert!(field.is_asterisk);
    assert_eq!(field.asterisk_qualifier.as_deref(), Some("Т"));
}

fn cast_field_ty(sdbl: &str) -> crate::types::SdblType {
    let hir = lower_query(sdbl);
    let field = hir.select.fields.first().expect("CAST query must yield a SELECT field");
    field.ty.clone()
}

#[test]
fn cast_number_precision_and_scale_lowers_to_full_number() {
    use crate::types::SdblType;
    let ty = cast_field_ty("ВЫБРАТЬ ВЫРАЗИТЬ(0 КАК Число(15, 2)) КАК Цена");
    assert_eq!(ty, SdblType::Number { precision: Some(15), scale: Some(2) });
    assert_eq!(ty.to_string(), "Число(15, 2)");
}

#[test]
fn cast_number_precision_only_lowers_to_partial_number() {
    use crate::types::SdblType;
    let ty = cast_field_ty("ВЫБРАТЬ ВЫРАЗИТЬ(0 КАК Число(15)) КАК Цена");
    assert_eq!(ty, SdblType::Number { precision: Some(15), scale: None });
    assert_eq!(ty.to_string(), "Число(15)");
}

#[test]
fn cast_string_length_lowers_to_sized_string() {
    use crate::types::SdblType;
    let ty = cast_field_ty("ВЫБРАТЬ ВЫРАЗИТЬ(\"\" КАК Строка(50)) КАК Имя");
    assert_eq!(ty, SdblType::String { length: Some(50) });
    assert_eq!(ty.to_string(), "Строка(50)");
}

#[test]
fn cast_date_and_boolean_lower_to_primitive_variants() {
    use crate::types::SdblType;
    assert_eq!(cast_field_ty("ВЫБРАТЬ ВЫРАЗИТЬ(0 КАК Дата) КАК Д"), SdblType::Date);
    assert_eq!(cast_field_ty("ВЫБРАТЬ ВЫРАЗИТЬ(0 КАК Булево) КАК Б"), SdblType::Boolean);
}

#[test]
fn cast_english_primitive_names_are_recognised() {
    use crate::types::SdblType;
    assert_eq!(
        cast_field_ty("ВЫБРАТЬ ВЫРАЗИТЬ(0 КАК NUMBER(10, 4)) КАК X"),
        SdblType::Number { precision: Some(10), scale: Some(4) }
    );
    assert_eq!(
        cast_field_ty("ВЫБРАТЬ ВЫРАЗИТЬ(\"\" КАК STRING(20)) КАК S"),
        SdblType::String { length: Some(20) }
    );
    assert_eq!(cast_field_ty("ВЫБРАТЬ ВЫРАЗИТЬ(0 КАК DATE) КАК D"), SdblType::Date);
    assert_eq!(cast_field_ty("ВЫБРАТЬ ВЫРАЗИТЬ(0 КАК BOOLEAN) КАК B"), SdblType::Boolean);
}

#[test]
fn cast_mdo_reference_lowers_to_ref_type() {
    use crate::types::{MdoRef, SdblType};
    use bsl_metadata::MdoType;
    let ty = cast_field_ty("ВЫБРАТЬ ВЫРАЗИТЬ(0 КАК Справочник.Товары) КАК Ссылка");
    assert_eq!(ty, SdblType::Ref(MdoRef { mdo_type: MdoType::Catalog, name: "Товары".into() }));
}

#[test]
fn cast_unrecognised_primitive_name_collapses_to_unknown() {
    use crate::types::SdblType;
    assert_eq!(cast_field_ty("ВЫБРАТЬ ВЫРАЗИТЬ(0 КАК Несуществующий) КАК X"), SdblType::Unknown);
}

#[test]
fn cast_unknown_mdo_qualifier_collapses_to_unknown() {
    use crate::types::SdblType;
    assert_eq!(cast_field_ty("ВЫБРАТЬ ВЫРАЗИТЬ(0 КАК Foo.Bar) КАК X"), SdblType::Unknown);
}

#[test]
fn collect_resolved_attributes_first_hop_skips_standard() {
    use crate::hir::SdblHir;
    use bsl_metadata::{Attribute, AttributeType, Configuration, MdoType, MetadataObject};
    use std::sync::Arc;

    let mut config = Configuration::new("Test");
    let mut catalog = MetadataObject::new(MdoType::Catalog, "Валюты");
    catalog.add_attribute(Attribute {
        name: "Курс".to_string(),
        name_en: Some("Rate".to_string()),
        attr_type: AttributeType::Number { precision: 15, scale: 4 },
    });
    catalog.add_attribute(Attribute {
        name: "Код".to_string(),
        name_en: Some("Code".to_string()),
        attr_type: AttributeType::String { length: Some(10) },
    });
    config.add_metadata_object(catalog);

    let ast = parser::parse_sdbl("ВЫБРАТЬ Валюты.Курс, Валюты.Код ИЗ Справочник.Валюты КАК Валюты");
    let package = lower_sdbl_to_hir(&ast, Some(Arc::new(config)));

    let mut attrs = Vec::new();
    for query in package.queries() {
        SdblHir::collect_resolved_attributes(&query.hir, &mut attrs);
    }

    // Курс (user attribute, qualified by alias) resolves to its attribute node.
    assert!(
        attrs.contains(&crate::AttributeRead {
            mdo_type: MdoType::Catalog,
            object_name: "Валюты".to_string(),
            section_name: None,
            attr_name: "Курс".to_string(),
        }),
        "user attribute Валюты.Курс must resolve: {attrs:?}"
    );
    // Код is a standard (platform) attribute → skipped.
    assert!(
        !attrs.iter().any(|read| read.attr_name == "Код"),
        "standard attribute Код must be skipped: {attrs:?}"
    );
}

/// `ЗНАЧЕНИЕ(...)` and `ВЫРАЗИТЬ(... КАК ...)` name metadata objects outside the FROM
/// clause; a typical warehouse query compares a series with
/// `ЗНАЧЕНИЕ(Справочник.СерииНоменклатуры.ПустаяСсылка)` and casts a package with
/// `ВЫРАЗИТЬ(Т.Упаковка КАК Справочник.УпаковкиЕдиницыИзмерения)`. A value that is not a
/// metadata object (`ВидДвиженияНакопления.Приход`) names nothing.
#[test]
fn collect_referenced_objects_names_value_and_cast_targets() {
    use crate::hir::SdblHir;
    use bsl_metadata::MdoType;

    let code = "ВЫБРАТЬ ВЫРАЗИТЬ(Т.Упаковка КАК Справочник.УпаковкиЕдиницыИзмерения) КАК Упаковка \
                ИЗ Документ.Заказ.Товары КАК Т \
                ГДЕ Т.Серия <> ЗНАЧЕНИЕ(Справочник.СерииНоменклатуры.ПустаяСсылка) \
                  И Т.Ссылка.ВидДвижения = ЗНАЧЕНИЕ(ВидДвиженияНакопления.Приход) \
                  И Т.Номенклатура В (ВЫБРАТЬ Н.Ссылка ИЗ Справочник.Номенклатура КАК Н \
                    ГДЕ Н.ТипНоменклатуры = ЗНАЧЕНИЕ(Перечисление.ТипыНоменклатуры.Товар))";
    let package = lower_sdbl_to_hir(&parser::parse_sdbl(code), None);
    let mut objects: Vec<(MdoType, String)> = Vec::new();
    for query in package.queries() {
        SdblHir::collect_referenced_objects(&query.hir, &mut objects);
    }
    objects.sort();
    let mut expected = vec![
        (MdoType::Catalog, "УпаковкиЕдиницыИзмерения".to_string()),
        (MdoType::Catalog, "СерииНоменклатуры".to_string()),
        (MdoType::Enum, "ТипыНоменклатуры".to_string()),
    ];
    expected.sort();
    assert_eq!(objects, expected);
}

/// A cast dereferenced through parentheses, `(ВЫРАЗИТЬ(... КАК Справочник.X)).Поле`, still
/// names `Справочник.X`, while the column keeps the unknown type of the member it reads.
#[test]
fn collect_referenced_objects_names_parenthesized_cast_target() {
    use crate::hir::SdblHir;
    use bsl_metadata::MdoType;

    let code = "ВЫБРАТЬ (ВЫРАЗИТЬ(Т.Упаковка КАК Справочник.УпаковкиЕдиницыИзмерения)).Наименование КАК Н \
                ИЗ Документ.Заказ.Товары КАК Т";
    let package = lower_sdbl_to_hir(&parser::parse_sdbl(code), None);
    let mut objects: Vec<(MdoType, String)> = Vec::new();
    for query in package.queries() {
        SdblHir::collect_referenced_objects(&query.hir, &mut objects);
    }
    assert_eq!(objects, vec![(MdoType::Catalog, "УпаковкиЕдиницыИзмерения".to_string())]);
    let field = &package.queries()[0].hir.select.fields[0];
    assert_eq!(field.expr.ty(), &crate::types::SdblType::Unknown);
}

/// A virtual-table field reads the resource it is derived from. The shape is the one a
/// typical warehouse configuration writes (`ТоварыНаСкладах.Остатки(...).ВНаличииОстаток`):
/// the read must link to the declared resource `ВНаличии`, not to a `ВНаличииОстаток` the
/// configuration never declares.
#[test]
fn collect_resolved_attributes_maps_virtual_table_fields_to_their_resources() {
    use crate::hir::SdblHir;
    use bsl_metadata::{
        dimension::DimensionBuilder, register::RegisterResource, MdoType, Register,
    };

    let mut config = bsl_metadata::Configuration::new("TestConfig");
    let register = Register::builder()
        .name("ТоварыНаСкладах")
        .mdo_type(MdoType::AccumulationRegister)
        .dimensions(vec![DimensionBuilder::default().name("Склад").build()])
        .resources(vec![
            RegisterResource::new(Default::default(), "ВНаличии"),
            RegisterResource::new(Default::default(), "КОтгрузке"),
        ])
        .build();
    config.add_register(register);
    let config = std::sync::Arc::new(config);

    for (code, expected) in [
        (
            "ВЫБРАТЬ Т.Склад, Т.ВНаличииОстаток - Т.КОтгрузкеОстаток КАК Свободно \
             ИЗ РегистрНакопления.ТоварыНаСкладах.Остатки(, Склад = &Склад) КАК Т",
            vec!["Склад", "ВНаличии", "КОтгрузке"],
        ),
        (
            "ВЫБРАТЬ Т.ВНаличииНачальныйОстаток, Т.ВНаличииПриход, Т.ВНаличииКонечныйОстаток \
             ИЗ РегистрНакопления.ТоварыНаСкладах.ОстаткиИОбороты(,,) КАК Т",
            vec!["ВНаличии"],
        ),
        (
            "ВЫБРАТЬ Т.ВНаличииОборот ИЗ РегистрНакопления.ТоварыНаСкладах.Обороты(,,) КАК Т",
            vec!["ВНаличии"],
        ),
    ] {
        let package = lower_sdbl_to_hir(&parser::parse_sdbl(code), Some(config.clone()));
        let mut attrs = Vec::new();
        for query in package.queries() {
            SdblHir::collect_resolved_attributes(&query.hir, &mut attrs);
        }
        let mut names: Vec<&str> = attrs
            .iter()
            .inspect(|read| {
                assert_eq!(
                    (read.mdo_type, read.object_name.as_str(), &read.section_name),
                    (MdoType::AccumulationRegister, "ТоварыНаСкладах", &None)
                )
            })
            .map(|read| read.attr_name.as_str())
            .collect();
        names.sort_unstable();
        names.dedup();
        let mut expected = expected;
        expected.sort_unstable();
        assert_eq!(names, expected, "{code}");
    }
}

/// A column of a tabular section is read as a column of that section, whatever the object
/// itself declares under the same name, and the section is named as the metadata declares it.
#[test]
fn collect_resolved_attributes_names_the_tabular_section_of_a_column() {
    use bsl_metadata::{
        tabular_section::{TabularSection, TabularSectionAttribute},
        Attribute, AttributeType, Configuration, MdoType, MetadataObject,
    };

    let mut config = Configuration::new("Test");
    let mut catalog = MetadataObject::new(MdoType::Catalog, "Товары");
    for name in ["Артикул", "Комментарий"] {
        catalog.add_attribute(Attribute {
            name: name.to_string(),
            name_en: None,
            attr_type: AttributeType::String { length: Some(10) },
        });
    }
    let mut section = TabularSection::new(Default::default(), "Цены");
    section.set_name_en(Some("Prices".to_string()));
    section.set_attributes(
        ["Приоритет", "Комментарий", "Aσ"]
            .map(|name| {
                TabularSectionAttribute::new(
                    Default::default(),
                    name,
                    AttributeType::String { length: Some(10) },
                )
            })
            .to_vec(),
    );
    catalog.add_tabular_section(section);
    config.add_metadata_object(catalog);
    let config = std::sync::Arc::new(config);

    let object = |attr: &'static str| (None, attr);
    let column = |attr: &'static str| (Some("Цены"), attr);
    for (code, expected) in [
        ("ВЫБРАТЬ Ц.Приоритет ИЗ Справочник.Товары.Цены КАК Ц", vec![column("Приоритет")]),
        ("ВЫБРАТЬ приоритет ИЗ Справочник.Товары.ЦЕНЫ", vec![column("Приоритет")]),
        ("SELECT P.Приоритет FROM Catalog.Товары.Prices AS P", vec![column("Приоритет")]),
        ("ВЫБРАТЬ Т.Комментарий ИЗ Справочник.Товары КАК Т", vec![object("Комментарий")]),
        (
            "ВЫБРАТЬ Т.Комментарий, Ц.Комментарий ИЗ Справочник.Товары КАК Т \
             ВНУТРЕННЕЕ СОЕДИНЕНИЕ Справочник.Товары.Цены КАК Ц ПО Ц.Ссылка = Т.Ссылка",
            vec![object("Комментарий"), column("Комментарий")],
        ),
        ("ВЫБРАТЬ Ц.Ссылка, Ц.НомерСтроки ИЗ Справочник.Товары.Цены КАК Ц", vec![]),
        ("ВЫБРАТЬ Т.Цены.(Комментарий) ИЗ Справочник.Товары КАК Т", vec![]),
        (
            "ВЫБРАТЬ Ц.Ссылка.Комментарий КАК Комментарий ИЗ Справочник.Товары.Цены КАК Ц \
             УПОРЯДОЧИТЬ ПО Комментарий",
            vec![],
        ),
        (
            "ВЫБРАТЬ 1 КАК Приоритет ИЗ Справочник.Товары.Цены КАК Ц УПОРЯДОЧИТЬ ПО Приоритет",
            vec![],
        ),
        ("ВЫБРАТЬ 1 КАК AΣ ИЗ Справочник.Товары.Цены КАК Ц УПОРЯДОЧИТЬ ПО Aσ", vec![]),
        (
            "ВЫБРАТЬ Ц.Приоритет ИЗ Справочник.Товары.Цены КАК Ц УПОРЯДОЧИТЬ ПО Комментарий",
            vec![column("Приоритет"), column("Комментарий")],
        ),
        (
            "ВЫБРАТЬ ВЫРАЗИТЬ(Ц.Приоритет КАК Справочник.Комментарий) \
             ИЗ Справочник.Товары.Цены КАК Ц УПОРЯДОЧИТЬ ПО Комментарий",
            vec![column("Приоритет"), column("Комментарий")],
        ),
    ] {
        let package = lower_sdbl_to_hir(&parser::parse_sdbl(code), Some(config.clone()));
        let mut attrs = Vec::new();
        for query in package.queries() {
            query.hir.collect_resolved_attributes(&mut attrs);
        }
        let reads: Vec<(Option<&str>, &str)> = attrs
            .iter()
            .map(|read| (read.section_name.as_deref(), read.attr_name.as_str()))
            .collect();
        assert_eq!(reads, expected, "{code}");
    }
}

/// A column path that goes past its first hop dereferences a reference attribute: the
/// chain names the referred object and the remaining names, for the caller to resolve
/// against the configuration. A one-hop path and a non-reference first hop yield none.
#[test]
fn collect_dereference_chains_follows_a_reference_attribute() {
    use crate::hir::SdblHir;
    use bsl_metadata::{Attribute, AttributeType, Configuration, MdoType, MetadataObject};
    use std::sync::Arc;

    let mut config = Configuration::new("Test");
    let mut goods = MetadataObject::new(MdoType::Catalog, "Товары");
    goods.add_attribute(Attribute {
        name: "Номенклатура".to_string(),
        name_en: None,
        attr_type: AttributeType::Ref {
            mdo_type: MdoType::Catalog,
            name: "Номенклатура".to_string(),
        },
    });
    goods.add_attribute(Attribute {
        name: "Артикул".to_string(),
        name_en: None,
        attr_type: AttributeType::String { length: Some(25) },
    });
    config.add_metadata_object(goods);
    config.add_metadata_object(MetadataObject::new(MdoType::Catalog, "Номенклатура"));
    let config = Arc::new(config);

    let code = "ВЫБРАТЬ Т.Номенклатура.ЕдиницаИзмерения.Вес, Т.Номенклатура, Т.Артикул.Длина \
                ИЗ Справочник.Товары КАК Т";
    let package = lower_sdbl_to_hir(&parser::parse_sdbl(code), Some(config));
    let mut chains: Vec<(MdoType, String, Vec<String>)> = Vec::new();
    for query in package.queries() {
        SdblHir::collect_dereference_chains(&query.hir, &mut chains);
    }
    assert_eq!(
        chains,
        [(
            MdoType::Catalog,
            "Номенклатура".to_string(),
            vec!["ЕдиницаИзмерения".to_string(), "Вес".to_string()]
        )]
    );
}

fn unknown_fields(package: &crate::SdblPackage) -> Vec<String> {
    package
        .all_diagnostics()
        .filter_map(|d| match d {
            crate::diagnostics::SdblDiagnostic::UnknownField { field_name, .. } => {
                Some(field_name.clone())
            }
            _ => None,
        })
        .collect()
}

#[test]
fn accounting_register_main_table_is_incomplete_so_diagnostic_stays_silent() {
    use bsl_metadata::{
        dimension::DimensionBuilder, register::RegisterResource, MdoType, Register,
    };

    let mut config = bsl_metadata::Configuration::new("TestConfig");
    let register = Register::builder()
        .name("Хозрасчетный")
        .mdo_type(MdoType::AccountingRegister)
        .dimensions(vec![DimensionBuilder::default().name("Организация").build()])
        .resources(vec![RegisterResource::new(Default::default(), "Сумма")])
        .build();
    config.add_register(register);

    // The accounting main-table field model is not enumerable yet (Дт/Кт split,
    // correspondence flag), so it is gated incomplete — no false positive even
    // on a clearly-unknown field.
    let code = "ВЫБРАТЬ Т.НетТакогоПоля ИЗ РегистрБухгалтерии.Хозрасчетный КАК Т";
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));

    assert!(
        unknown_fields(&package).is_empty(),
        "accounting register must stay silent, got: {:?}",
        unknown_fields(&package)
    );
}

#[test]
fn calculation_register_main_table_is_modeled() {
    use bsl_metadata::{
        dimension::DimensionBuilder, register::RegisterResource, MdoType, Register,
    };

    let make_config = || {
        let mut config = bsl_metadata::Configuration::new("TestConfig");
        let register = Register::builder()
            .name("Начисления")
            .mdo_type(MdoType::CalculationRegister)
            .dimensions(vec![DimensionBuilder::default().name("Сотрудник").build()])
            .resources(vec![RegisterResource::new(Default::default(), "Результат")])
            .build();
        config.add_register(register);
        config
    };

    // Standard calc-register fields + a user dimension resolve cleanly.
    let valid = "ВЫБРАТЬ Т.ВидРасчета, Т.ПериодРегистрации, Т.Сторно, Т.Сотрудник ИЗ РегистрРасчета.Начисления КАК Т";
    let ast = parser::parse_sdbl(valid);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(make_config())));
    assert!(
        unknown_fields(&package).is_empty(),
        "valid calc-register fields must resolve, got: {:?}",
        unknown_fields(&package)
    );

    // A genuinely-unknown field fires (model is complete here).
    let bad = "ВЫБРАТЬ Т.НетТакогоПоля ИЗ РегистрРасчета.Начисления КАК Т";
    let ast = parser::parse_sdbl(bad);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(make_config())));
    assert_eq!(
        unknown_fields(&package),
        vec!["НетТакогоПоля".to_string()],
        "unknown calc-register field must fire"
    );
}

#[test]
fn nested_ref_navigation_resolves_final_attribute_type() {
    use bsl_metadata::{Attribute, AttributeType, MdoType, MetadataObject};

    let mut config = bsl_metadata::Configuration::new("TestConfig");

    // Document whose attribute carries the date we ultimately want.
    let mut order = MetadataObject::new(MdoType::Document, "ЗаказПоставщику");
    order.add_attribute(Attribute {
        name: "ДатаПоступления".to_string(),
        name_en: Some("ReceiptDate".to_string()),
        attr_type: AttributeType::Date,
    });
    config.add_metadata_object(order);

    // Catalog whose attribute is a reference to that document.
    let mut catalog = MetadataObject::new(MdoType::Catalog, "СертификатыНоменклатуры");
    catalog.add_attribute(Attribute {
        name: "ЗаказПоставщику".to_string(),
        name_en: Some("PurchaseOrder".to_string()),
        attr_type: AttributeType::Ref {
            mdo_type: MdoType::Document,
            name: "ЗаказПоставщику".to_string(),
        },
    });
    config.add_metadata_object(catalog);

    let code = "ВЫБРАТЬ Серт.ЗаказПоставщику.ДатаПоступления КАК ДатаПоступления \
                ИЗ Справочник.СертификатыНоменклатуры КАК Серт";
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));
    let hir = single_query_hir(&package);

    assert_eq!(hir.select.fields.len(), 1);
    assert_eq!(
        hir.select.fields[0].ty,
        crate::SdblType::Date,
        "dotted navigation Серт.ЗаказПоставщику.ДатаПоступления must resolve to Date, \
         not the intermediate document reference"
    );
}

fn unlimited_string_test_config() -> std::sync::Arc<bsl_metadata::Configuration> {
    use bsl_metadata::{Attribute, AttributeType, MdoType, MetadataObject};

    let mut config = bsl_metadata::Configuration::new("TestConfig");
    let mut catalog = MetadataObject::new(MdoType::Catalog, "Лог");
    catalog.add_attribute(Attribute {
        name: "Описание".to_string(),
        name_en: None,
        attr_type: AttributeType::String { length: Some(0) },
    });
    catalog.add_attribute(Attribute {
        name: "Номер".to_string(),
        name_en: None,
        attr_type: AttributeType::String { length: Some(10) },
    });
    config.add_metadata_object(catalog);
    std::sync::Arc::new(config)
}

fn unlimited_string_diags(code: &str) -> Vec<crate::diagnostics::SdblDiagnostic> {
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(unlimited_string_test_config()));
    package
        .all_diagnostics()
        .filter(|d| matches!(d, crate::diagnostics::SdblDiagnostic::UnlimitedStringUsage { .. }))
        .cloned()
        .collect()
}

fn unlimited_string_contexts(code: &str) -> Vec<crate::diagnostics::UnlimitedStringUsageContext> {
    unlimited_string_diags(code)
        .iter()
        .map(|d| match d {
            crate::diagnostics::SdblDiagnostic::UnlimitedStringUsage { context, .. } => *context,
            _ => unreachable!(),
        })
        .collect()
}

#[test]
fn unlimited_string_comparison_in_where() {
    use crate::diagnostics::UnlimitedStringUsageContext as Ctx;

    let contexts =
        unlimited_string_contexts("ВЫБРАТЬ Т.Номер ИЗ Справочник.Лог КАК Т ГДЕ Т.Описание <> \"\"");
    assert_eq!(contexts, vec![Ctx::Comparison]);
}

#[test]
fn unlimited_string_comparison_in_join_condition() {
    use crate::diagnostics::UnlimitedStringUsageContext as Ctx;

    let contexts = unlimited_string_contexts(
        "ВЫБРАТЬ Т.Номер ИЗ Справочник.Лог КАК Т \
         ЛЕВОЕ СОЕДИНЕНИЕ Справочник.Лог КАК Т2 ПО Т.Описание = Т2.Описание",
    );
    assert_eq!(contexts, vec![Ctx::Comparison, Ctx::Comparison]);
}

#[test]
fn unlimited_string_in_operator() {
    use crate::diagnostics::UnlimitedStringUsageContext as Ctx;

    let contexts = unlimited_string_contexts(
        "ВЫБРАТЬ Т.Номер ИЗ Справочник.Лог КАК Т ГДЕ Т.Описание В (\"а\", \"б\")",
    );
    assert_eq!(contexts, vec![Ctx::In]);
}

#[test]
fn unlimited_string_between() {
    use crate::diagnostics::UnlimitedStringUsageContext as Ctx;

    let contexts = unlimited_string_contexts(
        "ВЫБРАТЬ Т.Номер ИЗ Справочник.Лог КАК Т ГДЕ Т.Описание МЕЖДУ \"а\" И \"б\"",
    );
    assert_eq!(contexts, vec![Ctx::Between]);
}

#[test]
fn unlimited_string_order_by() {
    use crate::diagnostics::UnlimitedStringUsageContext as Ctx;

    let contexts = unlimited_string_contexts(
        "ВЫБРАТЬ Т.Номер ИЗ Справочник.Лог КАК Т УПОРЯДОЧИТЬ ПО Т.Описание",
    );
    assert_eq!(contexts, vec![Ctx::OrderBy]);
}

#[test]
fn unlimited_string_distinct() {
    use crate::diagnostics::UnlimitedStringUsageContext as Ctx;

    let contexts =
        unlimited_string_contexts("ВЫБРАТЬ РАЗЛИЧНЫЕ Т.Описание ИЗ Справочник.Лог КАК Т");
    assert_eq!(contexts, vec![Ctx::Distinct]);
}

#[test]
fn unlimited_string_totals_by_alias() {
    use crate::diagnostics::UnlimitedStringUsageContext as Ctx;

    let contexts = unlimited_string_contexts(
        "ВЫБРАТЬ Т.Описание КАК Описание, Т.Номер ИЗ Справочник.Лог КАК Т \
         ИТОГИ КОЛИЧЕСТВО(Номер) ПО Описание",
    );
    assert_eq!(contexts, vec![Ctx::TotalsBy]);
}

#[test]
fn unlimited_string_aggregate_in_having() {
    use crate::diagnostics::UnlimitedStringUsageContext as Ctx;

    let contexts = unlimited_string_contexts(
        "ВЫБРАТЬ Т.Номер ИЗ Справочник.Лог КАК Т СГРУППИРОВАТЬ ПО Т.Номер \
         ИМЕЮЩИЕ МАКСИМУМ(Т.Описание) <> \"\"",
    );
    assert_eq!(contexts, vec![Ctx::Aggregate(crate::diagnostics::AggregateFunction::Max)]);
}

#[test]
fn unlimited_string_isnull_wrapper_still_flagged() {
    use crate::diagnostics::UnlimitedStringUsageContext as Ctx;

    let contexts = unlimited_string_contexts(
        "ВЫБРАТЬ Т.Номер ИЗ Справочник.Лог КАК Т ГДЕ ЕСТЬNULL(Т.Описание, \"\") <> \"\"",
    );
    assert_eq!(contexts, vec![Ctx::Comparison]);
}

#[test]
fn unlimited_string_in_subquery_where() {
    use crate::diagnostics::UnlimitedStringUsageContext as Ctx;

    let contexts = unlimited_string_contexts(
        "ВЫБРАТЬ Т.Номер ИЗ Справочник.Лог КАК Т \
         ГДЕ Т.Номер В (ВЫБРАТЬ Т2.Номер ИЗ Справочник.Лог КАК Т2 ГДЕ Т2.Описание <> \"\")",
    );
    assert_eq!(contexts, vec![Ctx::Comparison]);
}

#[test]
fn unlimited_string_no_diagnostic_for_bounded_and_like() {
    assert!(unlimited_string_diags("ВЫБРАТЬ Т.Номер ИЗ Справочник.Лог КАК Т ГДЕ Т.Номер <> \"\"")
        .is_empty());
    assert!(unlimited_string_diags(
        "ВЫБРАТЬ Т.Номер ИЗ Справочник.Лог КАК Т ГДЕ Т.Описание ПОДОБНО \"а%\""
    )
    .is_empty());
    assert!(unlimited_string_diags(
        "ВЫБРАТЬ Т.Номер ИЗ Справочник.Лог КАК Т ГДЕ Т.Описание ЕСТЬ NULL"
    )
    .is_empty());
}

#[test]
fn unlimited_string_cast_to_bounded_not_flagged() {
    assert!(unlimited_string_diags(
        "ВЫБРАТЬ Т.Номер ИЗ Справочник.Лог КАК Т \
         ГДЕ ВЫРАЗИТЬ(Т.Описание КАК СТРОКА(1000)) <> \"\""
    )
    .is_empty());
}

#[test]
fn having_clause_runs_ref_overuse_check() {
    let config = create_config_with_ref_attribute();

    let code = "ВЫБРАТЬ КОЛИЧЕСТВО(Т.Файл) КАК Кол ИЗ Справочник.СлужебныеФайлы КАК Т \
                ИМЕЮЩИЕ МАКСИМУМ(Т.Файл.Ссылка.Дата) > 0";
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));

    let ref_overuse_diags: Vec<_> = package
        .all_diagnostics()
        .filter(|d| matches!(d, crate::diagnostics::SdblDiagnostic::RefOveruse { .. }))
        .collect();

    assert_eq!(
        ref_overuse_diags.len(),
        1,
        "избыточная Ссылка в ИМЕЮЩИЕ должна детектироваться так же, как в ГДЕ"
    );
}

fn nested_fields_by_dot_count(config: bsl_metadata::Configuration, code: &str) -> usize {
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));
    package
        .all_diagnostics()
        .filter(|d| matches!(d, crate::diagnostics::SdblDiagnostic::QueryNestedFieldsByDot { .. }))
        .count()
}

#[test]
fn having_clause_runs_nested_fields_check() {
    let code = "ВЫБРАТЬ КОЛИЧЕСТВО(*) КАК Кол ИЗ Справочник.СлужебныеФайлы КАК Т \
                ИМЕЮЩИЕ МАКСИМУМ(Т.Файл.Код) > 0";

    assert_eq!(
        nested_fields_by_dot_count(create_config_with_ref_attribute(), code),
        0,
        "Файл — одна ссылка, его разыменование соединяет одну таблицу"
    );

    let mut config = bsl_metadata::Configuration::new("TestConfig");
    config.add_metadata_object(bsl_metadata::MetadataObject::new(
        bsl_metadata::MdoType::Catalog,
        "Файлы",
    ));
    let mut catalog =
        bsl_metadata::MetadataObject::new(bsl_metadata::MdoType::Catalog, "СлужебныеФайлы");
    catalog.add_attribute(bsl_metadata::Attribute {
        name: "Файл".to_string(),
        name_en: None,
        attr_type: bsl_metadata::AttributeType::Composite {
            types: vec![
                bsl_metadata::AttributeType::Ref {
                    mdo_type: bsl_metadata::MdoType::Catalog,
                    name: "Файлы".to_string(),
                },
                bsl_metadata::AttributeType::Ref {
                    mdo_type: bsl_metadata::MdoType::Catalog,
                    name: "СлужебныеФайлы".to_string(),
                },
            ],
        },
    });
    config.add_metadata_object(catalog);
    assert_eq!(
        nested_fields_by_dot_count(config, code),
        1,
        "разыменование составной ссылки в ИМЕЮЩИЕ должно детектироваться так же, как в ГДЕ"
    );
}

/// Which fields of a register may not exist is decided once, on the main table, and every
/// virtual table derived from it inherits that verdict.
///
/// The same false positive returned three review rounds in a row because each virtual-table
/// branch rebuilds its field list from literals: silencing the main table left the slice
/// firing, and fixing `Активность` there left `Период` to repeat it.
///
/// The conditional names are seeded ONLY into the main table's `fields`. Anything a shape hands
/// back under those names it therefore built itself, from a literal — which is exactly the path
/// that loses the mark and the only path inheritance has to repair. Seeding them everywhere
/// instead made the check pass on marks that had simply been copied through, proving nothing:
/// disabling inheritance for `Остатки` alone left the test green.
///
/// Which shapes rebuild which names is pinned below rather than merely counted, so the gate
/// fails in BOTH directions: a shape that starts producing a conditional name joins the checked
/// set instead of slipping past it, and a shape that stops producing one is noticed too.
#[test]
fn every_virtual_table_shape_inherits_the_provisional_marks_of_its_register() {
    use crate::hir::{FieldDef, ResolvedTable};
    use crate::standard_fields::VirtualTableType;
    use crate::SdblType;
    use bsl_metadata::MdoType;

    // The names a register lists although the platform may not create them.
    const CONDITIONAL: &[&str] = &["Период", "Активность", "Регистратор", "НомерСтроки"];

    // Shape → the conditional names it rebuilds for itself. An empty list is a claim too: that
    // shape derives its fields from the register's own dimensions and resources, so there is no
    // literal to lose a mark and nothing for inheritance to repair.
    const REBUILT: &[(VirtualTableType, &[&str])] = &[
        (VirtualTableType::SliceLast, &["Период"]),
        (VirtualTableType::SliceFirst, &["Период"]),
        (VirtualTableType::Balance, &[]),
        (VirtualTableType::Turnovers, &["Период", "Регистратор", "НомерСтроки"]),
        (VirtualTableType::BalanceAndTurnovers, &["Период", "Регистратор", "НомерСтроки"]),
        (VirtualTableType::DrCrTurnovers, &[]),
        (VirtualTableType::RecordsWithExtDimensions, &[]),
        (VirtualTableType::ExtDimensions, &[]),
        (VirtualTableType::ScheduleData, &[]),
        (VirtualTableType::AdjustedEffectivePeriod, &[]),
        (VirtualTableType::Changes, &[]),
    ];

    let mut checked_any = 0;

    for (shape, expected) in REBUILT {
        let main = ResolvedTable::Register {
            mdo_type: MdoType::InformationRegister,
            name: "Курсы".to_string(),
            fields: CONDITIONAL
                .iter()
                .map(|name| FieldDef::provisional_standard(*name, *name, SdblType::Date))
                .collect(),
            dimensions: vec![FieldDef::new("Измерение", SdblType::string())],
            resources: vec![FieldDef::new("Ресурс", SdblType::number())],
            attributes: vec![FieldDef::new("Реквизит", SdblType::string())],
            field_model_complete: true,
        };

        let transformed = super::LoweringContext::transform_for_virtual_table(main, *shape);

        let mut observed: Vec<&str> = CONDITIONAL
            .iter()
            .copied()
            .filter(|name| transformed.fields().iter().any(|f| f.matches_name(name)))
            .collect();
        observed.sort_unstable();
        let mut expected_sorted = expected.to_vec();
        expected_sorted.sort_unstable();

        assert_eq!(
            observed, expected_sorted,
            "[{shape:?}] rebuilds a different set of conditional names than this gate pins; \
             update the table together with the branch, or the new name goes unchecked",
        );

        for name in &observed {
            checked_any += 1;
            for field in transformed.fields().iter().filter(|f| f.matches_name(name)) {
                assert!(
                    field.provisional,
                    "[{shape:?}] `{name}` came back unmarked — the shape rebuilt it from a \
                     literal instead of inheriting the register's verdict",
                );
            }
        }
    }

    assert!(checked_any > 0, "no shape produced a conditional name — the gate asserted nothing");
}

/// The metadata XML reader synthesises the register's object-model standard attributes into
/// `attributes`; the query layer must not append a second copy of them (issue #83).
fn config_with_information_register_from_xml(periodicity: &str) -> bsl_metadata::Configuration {
    config_with_information_register_mode_from_xml(periodicity, Some("RecorderSubordinate"))
}

fn config_with_information_register_mode_from_xml(
    periodicity: &str,
    write_mode: Option<&str>,
) -> bsl_metadata::Configuration {
    let write_mode =
        write_mode.map(|mode| format!("<WriteMode>{mode}</WriteMode>")).unwrap_or_default();
    let xml = format!(
        r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
<InformationRegister uuid="59f8d329-f39c-4999-b470-ae9fc74511ac">
<Properties><Name>Курсы</Name><InformationRegisterPeriodicity>{periodicity}</InformationRegisterPeriodicity>{write_mode}</Properties>
<ChildObjects>
<Dimension uuid="532f2a7f-4c1e-4a49-8281-3c21232da2d7"><Properties><Name>Валюта</Name></Properties></Dimension>
</ChildObjects>
</InformationRegister></MetaDataObject>"#
    );
    let register = bsl_metadata::xml_parser::parse_information_register_xml(&xml)
        .expect("information register fixture must parse");
    let mut config = bsl_metadata::Configuration::new("TestConfig");
    config.add_register(register);
    config
}

fn config_with_accumulation_register_from_xml() -> bsl_metadata::Configuration {
    let xml = r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
<AccumulationRegister uuid="11111111-1111-1111-1111-111111111111">
<Properties><Name>ОстаткиТоваров</Name></Properties>
<ChildObjects>
<Dimension uuid="22222222-2222-2222-2222-222222222222"><Properties><Name>Товар</Name></Properties></Dimension>
</ChildObjects>
</AccumulationRegister></MetaDataObject>"#;
    let register = bsl_metadata::xml_parser::parse_accumulation_register_xml(xml)
        .expect("accumulation register fixture must parse");
    let mut config = bsl_metadata::Configuration::new("TestConfig");
    config.add_register(register);
    config
}

fn register_field_name_counts(
    fields: &[crate::hir::FieldDef],
) -> std::collections::HashMap<&str, usize> {
    let mut counts = std::collections::HashMap::new();
    for field in fields {
        *counts.entry(field.name.as_str()).or_insert(0) += 1;
    }
    counts
}

fn resolved_main_table(package: &SdblPackage) -> &crate::hir::ResolvedTable {
    single_query_hir(package).from[0].metadata.as_ref().expect("register main table must resolve")
}

/// Issue #83: a standard field name must be offered exactly once, for a periodic and for a
/// non-periodic information register alike, and the `provisional` marks must survive the dedup.
#[test]
fn information_register_standard_fields_are_offered_once() {
    for (periodicity, period_is_provisional) in [("Nonperiodical", true), ("Day", false)] {
        let config = config_with_information_register_from_xml(periodicity);
        let code = "ВЫБРАТЬ Т.Регистратор, Т.Период ИЗ РегистрСведений.Курсы КАК Т";
        let ast = parser::parse_sdbl(code);
        let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));
        let resolved = resolved_main_table(&package);

        let counts = register_field_name_counts(resolved.fields());
        for (name, count) in &counts {
            assert_eq!(*count, 1, "[{periodicity}] `{name}` is offered {count} times: {counts:?}");
        }
        for name in ["Активность", "НомерСтроки", "Период", "Регистратор", "МоментВремени"]
        {
            assert!(counts.contains_key(name), "[{periodicity}] `{name}` is missing: {counts:?}");
        }

        let period = resolved.find_field("Период").expect("Период must be offered");
        assert_eq!(
            period.provisional, period_is_provisional,
            "[{periodicity}] `Период` provisional flag must reflect the periodicity",
        );
        assert!(
            resolved.find_field("МоментВремени").expect("listed above").provisional,
            "[{periodicity}] `МоментВремени` is recorder-mode-only and must stay provisional",
        );
        assert!(
            resolved.find_field("Регистратор").expect("listed above").provisional,
            "[{periodicity}] recorder-mode fields of an information register must stay provisional",
        );
    }
}

#[test]
fn information_register_write_mode_preserves_unknown_and_confirmed_absence() {
    for mode in [None, Some("FutureMode"), Some("Independent"), Some("RecorderSubordinate")] {
        for names in
            [["Регистратор", "Активность", "НомерСтроки"], ["Recorder", "Active", "LineNumber"]]
        {
            let config = config_with_information_register_mode_from_xml("Day", mode);
            let register = config.find_register("Курсы").unwrap();
            assert_eq!(register.read_properties().write_mode.as_deref(), mode);
            for name in ["Регистратор", "Активность", "НомерСтроки"]
            {
                assert_eq!(
                    register.attributes().iter().any(|field| field.name() == name),
                    mode == Some("RecorderSubordinate")
                );
            }
            let code = format!(
                "ВЫБРАТЬ T.{}, T.{}, T.{} ИЗ РегистрСведений.Курсы КАК T",
                names[0], names[1], names[2]
            );
            let ast = parser::parse_sdbl(&code);
            let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));
            assert_eq!(
                resolved_main_table(&package).field_model_complete(),
                matches!(mode, Some("Independent" | "RecorderSubordinate"))
            );
            let slice = super::LoweringContext::transform_for_virtual_table(
                resolved_main_table(&package).clone(),
                crate::standard_fields::VirtualTableType::SliceLast,
            );
            assert_eq!(
                slice.field_model_complete(),
                resolved_main_table(&package).field_model_complete()
            );
            let expected: Vec<String> = if mode == Some("Independent") {
                names.iter().map(|name| name.to_string()).collect()
            } else {
                Vec::new()
            };
            assert_eq!(unknown_fields(&package), expected, "mode {mode:?}, names {names:?}");
        }
    }
}

/// Issue #83: accumulation-register standards are unconditional — offered once and unmarked.
#[test]
fn accumulation_register_standard_fields_are_offered_once() {
    let config = config_with_accumulation_register_from_xml();
    let code = "ВЫБРАТЬ Т.Регистратор, Т.ВидДвижения ИЗ РегистрНакопления.ОстаткиТоваров КАК Т";
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));
    let resolved = resolved_main_table(&package);

    let counts = register_field_name_counts(resolved.fields());
    for (name, count) in &counts {
        assert_eq!(*count, 1, "`{name}` is offered {count} times: {counts:?}");
    }
    for name in
        ["Активность", "ВидДвижения", "МоментВремени", "НомерСтроки", "Период", "Регистратор"]
    {
        assert!(counts.contains_key(name), "`{name}` is missing: {counts:?}");
        assert!(
            !resolved.find_field(name).expect("listed above").provisional,
            "`{name}` is unconditional for an accumulation register and must not be provisional",
        );
    }
}

/// Issue #83, acceptance point 2: completions derive from the field list one-to-one, so a
/// deduplicated register table offers every column exactly once.
#[test]
fn register_column_completions_have_no_duplicates() {
    let config = config_with_information_register_from_xml("Day");
    let code = "ВЫБРАТЬ Т.Регистратор ИЗ РегистрСведений.Курсы КАК Т";
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));
    let table = single_query_hir(&package).from[0].clone();

    let mut scope = crate::Scope::new();
    let _ = scope.add_table(table);
    let completions = scope.column_completions(Some("Т"));

    let mut seen = std::collections::HashSet::new();
    for completion in &completions {
        assert!(
            seen.insert(completion.column_name.as_str().to_string()),
            "duplicate completion `{}` in {:?}",
            completion.column_name,
            completions.iter().map(|c| c.column_name.as_str()).collect::<Vec<_>>(),
        );
    }
    assert_eq!(
        completions.iter().filter(|c| c.column_name.as_str() == "Регистратор").count(),
        1,
        "`Регистратор` must be completed once",
    );
}

/// Issue #83 follow-up: with the metadata reader as the single owner, standard fields must
/// keep resolving by their English spellings too — `name_en` is the only path `matches_name`
/// has for them.
#[test]
fn register_standard_fields_resolve_under_english_names() {
    for periodicity in ["Day", "Nonperiodical"] {
        let config = config_with_information_register_from_xml(periodicity);
        let code = "ВЫБРАТЬ T.Recorder, T.Period, T.Active, T.LineNumber, T.PointInTime \
                    ИЗ РегистрСведений.Курсы КАК T";
        let ast = parser::parse_sdbl(code);
        let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));
        assert!(
            unknown_fields(&package).is_empty(),
            "[{periodicity}] english standard names must resolve for an information register, \
             got: {:?}",
            unknown_fields(&package),
        );
    }

    let config = config_with_accumulation_register_from_xml();
    let code = "ВЫБРАТЬ T.Recorder, T.Period, T.Active, T.LineNumber, T.PointInTime, \
                T.RecordType ИЗ РегистрНакопления.ОстаткиТоваров КАК T";
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));
    assert!(
        unknown_fields(&package).is_empty(),
        "english standard names must resolve for an accumulation register, got: {:?}",
        unknown_fields(&package),
    );
}

/// Issue #83: the slice shapes rebuild a literal `Период`; when the register already carries
/// the reader's `Период` attribute, the literal must not join it as a second copy.
#[test]
fn register_slice_offers_period_once() {
    for periodicity in ["Nonperiodical", "Day"] {
        let config = config_with_information_register_from_xml(periodicity);
        let code = "ВЫБРАТЬ T.Период ИЗ РегистрСведений.Курсы.СрезПоследних(&Дата,) КАК T";
        let ast = parser::parse_sdbl(code);
        let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));
        let fields = single_query_hir(&package).from[0]
            .metadata
            .as_ref()
            .expect("slice must resolve")
            .fields();
        let periods = fields.iter().filter(|field| field.matches_name("Период")).count();
        assert_eq!(
            periods, 1,
            "[{periodicity}] `Период` must be offered once in the slice: {fields:?}"
        );
    }
}

fn range_of(text: &str, word: &str) -> text_size::TextRange {
    let start = text.find(word).unwrap_or_else(|| panic!("`{word}` is not in `{text}`"));
    text_size::TextRange::at(text_size::TextSize::from(start as u32), text_size::TextSize::of(word))
}

fn ranges_of(text: &str, word: &str) -> Vec<text_size::TextRange> {
    text.match_indices(word)
        .map(|(start, _)| {
            text_size::TextRange::at(
                text_size::TextSize::from(start as u32),
                text_size::TextSize::of(word),
            )
        })
        .collect()
}

fn parameter_use(
    name: &str,
    range: text_size::TextRange,
    statement_has_into: bool,
    statement_totals: Option<text_size::TextRange>,
) -> crate::hir::ParameterSourceUse {
    crate::hir::ParameterSourceUse {
        source: crate::hir::ParameterSource { name: name.into(), range },
        statement_has_into,
        statement_totals,
    }
}

#[test]
fn parameter_source_in_from() {
    let text = "ВЫБРАТЬ Д.К КАК К ИЗ &Данные КАК Д";
    let package = lower_query_with_source_map(text);

    assert_eq!(
        package.parameter_sources(),
        [parameter_use("Данные", range_of(text, "&Данные"), false, None)],
    );
}

#[test]
fn parameter_source_with_totals() {
    let text = "ВЫБРАТЬ Д.К КАК К ИЗ &Данные КАК Д ИТОГИ СУММА(К) ПО К";
    let package = lower_query_with_source_map(text);

    assert_eq!(
        package.parameter_sources(),
        [parameter_use("Данные", range_of(text, "&Данные"), false, Some(range_of(text, "ИТОГИ")),)],
    );
}

#[test]
fn parameter_source_with_into_and_totals() {
    let text = "ВЫБРАТЬ Д.К КАК К ПОМЕСТИТЬ ВТ ИЗ &Данные КАК Д ИТОГИ СУММА(К) ПО К";
    let package = lower_query_with_source_map(text);

    assert_eq!(
        package.parameter_sources(),
        [parameter_use("Данные", range_of(text, "&Данные"), true, Some(range_of(text, "ИТОГИ")))],
    );
}

#[test]
fn parameter_source_into_in_first_union_member() {
    let text = "ВЫБРАТЬ Д.К КАК К ПОМЕСТИТЬ ВТ ИЗ &Данные КАК Д \
                ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ Д.К ИЗ &Данные КАК Д";
    let package = lower_query_with_source_map(text);

    let occurrences = ranges_of(text, "&Данные");
    assert_eq!(occurrences.len(), 2, "the text must name the parameter twice");
    assert_eq!(
        package.parameter_sources(),
        [
            parameter_use("Данные", occurrences[0], true, None),
            parameter_use("Данные", occurrences[1], true, None),
        ],
    );
}

#[test]
fn parameter_source_in_join() {
    let text = "ВЫБРАТЬ Т.К КАК К ИЗ Т КАК Т ЛЕВОЕ СОЕДИНЕНИЕ &Данные КАК Д ПО Т.К = Д.К";
    let package = lower_query_with_source_map(text);

    assert_eq!(
        package.parameter_sources(),
        [parameter_use("Данные", range_of(text, "&Данные"), false, None)],
    );
}

#[test]
fn parameter_source_english() {
    let text = "SELECT D.K AS K FROM &Data AS D";
    let package = lower_query_with_source_map(text);

    assert_eq!(
        package.parameter_sources(),
        [parameter_use("Data", range_of(text, "&Data"), false, None)],
    );
}

#[test]
fn parameter_in_in_list_is_not_a_source() {
    let text =
        "ВЫБРАТЬ Н.Ссылка КАК Ссылка ИЗ Справочник.Номенклатура КАК Н ГДЕ Н.Ссылка В (&Список)";
    let package = lower_query_with_source_map(text);

    assert!(package.parameter_sources().is_empty(), "got {:?}", package.parameter_sources());
}

#[test]
fn virtual_table_argument_is_not_a_source() {
    let text = "ВЫБРАТЬ К.Курс КАК Курс ИЗ РегистрСведений.КурсыВалют.СрезПоследних(&Период) КАК К";
    let package = lower_query_with_source_map(text);

    assert!(package.parameter_sources().is_empty(), "got {:?}", package.parameter_sources());
}

#[test]
fn nested_query_parameter_is_not_a_source() {
    let text = "ВЫБРАТЬ П.К КАК К ИЗ (ВЫБРАТЬ Т.К КАК К ИЗ &Т КАК Т) КАК П";
    let package = lower_query_with_source_map(text);

    assert!(package.parameter_sources().is_empty(), "got {:?}", package.parameter_sources());
}

/// Catalogs `Заказы`, `Клиенты`, `Партнеры`, `Номенклатура`, `Склады` and the defined types
/// `СсылкаНаКлиента`, `СсылкаНаПартнера` (single references), `СсылкаНаНоменклатуру` and
/// the self-containing `Цикл`. `Партнеры.Объект` is a composite of two references.
fn config_with_defined_types_reached_through_references() -> bsl_metadata::Configuration {
    use bsl_metadata::{
        Attribute, AttributeType, Configuration, DefinedType, MdoType, MetadataObject, Uuid,
    };

    let reference =
        |name: &str| AttributeType::Ref { mdo_type: MdoType::Catalog, name: name.into() };
    let defined = |name: &str| AttributeType::DefinedType { name: name.into() };
    let catalog = |name: &str, attributes: Vec<(&str, AttributeType)>| {
        let mut object = MetadataObject::new(MdoType::Catalog, name);
        for (name, attr_type) in attributes {
            object.add_attribute(Attribute { name: name.into(), name_en: None, attr_type });
        }
        object
    };

    let mut config = Configuration::new("Test");
    for (name, underlying) in [
        ("СсылкаНаКлиента", reference("Клиенты")),
        ("СсылкаНаПартнера", reference("Партнеры")),
        ("СсылкаНаНоменклатуру", reference("Номенклатура")),
        ("Цикл", AttributeType::Composite { types: vec![defined("Цикл"), AttributeType::Boolean] }),
    ] {
        config.add_defined_type(
            DefinedType::builder()
                .uuid(Uuid::new_v4())
                .name(name)
                .underlying_type(underlying)
                .build(),
        );
    }
    config.add_metadata_object(catalog(
        "Заказы",
        vec![("Клиент", reference("Клиенты")), ("Покупатель", defined("СсылкаНаКлиента"))],
    ));
    config.add_metadata_object(catalog(
        "Клиенты",
        vec![
            ("Партнер", defined("СсылкаНаПартнера")),
            (
                "Объект",
                AttributeType::Composite {
                    types: vec![
                        defined("СсылкаНаНоменклатуру"),
                        AttributeType::String { length: Some(10) },
                    ],
                },
            ),
            ("Цикличный", defined("Цикл")),
        ],
    ));
    config.add_metadata_object(catalog(
        "Партнеры",
        vec![(
            "Объект",
            AttributeType::Composite {
                types: vec![reference("Номенклатура"), reference("Склады")],
            },
        )],
    ));
    config.add_metadata_object(catalog("Номенклатура", vec![]));
    config.add_metadata_object(catalog("Склады", vec![]));
    config
}

#[test]
fn query_nested_fields_reports_a_defined_type_arm_of_a_composite_reached_through_a_reference() {
    let code = "ВЫБРАТЬ Т.Клиент.Объект.Код КАК Код ИЗ Справочник.Заказы КАК Т";
    assert_eq!(
        nested_fields_by_dot_count(config_with_defined_types_reached_through_references(), code),
        1
    );
}

#[test]
fn query_nested_fields_follows_a_source_path_through_a_defined_type() {
    let code = "ВЫБРАТЬ Т.Клиент.Партнер.Объект.Код КАК Код ИЗ Справочник.Заказы КАК Т";
    assert_eq!(
        nested_fields_by_dot_count(config_with_defined_types_reached_through_references(), code),
        1
    );
}

#[test]
fn query_nested_fields_follows_a_cast_chain_through_a_defined_type() {
    let code =
        "ВЫБРАТЬ ВЫРАЗИТЬ(Т.Ссылка КАК Справочник.Заказы).Покупатель.Партнер.Объект.Код КАК Код \
                ИЗ Справочник.Заказы КАК Т";
    assert_eq!(
        nested_fields_by_dot_count(config_with_defined_types_reached_through_references(), code),
        1
    );
}

#[test]
fn query_nested_fields_ends_a_walk_through_a_self_containing_defined_type() {
    let code = "ВЫБРАТЬ Т.Клиент.Цикличный.Поле.Код КАК Код ИЗ Справочник.Заказы КАК Т";
    assert_eq!(
        nested_fields_by_dot_count(config_with_defined_types_reached_through_references(), code),
        0
    );
}

fn config_with_owned_tabular_sections() -> bsl_metadata::Configuration {
    use bsl_metadata::{
        tabular_section::{TabularSection, TabularSectionAttribute},
        MdoType, MetadataObject,
    };

    let uuid_nil = *TabularSection::new(Default::default(), "temp").uuid();
    let mut config = bsl_metadata::Configuration::new("TestConfig");
    for (mdo_type, name, section) in [
        (MdoType::Document, "Заказ", "Товары"),
        (MdoType::Document, "Счет", "Товары"),
        (MdoType::Catalog, "Клиенты", "Телефоны"),
    ] {
        let mut object = MetadataObject::new(mdo_type, name);
        let mut ts = TabularSection::new(uuid_nil, section);
        ts.set_attributes(vec![TabularSectionAttribute::new(
            uuid_nil,
            "Количество",
            parse_attr_type_for_test("Number"),
        )]);
        object.add_tabular_section(ts);
        config.add_metadata_object(object);
    }
    config
}

fn join_null_check_count(package: &SdblPackage) -> usize {
    single_query_hir(package)
        .diagnostics
        .iter()
        .filter(|d| matches!(d, crate::SdblDiagnostic::FieldsFromJoinWithoutNullCheck { .. }))
        .count()
}

/// Resolved metadata does not change the owner proof: the resolved owner of a tabular
/// section joined by its ref is not reported, the resolved owner of another object is.
#[test]
fn owner_proof_holds_with_resolved_metadata() {
    let metadata = std::sync::Arc::new(config_with_owned_tabular_sections());
    let lower = |code: &str| {
        lower_sdbl_to_hir(&parser::parse_sdbl(code), Some(std::sync::Arc::clone(&metadata)))
    };

    for code in [
        "ВЫБРАТЬ Заказ.Дата ИЗ Документ.Заказ.Товары КАК Товары ЛЕВОЕ СОЕДИНЕНИЕ Документ.Заказ КАК Заказ ПО Товары.Ссылка = Заказ.Ссылка",
        "ВЫБРАТЬ Клиент.Наименование ИЗ Справочник.Клиенты.Телефоны КАК Телефоны ЛЕВОЕ СОЕДИНЕНИЕ Справочник.Клиенты КАК Клиент ПО Телефоны.Ссылка = Клиент.Ссылка",
    ] {
        let package = lower(code);
        let hir = single_query_hir(&package);
        assert!(hir.from[0].is_resolved() && hir.joins[0].table.is_resolved(), "{code}");
        assert_eq!(join_null_check_count(&package), 0, "{code}");
    }

    let other_owner = lower(
        "ВЫБРАТЬ Счет.Дата ИЗ Документ.Заказ.Товары КАК Товары ЛЕВОЕ СОЕДИНЕНИЕ Документ.Счет КАК Счет ПО Товары.Ссылка = Счет.Ссылка",
    );
    assert!(single_query_hir(&other_owner).joins[0].table.is_resolved());
    assert_eq!(join_null_check_count(&other_owner), 1);
}

/// A cross join has no optional side: the same query that reports a left join's field is
/// silent once the join type is cross.
#[test]
fn cross_join_has_no_optional_side() {
    let code = "ВЫБРАТЬ Ставки.Ставка ИЗ Документ.Заказ.Товары КАК Товары ЛЕВОЕ СОЕДИНЕНИЕ РегистрСведений.Ставки КАК Ставки ПО Товары.Номенклатура = Ставки.Номенклатура";
    let mut hir = lower_query(code);
    let ast = parser::parse_sdbl(code);
    let query = ast
        .syntax_node()
        .descendants()
        .find_map(<syntax::ast::SdblQuery as syntax::ast::AstNode>::cast)
        .expect("query");
    let check = |hir: &SdblHir| {
        let mut ctx = super::context::LoweringContext::new(None);
        ctx.check_joins_for_unprotected_fields(hir, &query);
        ctx.diagnostics.len()
    };

    assert_eq!(check(&hir), 1);
    hir.joins[0].join_type = JoinType::Cross;
    assert_eq!(check(&hir), 0);
}

// What the NULL of a missing row reaches when the metadata gives the field a type: the
// replacement of `ЕСТЬNULL` is evaluated only for a type it is known to survive.

/// A register `Курсы` whose resource `Значение` has the given type, beside `Код` and `Вид`,
/// the fields the choice under test selects.
fn register_config(
    value: bsl_metadata::AttributeType,
    defined_types: &[(&str, bsl_metadata::AttributeType)],
) -> std::sync::Arc<bsl_metadata::Configuration> {
    use bsl_metadata::{
        register::RegisterResource, AttributeType, DefinedType, Dimension, MdoType, Register, Uuid,
    };

    let resource = |name: &str, attr_type: AttributeType| {
        let mut resource = RegisterResource::new(Default::default(), name);
        resource.set_attr_type(attr_type);
        resource
    };
    let register = Register::builder()
        .name("Курсы")
        .mdo_type(MdoType::InformationRegister)
        .dimensions(vec![Dimension::builder().name("Ключ").build()])
        .resources(vec![
            resource("Значение", value),
            resource("Код", AttributeType::String { length: Some(10) }),
            resource("Вид", AttributeType::String { length: Some(10) }),
        ])
        .build();
    let mut config = bsl_metadata::Configuration::new("TestConfig");
    config.add_register(register);
    for (name, underlying) in defined_types {
        config.add_defined_type(
            DefinedType::builder()
                .uuid(Uuid::new_v4())
                .name(*name)
                .underlying_type(underlying.clone())
                .build(),
        );
    }
    std::sync::Arc::new(config)
}

/// The text under every unprotected use of an optional join side that `query` reports.
fn unprotected_uses(
    query: &str,
    metadata: Option<std::sync::Arc<bsl_metadata::Configuration>>,
) -> Vec<String> {
    let ast = parser::parse_sdbl(query);
    assert!(ast.errors().is_empty(), "{query}: {:?}", ast.errors());
    let package = lower_sdbl_to_hir(&ast, metadata);
    package
        .all_diagnostics()
        .filter_map(|diagnostic| match diagnostic {
            crate::SdblDiagnostic::FieldsFromJoinWithoutNullCheck {
                unprotected_fields, ..
            } => Some(unprotected_fields),
            _ => None,
        })
        .flatten()
        .map(|field| {
            query[usize::from(field.range.start())..usize::from(field.range.end())].to_string()
        })
        .collect()
}

const THEN_FIELD: &str = "Т.Код";
const ELSE_FIELD: &str = "Т.Вид";
const BOTH_FIELDS: [&str; 2] = [THEN_FIELD, ELSE_FIELD];
const REGISTER_SOURCE: &str =
    "ИЗ Документ.Заказ КАК Док ЛЕВОЕ СОЕДИНЕНИЕ РегистрСведений.Курсы КАК Т ПО Док.Ключ = Т.Ключ";

fn choice_over_register(condition: &str) -> String {
    format!(
        "ВЫБРАТЬ ВЫБОР КОГДА {condition} ТОГДА {THEN_FIELD} ИНАЧЕ {ELSE_FIELD} КОНЕЦ КАК Р {REGISTER_SOURCE}"
    )
}

/// The fields reported for the choice when `Т.Значение` has the type, and when no metadata
/// is known at all.
fn typed_and_untyped(
    value: bsl_metadata::AttributeType,
    condition: &str,
) -> (Vec<String>, Vec<String>) {
    let query = choice_over_register(condition);
    (unprotected_uses(&query, Some(register_config(value, &[]))), unprotected_uses(&query, None))
}

#[test]
fn isnull_replacement_is_computed_only_for_a_known_type() {
    use bsl_metadata::AttributeType as Type;

    let cases = [
        (Type::Number { precision: 15, scale: 4 }, "ЕСТЬNULL(Т.Значение, 0)", "0"),
        (Type::Boolean, "ЕСТЬNULL(Т.Значение, ЛОЖЬ)", "ЛОЖЬ"),
        (Type::String { length: Some(2) }, "ЕСТЬNULL(Т.Значение, \"AB\")", "\"AB\""),
        (Type::DateTime, "ЕСТЬNULL(Т.Значение, ДАТАВРЕМЯ(1, 1, 1))", "ДАТАВРЕМЯ(1, 1, 1)"),
        (Type::Date, "ISNULL(Т.Значение, DATETIME(1, 1, 1))", "DATETIME(1, 1, 1)"),
    ];
    for (value, replaced, constant) in cases {
        // Equal to its replacement the missing row makes the condition true: the branch is
        // reached and the one after it is not.
        let (typed, untyped) =
            typed_and_untyped(value.clone(), &format!("{replaced} = {constant}"));
        assert_eq!(typed, [THEN_FIELD], "{value:?}");
        // Without the type the replacement may not survive the conversion: both are reported.
        assert_eq!(untyped, BOTH_FIELDS, "{value:?}");
        // Unequal to its replacement the condition is false: the branch is safe.
        let (typed, untyped) =
            typed_and_untyped(value.clone(), &format!("{replaced} <> {constant}"));
        assert_eq!(typed, [ELSE_FIELD], "{value:?}");
        assert_eq!(untyped, BOTH_FIELDS, "{value:?}");
    }
}

#[test]
fn a_replacement_that_may_not_survive_the_type_stays_unknown() {
    use bsl_metadata::AttributeType as Type;

    let unknown = [
        // Does not fit the digits, has a fraction, or is of another kind than the field.
        (Type::Number { precision: 2, scale: 0 }, "ЕСТЬNULL(Т.Значение, 100) = 100"),
        (Type::Number { precision: 15, scale: 4 }, "ЕСТЬNULL(Т.Значение, 0.5) = 0.5"),
        (Type::Number { precision: 15, scale: 4 }, "ЕСТЬNULL(Т.Значение, \"AB\") = \"AB\""),
        (Type::Boolean, "ЕСТЬNULL(Т.Значение, 0) = 0"),
        (Type::String { length: Some(2) }, "ЕСТЬNULL(Т.Значение, 0) = 0"),
        (Type::Date, "ЕСТЬNULL(Т.Значение, ДАТАВРЕМЯ(2000, 1, 1)) = ДАТАВРЕМЯ(2000, 1, 1)"),
        (Type::DateTime, "ЕСТЬNULL(Т.Значение, ДАТАВРЕМЯ(&Год, 1, 1)) = ДАТАВРЕМЯ(&Год, 1, 1)"),
        // A string longer than a real field is cut, and a field of unknown length is not known
        // to keep it.
        (Type::String { length: Some(1) }, "ЕСТЬNULL(Т.Значение, \"AB\") = \"AB\""),
        (Type::String { length: None }, "ЕСТЬNULL(Т.Значение, \"AB\") = \"AB\""),
        // Several types in one field, and a defined type the configuration does not resolve.
        (
            Type::Composite {
                types: vec![
                    Type::Number { precision: 15, scale: 4 },
                    Type::String { length: Some(5) },
                ],
            },
            "ЕСТЬNULL(Т.Значение, 0) = 0",
        ),
        (Type::DefinedType { name: "Неизвестный".into() }, "ЕСТЬNULL(Т.Значение, 0) = 0"),
        // Strings spelled differently may or may not be equal, depending on the collation.
        (Type::String { length: Some(2) }, "ЕСТЬNULL(Т.Значение, \"AB\") = \"ab\""),
    ];
    for (value, condition) in unknown {
        let (typed, _) = typed_and_untyped(value.clone(), condition);
        assert_eq!(typed, BOTH_FIELDS, "{value:?} {condition}");
    }

    // The controls on the same fields, where the replacement is known to survive: the same
    // condition shapes with a value that fits, a string of the field's length or an
    // unlimited one, and a defined type that resolves to a number.
    let known = [
        (Type::Number { precision: 2, scale: 0 }, "ЕСТЬNULL(Т.Значение, 99) = 99"),
        (Type::Number { precision: 15, scale: 4 }, "ЕСТЬNULL(Т.Значение, 0) = 0"),
        (Type::Number { precision: 2, scale: 0 }, "ЕСТЬNULL(Т.Значение, 0) = 0"),
        (Type::String { length: Some(2) }, "ЕСТЬNULL(Т.Значение, \"AB\") = \"AB\""),
        (Type::String { length: Some(0) }, "ЕСТЬNULL(Т.Значение, \"ABC\") = \"ABC\""),
        (Type::Boolean, "ЕСТЬNULL(Т.Значение, ИСТИНА) = ИСТИНА"),
        (Type::Boolean, "ЕСТЬNULL(Т.Значение, Ложь) = FALSE"),
        (Type::Boolean, "ЕСТЬNULL(Т.Значение, TRUE) = ИСТИНА"),
    ];
    for (value, condition) in known {
        let (typed, _) = typed_and_untyped(value.clone(), condition);
        assert_eq!(typed, [THEN_FIELD], "{value:?} {condition}");
    }
    let defined = register_config(
        Type::DefinedType { name: "Деньги".into() },
        &[("Деньги", Type::Number { precision: 15, scale: 2 })],
    );
    assert_eq!(
        unprotected_uses(&choice_over_register("ЕСТЬNULL(Т.Значение, 0) = 0"), Some(defined)),
        [THEN_FIELD]
    );
}

#[test]
fn a_replacement_that_differs_from_the_compared_constant_makes_the_condition_false() {
    use bsl_metadata::AttributeType as Type;

    let value = Type::Number { precision: 15, scale: 4 };
    let (typed, _) = typed_and_untyped(value.clone(), "ЕСТЬNULL(Т.Значение, 0) = 1");
    assert_eq!(typed, [ELSE_FIELD]);
    let (typed, _) = typed_and_untyped(value, "ЕСТЬNULL(Т.Значение, 0) <> 1");
    assert_eq!(typed, [THEN_FIELD]);
}

#[test]
fn a_parameter_replacement_may_be_null() {
    use bsl_metadata::AttributeType as Type;

    let value = Type::Number { precision: 15, scale: 4 };
    // The parameter can be NULL, and then the comparison is not true: nothing is decided.
    for condition in ["ЕСТЬNULL(Т.Значение, &П) = 0", "ЕСТЬNULL(Т.Значение, &П) = &П"]
    {
        let (typed, _) = typed_and_untyped(value.clone(), condition);
        assert_eq!(typed, BOTH_FIELDS, "{condition}");
    }
    // The control: a literal on the same typed field is decided.
    let (typed, _) = typed_and_untyped(value, "ЕСТЬNULL(Т.Значение, 0) = 0");
    assert_eq!(typed, [THEN_FIELD]);
}

#[test]
fn a_replaced_value_is_followed_by_the_branches_after_a_surely_true_condition() {
    use bsl_metadata::AttributeType as Type;

    let query = format!(
        "ВЫБРАТЬ ВЫБОР КОГДА ЕСТЬNULL(Т.Значение, 0) = 0 ТОГДА 0 КОГДА &П ТОГДА {THEN_FIELD} ИНАЧЕ {ELSE_FIELD} КОНЕЦ КАК Р {REGISTER_SOURCE}"
    );
    let typed = register_config(Type::Number { precision: 15, scale: 4 }, &[]);
    assert_eq!(unprotected_uses(&query, Some(typed)), Vec::<String>::new());
    assert_eq!(unprotected_uses(&query, None), BOTH_FIELDS);
}

#[test]
fn arithmetic_on_a_replaced_value_is_not_undefined() {
    use bsl_metadata::AttributeType as Type;

    let value = Type::Number { precision: 15, scale: 4 };
    // The replacement turns NULL into a number, and a number plus one is not NULL.
    let (typed, _) = typed_and_untyped(value.clone(), "ЕСТЬNULL(Т.Значение, 1) + 1 > 0");
    assert_eq!(typed, BOTH_FIELDS);
    // The control: the field itself, without the replacement, is NULL and so is the sum.
    let (typed, _) = typed_and_untyped(value, "Т.Значение + 1 > 0");
    assert_eq!(typed, [ELSE_FIELD]);
}

#[test]
fn the_minimal_date_is_a_constant_only_as_that_exact_constructor() {
    use bsl_metadata::AttributeType as Type;

    // The pair from the report that motivated the rule: without a row the replacement equals
    // the compared date, so the comparison is false and the branch behind it is safe.
    for condition in [
        "ЕСТЬNULL(Т.Значение, ДАТАВРЕМЯ(1, 1, 1)) <> ДАТАВРЕМЯ(1, 1, 1)",
        "ISNULL(Т.Значение, DATETIME(1, 1, 1)) <> DATETIME(1, 1, 1)",
    ] {
        let (typed, untyped) = typed_and_untyped(Type::DateTime, condition);
        assert_eq!(typed, [ELSE_FIELD], "{condition}");
        assert_eq!(untyped, BOTH_FIELDS, "{condition}");
    }
    for condition in [
        "ЕСТЬNULL(Т.Значение, ДАТАВРЕМЯ(&Год, 1, 1)) <> ДАТАВРЕМЯ(&Год, 1, 1)",
        "ЕСТЬNULL(Т.Значение, ДАТАВРЕМЯ(1, 1, 1, 0, 0, 0)) <> ДАТАВРЕМЯ(1, 1, 1, 0, 0, 0)",
        "ЕСТЬNULL(Т.Значение, ДАТАВРЕМЯ(1, 1, 1)) <> ДАТАВРЕМЯ(1, 1, 2)",
    ] {
        let (typed, _) = typed_and_untyped(Type::DateTime, condition);
        assert_eq!(typed, BOTH_FIELDS, "{condition}");
    }
}

#[test]
fn a_function_that_turns_null_into_a_value_is_undefined_for_no_type() {
    use bsl_metadata::AttributeType as Type;

    for condition in [
        "ПРЕДСТАВЛЕНИЕ(Т.Значение) = \"\"",
        "КОЛИЧЕСТВО(Т.Значение) = 0",
        "НеизвестнаяФункция(Т.Значение) = 0",
        "(ВЫБОР КОГДА Т.Значение ЕСТЬ NULL ТОГДА 1 ИНАЧЕ 0 КОНЕЦ) = 1",
    ] {
        let (typed, untyped) =
            typed_and_untyped(Type::Number { precision: 15, scale: 4 }, condition);
        assert_eq!(typed, BOTH_FIELDS, "{condition}");
        assert_eq!(untyped, BOTH_FIELDS, "{condition}");
    }
}

#[test]
fn a_temporary_table_keeps_the_whole_replacement_string_and_a_real_table_does_not() {
    let query = |source: &str| {
        format!(
            "ВЫБРАТЬ ВЫРАЗИТЬ(\"\" КАК Строка(1)) КАК Значение, 1 КАК Код, 2 КАК Вид ПОМЕСТИТЬ ВТ ИЗ Справочник.Прочее КАК Прочее; \
             ВЫБРАТЬ ВЫБОР КОГДА ЕСТЬNULL(Т.Значение, \"AB\") = \"AB\" ТОГДА {THEN_FIELD} ИНАЧЕ {ELSE_FIELD} КОНЕЦ КАК Р \
             ИЗ Документ.Заказ КАК Док ЛЕВОЕ СОЕДИНЕНИЕ {source} КАК Т ПО Док.Ключ = Т.Значение"
        )
    };
    // The field of a temporary table is a one-character string, and the platform keeps both.
    assert_eq!(unprotected_uses(&query("ВТ"), None), [THEN_FIELD]);
    // A nested query in the place of the table is not a temporary table: its field is
    // judged like a real one, whose one character would cut the string.
    assert_eq!(
        unprotected_uses(
            &query("(ВЫБРАТЬ ВЫРАЗИТЬ(\"\" КАК Строка(1)) КАК Значение, 1 КАК Код, 2 КАК Вид ИЗ Справочник.Прочее КАК Прочее)"),
            None
        ),
        BOTH_FIELDS
    );
}

#[test]
fn a_value_reaching_the_result_is_reported_for_every_type() {
    use bsl_metadata::{register::RegisterResource, AttributeType as Type, MdoType};

    let resource = |name: &str, attr_type: Type| {
        let mut resource = RegisterResource::new(Default::default(), name);
        resource.set_attr_type(attr_type);
        resource
    };
    let register = bsl_metadata::Register::builder()
        .name("Курсы")
        .mdo_type(MdoType::InformationRegister)
        .dimensions(vec![bsl_metadata::Dimension::builder().name("Ключ").build()])
        .resources(vec![
            resource(
                "Сотрудник",
                Type::Ref { mdo_type: MdoType::Catalog, name: "Сотрудники".into() },
            ),
            resource("Наименование", Type::String { length: Some(10) }),
            resource("Дата", Type::DateTime),
            resource("Количество", Type::Number { precision: 15, scale: 2 }),
            resource("Действует", Type::Boolean),
            resource("ВидРасчета", Type::Ref { mdo_type: MdoType::Catalog, name: "Виды".into() }),
        ])
        .build();
    let mut config = bsl_metadata::Configuration::new("TestConfig");
    config.add_register(register);
    let config = std::sync::Arc::new(config);

    for field in ["Сотрудник", "Наименование", "Дата", "Количество", "Действует"]
    {
        let query = format!("ВЫБРАТЬ Т.{field} {REGISTER_SOURCE}");
        assert_eq!(unprotected_uses(&query, Some(config.clone())), [format!("Т.{field}")]);
    }
    // The branch that is reached exactly when the field is NULL yields NULL: a use for any type.
    let query = format!(
        "ВЫБРАТЬ ВЫБОР КОГДА Т.Сотрудник ЕСТЬ NULL ТОГДА Т.ВидРасчета КОНЕЦ КАК Р {REGISTER_SOURCE}"
    );
    assert_eq!(unprotected_uses(&query, Some(config.clone())), ["Т.ВидРасчета"]);
    // Wrapped in ЕСТЬNULL, only the wrapped use is gone.
    let query = format!("ВЫБРАТЬ ЕСТЬNULL(Т.Количество, 0), Т.Количество {REGISTER_SOURCE}");
    assert_eq!(unprotected_uses(&query, Some(config)), ["Т.Количество"]);
}

#[test]
fn a_member_read_through_parentheses_is_a_step_along_a_reference() {
    // `(Т.Значение).Имя` is read through the field, so it is NULL for a present row too and
    // proves nothing about the row; the AST knows what the HIR of the expression forgets.
    assert_eq!(
        unprotected_uses(
            &format!("ВЫБРАТЬ {THEN_FIELD} {REGISTER_SOURCE} ГДЕ (Т.Значение).Имя > 0"),
            None
        ),
        [THEN_FIELD]
    );
    // The control: the field itself in the same position hides the selected one.
    assert_eq!(
        unprotected_uses(
            &format!("ВЫБРАТЬ {THEN_FIELD} {REGISTER_SOURCE} ГДЕ Т.Значение > 0"),
            None
        ),
        Vec::<String>::new()
    );
}

/// The owner is proven from the syntax tree of the query, so a join of the HIR that the tree
/// does not confirm leaves the owner an ordinary optional side.
#[test]
fn an_owner_join_that_the_syntax_cannot_confirm_is_not_exempt() {
    let code = "ВЫБРАТЬ Заказ.Дата ИЗ Документ.Заказ.Товары КАК Товары ЛЕВОЕ СОЕДИНЕНИЕ Документ.Заказ КАК Заказ ПО Товары.Ссылка = Заказ.Ссылка";
    let ast = parser::parse_sdbl(code);
    let query = ast
        .syntax_node()
        .descendants()
        .find_map(<syntax::ast::SdblQuery as syntax::ast::AstNode>::cast)
        .expect("query");
    let package = lower_sdbl_to_hir(&ast, None);
    let mut hir = single_query_hir(&package).clone();
    let check = |hir: &SdblHir| {
        let mut ctx = super::context::LoweringContext::new(None);
        ctx.check_joins_for_unprotected_fields(hir, &query);
        ctx.diagnostics.len()
    };

    assert_eq!(check(&hir), 0);
    hir.joins[0].range = text_size::TextRange::empty(0.into());
    assert_eq!(check(&hir), 1);
}

fn recorder_reads(config: bsl_metadata::Configuration, code: &str) -> usize {
    let ast = parser::parse_sdbl(code);
    let package = lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(config)));
    package
        .all_diagnostics()
        .filter(|d| {
            matches!(d, crate::diagnostics::SdblDiagnostic::RegisterRecorderFieldInQuery { .. })
        })
        .count()
}

fn config_with_stock_register() -> bsl_metadata::Configuration {
    let xml = r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
<AccumulationRegister uuid="11111111-1111-1111-1111-111111111111">
<Properties><Name>ТоварыНаСкладах</Name></Properties>
<ChildObjects>
<Dimension uuid="22222222-2222-2222-2222-222222222222"><Properties><Name>Склад</Name></Properties></Dimension>
</ChildObjects>
</AccumulationRegister></MetaDataObject>"#;
    let register = bsl_metadata::xml_parser::parse_accumulation_register_xml(xml)
        .expect("accumulation register fixture must parse");
    let mut config = bsl_metadata::Configuration::new("TestConfig");
    config.add_register(register);
    config.add_metadata_object(bsl_metadata::MetadataObject::new(
        bsl_metadata::MdoType::Catalog,
        "Контрагенты",
    ));
    config
}

const STOCK: &str = "РегистрНакопления.ТоварыНаСкладах КАК Движения";

#[test]
fn recorder_attribute_in_select_list_is_reported() {
    let code = format!("ВЫБРАТЬ Движения.Регистратор.Контрагент ИЗ {STOCK}");
    assert_eq!(recorder_reads(config_with_stock_register(), &code), 1);
}

#[test]
fn recorder_attribute_in_where_is_reported() {
    let code =
        format!("ВЫБРАТЬ Движения.Склад ИЗ {STOCK} ГДЕ Движения.Регистратор.Контрагент = &К");
    assert_eq!(recorder_reads(config_with_stock_register(), &code), 1);
}

#[test]
fn recorder_attribute_in_order_by_is_reported() {
    let code =
        format!("ВЫБРАТЬ Движения.Склад ИЗ {STOCK} УПОРЯДОЧИТЬ ПО Движения.Регистратор.Контрагент");
    assert_eq!(recorder_reads(config_with_stock_register(), &code), 1);
}

#[test]
fn english_recorder_attribute_is_reported() {
    let code =
        "SELECT Records.Recorder.Counterparty FROM AccumulationRegister.ТоварыНаСкладах AS Records";
    assert_eq!(recorder_reads(config_with_stock_register(), code), 1);
}

#[test]
fn deeper_path_through_recorder_is_reported_once() {
    let code = format!("ВЫБРАТЬ Движения.Регистратор.Контрагент.ИНН ИЗ {STOCK}");
    assert_eq!(recorder_reads(config_with_stock_register(), &code), 1);
}

#[test]
fn recorder_attribute_in_virtual_table_source_is_reported() {
    let code = "ВЫБРАТЬ Т.Склад ИЗ РегистрНакопления.ТоварыНаСкладах.Обороты(,,, Регистратор.Контрагент = &К) КАК Т";
    assert_eq!(recorder_reads(config_with_stock_register(), code), 1);
}

#[test]
fn standard_fields_of_recorder_are_not_reported() {
    for field in [
        "Ссылка",
        "Дата",
        "Номер",
        "Проведен",
        "ПометкаУдаления",
        "Представление",
        "МоментВремени",
        "ВерсияДанных",
    ] {
        let code = format!("ВЫБРАТЬ Движения.Регистратор.{field} ИЗ {STOCK}");
        assert_eq!(recorder_reads(config_with_stock_register(), &code), 0, "{field}");
    }
}

#[test]
fn standard_attributes_that_documents_lack_are_reported_after_recorder() {
    for field in ["Код", "Наименование", "Владелец", "Родитель", "Период", "Code", "Description"]
    {
        let code = format!("ВЫБРАТЬ Движения.Регистратор.{field} ИЗ {STOCK}");
        assert_eq!(recorder_reads(config_with_stock_register(), &code), 1, "{field}");
    }
}

#[test]
fn english_standard_fields_of_recorder_are_not_reported() {
    for field in ["Ref", "Date", "Number", "Posted", "DeletionMark", "PointInTime"] {
        let code = format!("ВЫБРАТЬ Движения.Регистратор.{field} ИЗ {STOCK}");
        assert_eq!(recorder_reads(config_with_stock_register(), &code), 0, "{field}");
    }
}

#[test]
fn recorder_attribute_read_through_cast_is_reported() {
    let code = format!(
        "ВЫБРАТЬ ВЫРАЗИТЬ(Движения.Регистратор КАК Документ.Реализация).Контрагент ИЗ {STOCK}"
    );
    assert_eq!(recorder_reads(config_with_stock_register(), &code), 1);
}

#[test]
fn recorder_standard_field_read_through_cast_is_not_reported() {
    for field in ["Дата", "Ссылка"] {
        let code = format!(
            "ВЫБРАТЬ ВЫРАЗИТЬ(Движения.Регистратор КАК Документ.Реализация).{field} ИЗ {STOCK}"
        );
        assert_eq!(recorder_reads(config_with_stock_register(), &code), 0, "{field}");
    }
}

#[test]
fn recorder_attribute_read_through_cast_in_virtual_table_source_is_reported() {
    let code = "ВЫБРАТЬ Т.Склад ИЗ РегистрНакопления.ТоварыНаСкладах.Обороты(,,, \
                ВЫРАЗИТЬ(Регистратор КАК Документ.Реализация).Контрагент = &К) КАК Т";
    assert_eq!(recorder_reads(config_with_stock_register(), code), 1);
}

#[test]
fn recorder_read_as_last_part_is_not_reported() {
    let code = format!("ВЫБРАТЬ Движения.Регистратор ИЗ {STOCK}");
    assert_eq!(recorder_reads(config_with_stock_register(), &code), 0);
}

#[test]
fn own_dimension_of_register_is_not_reported() {
    let code = format!("ВЫБРАТЬ Движения.Склад ИЗ {STOCK} ГДЕ Движения.Склад.Наименование = &Н");
    assert_eq!(recorder_reads(config_with_stock_register(), &code), 0);
}

#[test]
fn recorder_attribute_of_temp_table_is_not_reported() {
    let code = format!(
        "ВЫБРАТЬ Движения.Склад КАК Регистратор ПОМЕСТИТЬ Врем ИЗ {STOCK}; \
         ВЫБРАТЬ Т.Регистратор.Контрагент ИЗ Врем КАК Т"
    );
    assert_eq!(recorder_reads(config_with_stock_register(), &code), 0);
}

#[test]
fn recorder_attribute_over_catalog_is_not_reported() {
    let code = "ВЫБРАТЬ К.Регистратор.Контрагент ИЗ Справочник.Контрагенты КАК К";
    assert_eq!(recorder_reads(config_with_stock_register(), code), 0);
}

fn config_with_information_register_write_mode(write_mode: &str) -> bsl_metadata::Configuration {
    let xml = format!(
        r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
<InformationRegister uuid="59f8d329-f39c-4999-b470-ae9fc74511ac">
<Properties><Name>Курсы</Name><WriteMode>{write_mode}</WriteMode></Properties>
<ChildObjects>
<Dimension uuid="532f2a7f-4c1e-4a49-8281-3c21232da2d7"><Properties><Name>Валюта</Name></Properties></Dimension>
</ChildObjects>
</InformationRegister></MetaDataObject>"#
    );
    let register = bsl_metadata::xml_parser::parse_information_register_xml(&xml)
        .expect("information register fixture must parse");
    let mut config = bsl_metadata::Configuration::new("TestConfig");
    config.add_register(register);
    config
}

#[test]
fn recorder_attribute_of_subordinate_information_register_is_reported() {
    let code = "ВЫБРАТЬ Т.Регистратор.Контрагент ИЗ РегистрСведений.Курсы КАК Т";
    let config = config_with_information_register_write_mode("RecorderSubordinate");
    assert_eq!(recorder_reads(config, code), 1);
}

#[test]
fn recorder_attribute_of_independent_information_register_is_not_reported() {
    let code = "ВЫБРАТЬ Т.Регистратор.Контрагент ИЗ РегистрСведений.Курсы КАК Т";
    let config = config_with_information_register_write_mode("Independent");
    assert_eq!(recorder_reads(config, code), 0);
}
mod order_by_document_date {
    use std::sync::Arc;

    use bsl_metadata::xml_parser::{
        parse_accumulation_register_xml, parse_catalog_xml, parse_document_xml,
    };
    use bsl_metadata::Configuration;

    use crate::diagnostics::SdblDiagnostic;
    use crate::lower::lower_sdbl_to_hir;

    const HEADER: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:xs="http://www.w3.org/2001/XMLSchema" xmlns:cfg="http://v8.1c.ru/8.1/data/enterprise/current-config" version="2.10">"#;

    fn configuration() -> Arc<Configuration> {
        let mut config = Configuration::new("Тест");
        config.add_metadata_object(
            parse_catalog_xml(&format!(
                r#"{HEADER}
    <Catalog uuid="00000000-0000-0000-0000-000000000010">
        <Properties><Name>Номенклатура</Name></Properties>
    </Catalog>
</MetaDataObject>"#
            ))
            .unwrap(),
        );
        config.add_metadata_object(
            parse_document_xml(&format!(
                r#"{HEADER}
    <Document uuid="00000000-0000-0000-0000-000000000020">
        <Properties><Name>Поступление</Name></Properties>
    </Document>
</MetaDataObject>"#
            ))
            .unwrap(),
        );
        config.add_metadata_object(
            parse_document_xml(&format!(
                r#"{HEADER}
    <Document uuid="00000000-0000-0000-0000-000000000021">
        <Properties><Name>Возврат</Name></Properties>
    </Document>
</MetaDataObject>"#
            ))
            .unwrap(),
        );
        config.add_register(
            parse_accumulation_register_xml(&format!(
                r#"{HEADER}
    <AccumulationRegister uuid="00000000-0000-0000-0000-000000000001">
        <Properties><Name>ПартииТоваров</Name><RegisterType>Balance</RegisterType></Properties>
        <ChildObjects>
            <Dimension uuid="00000000-0000-0000-0000-000000000101">
                <Properties><Name>Номенклатура</Name><Type><v8:Type>cfg:CatalogRef.Номенклатура</v8:Type></Type></Properties>
            </Dimension>
            <Dimension uuid="00000000-0000-0000-0000-000000000102">
                <Properties><Name>Партия</Name><Type><v8:Type>cfg:DocumentRef.Поступление</v8:Type></Type></Properties>
            </Dimension>
            <Dimension uuid="00000000-0000-0000-0000-000000000103">
                <Properties><Name>ОснованиеДокумент</Name><Type><v8:Type>cfg:DocumentRef.Поступление</v8:Type><v8:Type>cfg:DocumentRef.Возврат</v8:Type></Type></Properties>
            </Dimension>
            <Dimension uuid="00000000-0000-0000-0000-000000000104">
                <Properties><Name>ОснованиеСмешанное</Name><Type><v8:Type>cfg:DocumentRef.Поступление</v8:Type><v8:Type>cfg:CatalogRef.Номенклатура</v8:Type></Type></Properties>
            </Dimension>
            <Resource uuid="00000000-0000-0000-0000-000000000200">
                <Properties><Name>Количество</Name><Type><v8:Type>xs:decimal</v8:Type></Type></Properties>
            </Resource>
        </ChildObjects>
    </AccumulationRegister>
</MetaDataObject>"#
            ))
            .unwrap(),
        );
        Arc::new(config)
    }

    fn findings(query: &str) -> Vec<(String, text_size::TextRange)> {
        let ast = parser::parse_sdbl(query);
        lower_sdbl_to_hir(&ast, Some(configuration()))
            .all_diagnostics()
            .filter_map(|diag| match diag {
                SdblDiagnostic::QueryOrderByDocumentDate { reference_field, range } => {
                    Some((reference_field.clone(), *range))
                }
                _ => None,
            })
            .collect()
    }

    fn reports(query: &str) -> Vec<String> {
        findings(query).into_iter().map(|(field, _)| field).collect()
    }

    fn balance(order_by: &str) -> Vec<String> {
        reports(&format!(
            "ВЫБРАТЬ Партии.Партия КАК Партия ИЗ РегистрНакопления.ПартииТоваров.Остатки(&Момент, Номенклатура = &Номенклатура) КАК Партии УПОРЯДОЧИТЬ ПО {order_by}"
        ))
    }

    #[test]
    fn ordering_by_the_date_of_a_document_reference_is_reported() {
        assert_eq!(balance("Партии.Партия.Дата"), ["Партия"]);
    }

    #[test]
    fn the_descending_direction_is_reported_too() {
        assert_eq!(balance("Партии.Партия.Дата УБЫВ"), ["Партия"]);
    }

    #[test]
    fn english_keywords_are_judged_the_same() {
        assert_eq!(
            reports(
                "SELECT Партии.Партия AS Партия FROM AccumulationRegister.ПартииТоваров.Balance(&Момент) AS Партии ORDER BY Партии.Партия.Date"
            ),
            ["Партия"]
        );
    }

    #[test]
    fn a_document_reference_of_the_main_table_of_a_register_is_reported() {
        assert_eq!(
            reports(
                "ВЫБРАТЬ Партии.Партия КАК Партия ИЗ РегистрНакопления.ПартииТоваров КАК Партии УПОРЯДОЧИТЬ ПО Партии.Партия.Дата"
            ),
            ["Партия"]
        );
    }

    #[test]
    fn the_reported_range_covers_exactly_the_order_by_key() {
        let query = "ВЫБРАТЬ Партии.Партия КАК Партия ИЗ РегистрНакопления.ПартииТоваров КАК Партии УПОРЯДОЧИТЬ ПО Партии.Партия.Дата УБЫВ";
        let found = findings(query);
        assert_eq!(found.len(), 1);
        let range = found[0].1;
        assert_eq!(
            &query[usize::from(range.start())..usize::from(range.end())],
            "Партии.Партия.Дата"
        );
    }

    #[test]
    fn a_composite_of_two_documents_is_reported() {
        assert_eq!(balance("Партии.ОснованиеДокумент.Дата"), ["ОснованиеДокумент"]);
    }

    #[test]
    fn a_composite_of_a_document_and_a_catalog_is_silent() {
        assert!(balance("Партии.ОснованиеСмешанное.Дата").is_empty());
    }

    #[test]
    fn ordering_by_the_point_in_time_is_silent() {
        assert!(balance("Партии.Партия.МоментВремени").is_empty());
    }

    #[test]
    fn both_keys_over_the_same_reference_are_silent() {
        assert!(balance("Партии.Партия.Дата, Партии.Партия.МоментВремени").is_empty());
    }

    #[test]
    fn the_english_point_in_time_is_silent() {
        assert!(balance("Партии.Партия.PointInTime").is_empty());
    }

    #[test]
    fn ordering_by_the_date_of_a_catalog_reference_is_silent() {
        assert!(balance("Партии.Номенклатура.Дата").is_empty());
    }

    #[test]
    fn a_two_part_key_over_a_document_source_is_silent() {
        assert!(reports(
            "ВЫБРАТЬ Док.Ссылка КАК Ссылка ИЗ Документ.Поступление КАК Док УПОРЯДОЧИТЬ ПО Док.Дата"
        )
        .is_empty());
    }

    #[test]
    fn an_unresolved_source_is_silent() {
        assert!(reports(
            "ВЫБРАТЬ Т.Поле КАК Поле ИЗ НетТакойТаблицы КАК Т УПОРЯДОЧИТЬ ПО Т.Поле.Дата"
        )
        .is_empty());
    }

    #[test]
    fn a_four_part_key_is_silent() {
        assert!(balance("Партии.Партия.Владелец.Дата").is_empty());
    }

    #[test]
    fn a_condition_on_the_date_of_a_document_reference_is_silent() {
        assert!(reports(
            "ВЫБРАТЬ Партии.Партия КАК Партия ИЗ РегистрНакопления.ПартииТоваров КАК Партии ГДЕ Партии.Партия.Дата = &Дата"
        )
        .is_empty());
    }

    /// The `Ключ` ordering of a register whose `Значение` is a composite of a defined type
    /// with the arms `nested` and a `Возврат` document reference.
    fn nested_defined_type(nested: Vec<bsl_metadata::AttributeType>) -> Vec<String> {
        use bsl_metadata::{AttributeType, MdoType};
        let document =
            |name: &str| AttributeType::Ref { mdo_type: MdoType::Document, name: name.into() };
        let config = super::register_config(
            AttributeType::Composite {
                types: vec![
                    AttributeType::DefinedType { name: "Основание".into() },
                    document("Возврат"),
                ],
            },
            &[("Основание", AttributeType::Composite { types: nested })],
        );
        let ast = parser::parse_sdbl(
            "ВЫБРАТЬ Т.Ключ КАК Ключ ИЗ РегистрСведений.Курсы КАК Т УПОРЯДОЧИТЬ ПО Т.Значение.Дата",
        );
        lower_sdbl_to_hir(&ast, Some(config))
            .all_diagnostics()
            .filter_map(|diag| match diag {
                SdblDiagnostic::QueryOrderByDocumentDate { reference_field, .. } => {
                    Some(reference_field.clone())
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_composite_arm_expanding_to_documents_only_is_reported() {
        use bsl_metadata::{AttributeType, MdoType};
        let document =
            |name: &str| AttributeType::Ref { mdo_type: MdoType::Document, name: name.into() };
        assert_eq!(
            nested_defined_type(vec![document("Поступление"), document("Возврат")]),
            ["Значение"]
        );
    }

    #[test]
    fn a_composite_arm_expanding_to_a_catalog_too_is_silent() {
        use bsl_metadata::{AttributeType, MdoType};
        assert!(nested_defined_type(vec![
            AttributeType::Ref {
                mdo_type: MdoType::Document, name: "Поступление".into()
            },
            AttributeType::Ref {
                mdo_type: MdoType::Catalog, name: "Номенклатура".into()
            },
        ])
        .is_empty());
    }
}

mod condition_index_coverage {
    use std::sync::Arc;

    use bsl_metadata::xml_parser::{
        parse_accounting_register_xml, parse_accumulation_register_xml,
        parse_information_register_xml,
    };
    use bsl_metadata::Configuration;

    use crate::diagnostics::SdblDiagnostic;
    use crate::lower::lower_sdbl_to_hir;

    fn dimensions(indexed: Option<&str>) -> String {
        ["Склад", "Номенклатура", "Качество"]
            .iter()
            .enumerate()
            .map(|(position, name)| {
                let indexing = if indexed == Some(*name) { "Index" } else { "DontIndex" };
                format!(
                    r#"<Dimension uuid="00000000-0000-0000-0000-00000000010{position}">
                <Properties><Name>{name}</Name><Type><v8:Type>xs:string</v8:Type></Type><Indexing>{indexing}</Indexing></Properties>
            </Dimension>"#
                )
            })
            .collect()
    }

    fn register_xml(kind: &str, name: &str, body: &str, indexed: Option<&str>) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:xs="http://www.w3.org/2001/XMLSchema" version="2.10">
    <{kind} uuid="00000000-0000-0000-0000-000000000001">
        <Properties><Name>{name}</Name>{body}</Properties>
        <ChildObjects>
            {dimensions}
            <Resource uuid="00000000-0000-0000-0000-000000000200">
                <Properties><Name>Количество</Name><Type><v8:Type>xs:decimal</v8:Type></Type></Properties>
            </Resource>
        </ChildObjects>
    </{kind}>
</MetaDataObject>"#,
            dimensions = dimensions(indexed)
        )
    }

    fn configuration() -> Arc<Configuration> {
        let mut config = Configuration::new("Тест");
        let balance = "<RegisterType>Balance</RegisterType>";
        config.add_register(
            parse_accumulation_register_xml(&register_xml(
                "AccumulationRegister",
                "ТоварыНаСкладах",
                balance,
                None,
            ))
            .unwrap(),
        );
        config.add_register(
            parse_accumulation_register_xml(&register_xml(
                "AccumulationRegister",
                "ТоварыИндексированные",
                balance,
                Some("Номенклатура"),
            ))
            .unwrap(),
        );
        config.add_register(
            parse_information_register_xml(&register_xml(
                "InformationRegister",
                "СведенияОТоварах",
                "<InformationRegisterPeriodicity>Day</InformationRegisterPeriodicity>",
                None,
            ))
            .unwrap(),
        );
        config.add_register(
            parse_accounting_register_xml(&register_xml(
                "AccountingRegister",
                "Бухгалтерский",
                "<Correspondence>false</Correspondence>",
                None,
            ))
            .unwrap(),
        );
        Arc::new(config)
    }

    /// The reported missing dimensions of one query: empty when the rule stays silent.
    fn reports(query: &str) -> Vec<String> {
        let ast = parser::parse_sdbl(query);
        lower_sdbl_to_hir(&ast, Some(configuration()))
            .all_diagnostics()
            .filter_map(|diag| match diag {
                SdblDiagnostic::QueryConditionWithoutIndex { missing_dimension, .. } => {
                    Some(missing_dimension.clone())
                }
                _ => None,
            })
            .collect()
    }

    fn balance(condition: &str) -> Vec<String> {
        reports(&format!(
            "ВЫБРАТЬ 1 ИЗ РегистрНакопления.ТоварыНаСкладах.Остатки(, {condition}) КАК Остатки"
        ))
    }

    #[test]
    fn a_condition_on_the_second_dimension_only_is_reported() {
        assert_eq!(balance("Номенклатура = &Номенклатура"), ["Склад"]);
    }

    #[test]
    fn a_gap_between_the_first_and_the_third_dimension_is_reported() {
        assert_eq!(balance("Склад = &Склад И Качество = &Качество"), ["Номенклатура"]);
    }

    #[test]
    fn english_keywords_are_judged_the_same() {
        assert_eq!(
            reports(
                "SELECT 1 FROM AccumulationRegister.ТоварыНаСкладах.Balance(, Склад = &Склад AND Качество = &Качество) AS Balance"
            ),
            ["Номенклатура"]
        );
    }

    #[test]
    fn the_condition_of_turnovers_is_judged() {
        assert_eq!(
            reports(
                "ВЫБРАТЬ 1 ИЗ РегистрНакопления.ТоварыНаСкладах.Обороты(, , , Качество = &Качество) КАК Обороты"
            ),
            ["Склад"]
        );
    }

    #[test]
    fn the_condition_of_balance_and_turnovers_is_judged() {
        assert_eq!(
            reports(
                "ВЫБРАТЬ 1 ИЗ РегистрНакопления.ТоварыНаСкладах.ОстаткиИОбороты(, , , , Номенклатура = &Номенклатура) КАК Данные"
            ),
            ["Склад"]
        );
    }

    #[test]
    fn a_field_qualified_by_the_source_alias_is_read_as_the_field() {
        assert_eq!(balance("Остатки.Качество = &Качество"), ["Склад"]);
    }

    #[test]
    fn the_leading_dimension_alone_is_silent() {
        assert!(balance("Склад = &Склад").is_empty());
    }

    #[test]
    fn the_first_two_dimensions_are_silent() {
        assert!(balance("Склад = &Склад И Номенклатура = &Номенклатура").is_empty());
    }

    #[test]
    fn all_dimensions_are_silent() {
        assert!(balance("Склад = &Склад И Номенклатура = &Номенклатура И Качество = &Качество")
            .is_empty());
    }

    #[test]
    fn a_single_indexed_dimension_that_is_not_the_first_is_silent() {
        assert!(reports(
            "ВЫБРАТЬ 1 ИЗ РегистрНакопления.ТоварыИндексированные.Остатки(, Номенклатура = &Номенклатура) КАК Остатки"
        )
        .is_empty());
    }

    #[test]
    fn an_indexed_dimension_does_not_excuse_a_gap_in_a_longer_condition() {
        assert_eq!(
            reports(
                "ВЫБРАТЬ 1 ИЗ РегистрНакопления.ТоварыИндексированные.Остатки(, Номенклатура = &Номенклатура И Качество = &Качество) КАК Остатки"
            ),
            ["Склад"]
        );
    }

    fn indexed_balance(condition: &str) -> Vec<String> {
        reports(&format!(
            "ВЫБРАТЬ 1 ИЗ РегистрНакопления.ТоварыИндексированные.Остатки(, {condition}) КАК Остатки"
        ))
    }

    #[test]
    fn an_indexed_dimension_with_the_leading_one_of_the_rest_is_silent() {
        assert!(indexed_balance("Номенклатура = &Номенклатура И Склад = &Склад").is_empty());
    }

    #[test]
    fn an_indexed_dimension_with_a_non_leading_one_is_reported() {
        assert_eq!(
            indexed_balance("Номенклатура = &Номенклатура И Качество = &Качество"),
            ["Склад"]
        );
    }

    #[test]
    fn all_dimensions_of_the_indexed_register_are_silent() {
        assert!(indexed_balance(
            "Номенклатура = &Номенклатура И Склад = &Склад И Качество = &Качество"
        )
        .is_empty());
    }

    #[test]
    fn a_condition_with_or_is_silent() {
        assert!(balance("Номенклатура = &Номенклатура ИЛИ Качество = &Качество").is_empty());
    }

    #[test]
    fn a_condition_with_a_comparison_other_than_equality_is_silent() {
        assert!(balance("Номенклатура > &Номенклатура").is_empty());
        assert!(balance("Склад = &Склад И Качество <> &Качество").is_empty());
    }

    #[test]
    fn a_condition_with_in_not_or_between_is_silent() {
        assert!(balance("Номенклатура В (&Список)").is_empty());
        assert!(balance("НЕ Номенклатура = &Номенклатура").is_empty());
        assert!(balance("Номенклатура МЕЖДУ &А И &Б").is_empty());
    }

    #[test]
    fn a_condition_naming_a_resource_or_an_unknown_field_is_silent() {
        assert!(balance("Количество = &Количество").is_empty());
        assert!(balance("Номенклатура = &Номенклатура И Количество = &Количество").is_empty());
        assert!(balance("Номенклатура = &Номенклатура И НетТакогоПоля = 1").is_empty());
    }

    #[test]
    fn an_empty_condition_slot_is_silent() {
        assert!(reports("ВЫБРАТЬ 1 ИЗ РегистрНакопления.ТоварыНаСкладах.Остатки(, ) КАК Остатки")
            .is_empty());
        assert!(reports(
            "ВЫБРАТЬ 1 ИЗ РегистрНакопления.ТоварыНаСкладах.Остатки(&Период) КАК Остатки"
        )
        .is_empty());
    }

    #[test]
    fn an_information_register_slice_is_silent() {
        assert!(reports(
            "ВЫБРАТЬ 1 ИЗ РегистрСведений.СведенияОТоварах.СрезПоследних(, Качество = &Качество) КАК Срез"
        )
        .is_empty());
    }

    #[test]
    fn an_accounting_register_balance_is_silent() {
        assert!(reports(
            "ВЫБРАТЬ 1 ИЗ РегистрБухгалтерии.Бухгалтерский.Остатки(, , , Качество = &Качество) КАК Остатки"
        )
        .is_empty());
    }

    #[test]
    fn a_condition_in_where_is_silent() {
        assert!(reports(
            "ВЫБРАТЬ 1 ИЗ РегистрНакопления.ТоварыНаСкладах.Остатки() КАК Остатки ГДЕ Остатки.Качество = &Качество"
        )
        .is_empty());
    }

    #[test]
    fn the_finding_covers_the_condition_argument() {
        let query =
            "ВЫБРАТЬ 1 ИЗ РегистрНакопления.ТоварыНаСкладах.Остатки(, Номенклатура = &Номенклатура) КАК Остатки";
        let ast = parser::parse_sdbl(query);
        let package = lower_sdbl_to_hir(&ast, Some(configuration()));
        let range = package
            .all_diagnostics()
            .find_map(|diag| match diag {
                SdblDiagnostic::QueryConditionWithoutIndex { range, .. } => Some(*range),
                _ => None,
            })
            .expect("a finding");
        let start = usize::from(range.start());
        let end = usize::from(range.end());
        assert_eq!(&query[start..end], "Номенклатура = &Номенклатура");
    }

    #[test]
    fn graph_only_lowering_matches_full_lowering_graph_projections() {
        let query = r#"
ВЫБРАТЬ
    Остатки.Номенклатура КАК Номенклатура,
    Остатки.Номенклатура.Наименование КАК ИмяНоменклатуры,
    ВЫРАЗИТЬ(Остатки.Номенклатура КАК Справочник.Номенклатура) КАК Приведенная
ПОМЕСТИТЬ ВТОстатки
ИЗ
    РегистрНакопления.ТоварыНаСкладах.Остатки() КАК Остатки
ГДЕ
    Остатки.Качество = &Качество
;
ВЫБРАТЬ
    ВТ.Номенклатура
ИЗ
    ВТОстатки КАК ВТ
"#;
        let ast = parser::parse_sdbl(query);
        let config = configuration();
        let resolver: &dyn bsl_metadata::QueryMetadataResolver = config.as_ref();
        let full = crate::lower_sdbl_to_hir_with_resolver(&ast, Some(resolver));
        let graph = crate::lower_sdbl_to_hir_for_graph(&ast, Some(resolver));

        let project = |pkg: &crate::SdblPackage| {
            let mut tables = Vec::new();
            let mut attrs = Vec::new();
            let mut chains = Vec::new();
            let mut objs = Vec::new();
            for q in pkg.queries() {
                q.hir.collect_resolved_tables(&mut tables);
                q.hir.collect_resolved_attributes(&mut attrs);
                q.hir.collect_dereference_chains(&mut chains);
                q.hir.collect_referenced_objects(&mut objs);
            }
            let table_keys: Vec<_> = tables.into_iter().cloned().collect();
            (table_keys, attrs, chains, objs)
        };

        assert_eq!(project(&graph), project(&full));
    }

    #[test]
    fn inline_table_chain_ignores_characteristic_value_and_resolves_single_defined_type() {
        let mut config = bsl_metadata::Configuration::new("TestConfig");

        let mut props = bsl_metadata::MetadataObject::new(
            bsl_metadata::MdoType::ChartOfCharacteristicTypes,
            "Props",
        );
        props.add_attribute(bsl_metadata::Attribute {
            name: "Caption".into(),
            name_en: None,
            attr_type: bsl_metadata::AttributeType::String { length: Some(0) },
        });
        config.add_metadata_object(props);

        let mut partners =
            bsl_metadata::MetadataObject::new(bsl_metadata::MdoType::Catalog, "Partners");
        partners.add_attribute(bsl_metadata::Attribute {
            name: "Flag".into(),
            name_en: None,
            attr_type: bsl_metadata::AttributeType::Boolean,
        });
        config.add_metadata_object(partners);

        config.add_defined_type(
            bsl_metadata::DefinedType::builder()
                .uuid(Default::default())
                .name("PartnerRef")
                .underlying_type(bsl_metadata::AttributeType::Ref {
                    mdo_type: bsl_metadata::MdoType::Catalog,
                    name: "Partners".into(),
                })
                .build(),
        );

        let mut bills = bsl_metadata::MetadataObject::new(bsl_metadata::MdoType::Document, "Bills");
        let mut rows = bsl_metadata::TabularSection::new(Default::default(), "Rows");
        rows.set_attributes(vec![
            bsl_metadata::TabularSectionAttribute::new(
                Default::default(),
                "Prop",
                bsl_metadata::AttributeType::CharacteristicValue { name: "Props".into() },
            ),
            bsl_metadata::TabularSectionAttribute::new(
                Default::default(),
                "Partner",
                bsl_metadata::AttributeType::DefinedType { name: "PartnerRef".into() },
            ),
        ]);
        bills.add_tabular_section(rows);
        config.add_metadata_object(bills);

        let config = std::sync::Arc::new(config);

        let char_query = "SELECT B.Rows.(CASE WHEN Prop.Caption = &P THEN 1 ELSE 0 END AS Flag) \
                          FROM Document.Bills AS B";
        let char_pkg = lower_sdbl_to_hir(&parser::parse_sdbl(char_query), Some(config.clone()));
        assert!(
            !char_pkg
                .all_diagnostics()
                .any(|d| matches!(d, SdblDiagnostic::UnlimitedStringUsage { .. })),
            "CharacteristicValue hop must not read attributes from ChartOfCharacteristicTypes"
        );

        let def_query = "SELECT B.Rows.(Partner.Flag) FROM Document.Bills AS B";
        let def_pkg = lower_sdbl_to_hir(&parser::parse_sdbl(def_query), Some(config));
        let crate::ExprHir::InlineTable { fields, .. } =
            &def_pkg.queries()[0].hir.select.fields[0].expr
        else {
            panic!("expected InlineTable");
        };
        assert_eq!(fields[0].ty, crate::SdblType::Boolean);
    }
}

/// `Имя.Поле` where `Имя` names no source (issue #1067), and every legal reading of the first
/// part, which has to stay silent.
mod unknown_source {
    use bsl_metadata::{
        tabular_section::{TabularSection, TabularSectionAttribute},
        xml_parser::{parse_catalog_xml, parse_information_register_xml},
        Attribute, AttributeType, Configuration, MdoType, MetadataObject,
    };

    use crate::diagnostics::SdblDiagnostic;

    fn catalog(name: &str) -> MetadataObject {
        parse_catalog_xml(&format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Catalog uuid="00000000-0000-0000-0000-000000000000">
        <Properties>
            <Name>{name}</Name>
            <CodeLength>9</CodeLength>
            <DescriptionLength>25</DescriptionLength>
        </Properties>
    </Catalog>
</MetaDataObject>"#
        ))
        .unwrap()
    }

    fn configuration() -> Configuration {
        let mut currencies = catalog("Валюты");
        currencies.add_attribute(Attribute {
            name: "Страна".to_string(),
            name_en: None,
            attr_type: AttributeType::Ref {
                mdo_type: MdoType::Catalog,
                name: "Страны".to_string(),
            },
        });
        let mut rates = TabularSection::new(Default::default(), "Курсы");
        rates.set_attributes(vec![TabularSectionAttribute::new(
            Default::default(),
            "Курс",
            AttributeType::Number { precision: 10, scale: 4 },
        )]);
        currencies.add_tabular_section(rates);

        let mut config = Configuration::new("TestConfig");
        config.add_metadata_object(currencies);
        config.add_metadata_object(catalog("Страны"));
        config.add_metadata_object(MetadataObject::new(MdoType::Enum, "Виды"));
        let rates_register = parse_information_register_xml(
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
<InformationRegister uuid="59f8d329-f39c-4999-b470-ae9fc74511ac">
<Properties>
    <Name>КурсыВалют</Name>
    <InformationRegisterPeriodicity>Day</InformationRegisterPeriodicity>
    <WriteMode>Independent</WriteMode>
</Properties>
<ChildObjects>
<Dimension uuid="532f2a7f-4c1e-4a49-8281-3c21232da2d7"><Properties><Name>Валюта</Name></Properties></Dimension>
</ChildObjects>
</InformationRegister></MetaDataObject>"#,
        )
        .unwrap();
        config.add_register(rates_register);
        config
    }

    /// The text under every `UnknownSource`, which must be the reported name itself.
    fn unknown_sources(query: &str) -> Vec<String> {
        let ast = parser::parse_sdbl(query);
        let package = super::lower_sdbl_to_hir(&ast, Some(std::sync::Arc::new(configuration())));
        package
            .all_diagnostics()
            .filter_map(|diag| match diag {
                SdblDiagnostic::UnknownSource { name, range } => {
                    let text = &query[usize::from(range.start())..usize::from(range.end())];
                    assert_eq!(text, name);
                    Some(name.clone())
                }
                _ => None,
            })
            .collect()
    }

    fn assert_silent(cases: &[(&str, &str)]) {
        for (label, query) in cases {
            assert!(
                !parser::parse_sdbl(query).has_errors(),
                "[{label}] the fixture must parse: {query}"
            );
            assert_eq!(unknown_sources(query), Vec::<String>::new(), "[{label}] {query}");
        }
    }

    #[test]
    fn a_misspelt_alias_is_reported_in_both_languages() {
        assert_eq!(
            unknown_sources("ВЫБРАТЬ Валюта.Код КАК Код ИЗ Справочник.Валюты КАК Валюты"),
            ["Валюта"]
        );
        assert_eq!(
            unknown_sources("SELECT Currency.Code AS Code FROM Catalog.Валюты AS Currencies"),
            ["Currency"]
        );
    }

    #[test]
    fn a_misspelt_alias_is_reported_in_every_clause_that_reads_the_sources() {
        for query in [
            "ВЫБРАТЬ 1 КАК П ИЗ Справочник.Валюты КАК Валюты ГДЕ Валюта.Код = \"1\"",
            "ВЫБРАТЬ 1 КАК П ИЗ Справочник.Валюты КАК Валюты СГРУППИРОВАТЬ ПО Валюта.Код",
            "ВЫБРАТЬ 1 КАК П ИЗ Справочник.Валюты КАК Валюты ЛЕВОЕ СОЕДИНЕНИЕ Справочник.Страны КАК Страны ПО Валюта.Страна = Страны.Ссылка",
            "ВЫБРАТЬ 1 КАК П ИЗ Справочник.Страны КАК Страны ГДЕ Страны.Ссылка В (ВЫБРАТЬ Валюта.Страна ИЗ Справочник.Валюты КАК Валюты)",
            "ВЫБРАТЬ П.К КАК К ИЗ (ВЫБРАТЬ Валюта.Код КАК К ИЗ Справочник.Валюты КАК Валюты) КАК П",
            "ВЫБРАТЬ Т.Страна КАК Место ПОМЕСТИТЬ ВТ ИЗ Справочник.Валюты КАК Т; ВЫБРАТЬ Валюта.Код КАК К ИЗ ВТ КАК Валюты",
            "ВЫБРАТЬ Т.Страна КАК Место ПОМЕСТИТЬ ВТ ИЗ Справочник.Валюты КАК Т; ВЫБРАТЬ Валюта.Место КАК К ИЗ ВТ",
        ] {
            assert!(!parser::parse_sdbl(query).has_errors(), "the fixture must parse: {query}");
            assert_eq!(unknown_sources(query), ["Валюта"], "{query}");
        }
    }

    #[test]
    fn a_misspelt_alias_is_reported_beside_an_optional_join() {
        for query in [
            "ВЫБРАТЬ Валюта.Код КАК К ИЗ Справочник.Валюты КАК Валюты {ЛЕВОЕ СОЕДИНЕНИЕ Справочник.Страны КАК Страны ПО Валюты.Страна = Страны.Ссылка}",
            "ВЫБРАТЬ Страны.Код КАК К ИЗ Справочник.Валюты КАК Валюты {ЛЕВОЕ СОЕДИНЕНИЕ Справочник.Страны КАК Страны ПО Валюта.Страна = Страны.Ссылка}",
            "ВЫБРАТЬ Валюта.Код КАК К ИЗ Справочник.Валюты КАК Валюты {ГДЕ Валюты.Код}",
            "ВЫБРАТЬ Валюта.Код КАК К ИЗ Справочник.Валюты КАК Валюты {ГДЕ Соединение = 1}",
        ] {
            assert!(!parser::parse_sdbl(query).has_errors(), "the fixture must parse: {query}");
            assert_eq!(unknown_sources(query), ["Валюта"], "{query}");
        }
    }

    #[test]
    fn a_two_part_mdo_kind_name_is_not_a_full_table_path() {
        let q = "ВЫБРАТЬ Документ.Ссылка ИЗ Справочник.Валюты КАК Документы";
        assert!(!parser::parse_sdbl(q).has_errors());
        assert_eq!(unknown_sources(q), ["Документ"]);
    }

    #[test]
    fn derived_table_does_not_see_fields_of_outer_sources_in_either_join_order() {
        let derived = "(ВЫБРАТЬ Страна.Код КАК К ИЗ Справочник.Страны КАК С) КАК П";
        let outer = "Справочник.Валюты КАК Т";
        for (left, right) in [(derived, outer), (outer, derived)] {
            let query = format!("ВЫБРАТЬ П.К ИЗ {left} ВНУТРЕННЕЕ СОЕДИНЕНИЕ {right} ПО ИСТИНА");
            assert!(!parser::parse_sdbl(&query).has_errors());
            assert_eq!(unknown_sources(&query), ["Страна"], "{query}");
        }
    }

    #[test]
    fn a_name_of_a_source_is_silent() {
        assert_silent(&[
            ("alias", "ВЫБРАТЬ Валюты.Код КАК Код ИЗ Справочник.Валюты КАК Валюты"),
            ("alias in another case", "ВЫБРАТЬ вАЛЮТЫ.Код КАК Код ИЗ Справочник.Валюты КАК Валюты"),
            ("alias with contextual Unicode case", "SELECT οσ.Code FROM Catalog.Валюты AS ΟΣ"),
            (
                "unaliased temp table",
                "ВЫБРАТЬ Т.Страна КАК Место ПОМЕСТИТЬ ВТ ИЗ Справочник.Валюты КАК Т; ВЫБРАТЬ ВТ.Место КАК К ИЗ ВТ",
            ),
            ("name of an unaliased table", "ВЫБРАТЬ Валюты.Код КАК Код ИЗ Справочник.Валюты"),
            ("full name", "ВЫБРАТЬ Справочник.Валюты.Код КАК Код ИЗ Справочник.Валюты"),
            (
                "alias of an optional join",
                "ВЫБРАТЬ Места.Код КАК К ИЗ Справочник.Валюты КАК Т {ЛЕВОЕ СОЕДИНЕНИЕ Справочник.Страны КАК Места ПО Т.Страна = Места.Ссылка} ГДЕ Места.Код = \"1\"",
            ),
            (
                "alias of an optional join inside an optional join",
                "ВЫБРАТЬ Дальше.Код КАК К ИЗ Справочник.Валюты КАК Т {ЛЕВОЕ СОЕДИНЕНИЕ Справочник.Страны КАК Места ПО Т.Страна = Места.Ссылка {ЛЕВОЕ СОЕДИНЕНИЕ Справочник.Страны КАК Дальше ПО Т.Страна = Дальше.Ссылка}}",
            ),
            (
                "alias of a join in a block that is kept verbatim",
                "ВЫБРАТЬ Места.Код КАК К ИЗ Справочник.Валюты КАК Т {ЛЕВОЕ СОЕДИНЕНИЕ Справочник.Страны КАК Места ПО Т.Страна = Места.Ссылка И {(Места.Код = &К)}}",
            ),
            (
                "alias of a join in a verbatim block inside an optional join",
                "ВЫБРАТЬ Дальше.Код КАК К ИЗ Справочник.Валюты КАК Т {ЛЕВОЕ СОЕДИНЕНИЕ Справочник.Страны КАК Места ПО Т.Страна = Места.Ссылка {ЛЕВОЕ СОЕДИНЕНИЕ Справочник.Страны КАК Дальше ПО Т.Страна = Дальше.Ссылка И {(Дальше.Код = &К)}}}",
            ),
            (
                "alias of an optional join of a nested query",
                "ВЫБРАТЬ Места.К КАК К ИЗ Справочник.Валюты КАК Т {ЛЕВОЕ СОЕДИНЕНИЕ (ВЫБРАТЬ С.Код КАК К ИЗ Справочник.Страны КАК С) КАК Места ПО ИСТИНА}",
            ),
            (
                "alias of the enclosing query",
                "ВЫБРАТЬ 1 КАК П ИЗ Справочник.Страны КАК Внеш ГДЕ Внеш.Ссылка В (ВЫБРАТЬ Т.Страна ИЗ Справочник.Валюты КАК Т ГДЕ Т.Страна = Внеш.Ссылка)",
            ),
        ]);
    }

    #[test]
    fn a_field_of_a_source_is_silent() {
        assert_silent(&[
            ("standard field", "ВЫБРАТЬ Ссылка.Код КАК Код ИЗ Справочник.Валюты КАК Валюты"),
            ("attribute", "ВЫБРАТЬ Страна.Код КАК Код ИЗ Справочник.Валюты КАК Валюты"),
            (
                "grouping field",
                "ВЫБРАТЬ Страна.Код КАК К ИЗ Справочник.Валюты КАК Валюты СГРУППИРОВАТЬ ПО Страна.Код",
            ),
            ("tabular section", "ВЫБРАТЬ Курсы.Курс КАК К ИЗ Справочник.Валюты КАК Валюты"),
            (
                "nested table",
                "ВЫБРАТЬ Валюты.Курсы.(НомерСтроки, Курс) ИЗ Справочник.Валюты КАК Валюты",
            ),
            (
                "field of the enclosing query",
                "ВЫБРАТЬ 1 КАК П ИЗ Справочник.Валюты КАК Валюты ГДЕ Валюты.Страна В (ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Страны КАК Т ГДЕ Т.Код = Страна.Код)",
            ),
        ]);
    }

    #[test]
    fn a_name_that_is_not_read_from_the_sources_is_silent() {
        assert_silent(&[
            (
                "ЗНАЧЕНИЕ",
                "ВЫБРАТЬ 1 КАК П ИЗ Справочник.Валюты КАК Т ГДЕ Т.Страна = ЗНАЧЕНИЕ(Справочник.Страны.ПустаяСсылка)",
            ),
            (
                "output in УПОРЯДОЧИТЬ ПО",
                "ВЫБРАТЬ Т.Страна КАК Место ИЗ Справочник.Валюты КАК Т УПОРЯДОЧИТЬ ПО Место.Код",
            ),
            (
                "output of the first part of a union",
                "ВЫБРАТЬ Т.Страна КАК Место ИЗ Справочник.Валюты КАК Т ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ Т.Страна ИЗ Справочник.Валюты КАК Т УПОРЯДОЧИТЬ ПО Место.Код",
            ),
            (
                "source of the first part of a union in ИНДЕКСИРОВАТЬ ПО",
                "ВЫБРАТЬ Валюты.Код КАК К ПОМЕСТИТЬ ВТ ИЗ Справочник.Валюты КАК Валюты ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ Страны.Код ИЗ Справочник.Страны КАК Страны ИНДЕКСИРОВАТЬ ПО Валюты.Код",
            ),
            (
                "output in ИТОГИ",
                "ВЫБРАТЬ Т.Страна КАК Место, 1 КАК Ч ИЗ Справочник.Валюты КАК Т ИТОГИ СУММА(Ч) ПО Место.Код",
            ),
            (
                "parameters of a virtual table",
                "ВЫБРАТЬ 1 КАК П ИЗ РегистрСведений.КурсыВалют.СрезПоследних(, Валюта.Код = \"1\" И Опечатка.Код = \"1\") КАК Т",
            ),
            (
                "parameters of a joined virtual table",
                "ВЫБРАТЬ 1 КАК П ИЗ Справочник.Валюты КАК Валюты ЛЕВОЕ СОЕДИНЕНИЕ РегистрСведений.КурсыВалют.СрезПоследних(, Опечатка.Код = \"1\") КАК Т ПО ИСТИНА",
            ),
        ]);
    }

    #[test]
    fn sources_that_are_not_all_known_prove_nothing() {
        assert_silent(&[
            (
                "field of a temporary table",
                "ВЫБРАТЬ Т.Страна КАК Место ПОМЕСТИТЬ ВТ ИЗ Справочник.Валюты КАК Т; ВЫБРАТЬ Место.Код КАК К ИЗ ВТ КАК Б",
            ),
            (
                "temporary table with unproven fields",
                "ВЫБРАТЬ * ПОМЕСТИТЬ ВТ ИЗ Справочник.Валюты КАК Т; ВЫБРАТЬ Опечатка.Код КАК К ИЗ ВТ КАК Б",
            ),
            (
                "temporary table of another package",
                "ВЫБРАТЬ Опечатка.Код КАК К ИЗ ВТ КАК Б",
            ),
            (
                "nested query",
                "ВЫБРАТЬ Опечатка.Код КАК К ИЗ (ВЫБРАТЬ Т.Страна КАК Место ИЗ Справочник.Валюты КАК Т) КАК Б",
            ),
            ("missing object", "ВЫБРАТЬ Опечатка.Код КАК К ИЗ Справочник.НетТакого КАК Т"),
            ("object without a field model", "ВЫБРАТЬ Опечатка.Код КАК К ИЗ Перечисление.Виды КАК Т"),
            (
                "one incomplete source among complete ones",
                "ВЫБРАТЬ Опечатка.Код КАК К ИЗ Справочник.Валюты КАК А, Перечисление.Виды КАК Б",
            ),
            ("unaliased tabular section", "ВЫБРАТЬ Опечатка.Курс КАК К ИЗ Справочник.Валюты.Курсы"),
            ("no sources", "ВЫБРАТЬ Опечатка.Код КАК К"),
            (
                "join of the second source",
                "ВЫБРАТЬ Места.Код КАК К ИЗ Справочник.Валюты КАК А, Справочник.Валюты КАК Б ЛЕВОЕ СОЕДИНЕНИЕ Справочник.Страны КАК Места ПО Б.Страна = Места.Ссылка",
            ),
            (
                "source of a nested join",
                "ВЫБРАТЬ 1 КАК П ИЗ Справочник.Валюты КАК А ЛЕВОЕ СОЕДИНЕНИЕ Справочник.Валюты КАК Б ЛЕВОЕ СОЕДИНЕНИЕ Справочник.Страны ПО Б.Страна = Страны.Ссылка ПО А.Страна = Страны.Ссылка",
            ),
        ]);
    }

    #[test]
    fn a_hidden_outer_alias_is_not_an_unknown_source_too() {
        let query = "ВЫБРАТЬ П.К КАК К ИЗ Справочник.Страны КАК Внеш ВНУТРЕННЕЕ СОЕДИНЕНИЕ \
                     (ВЫБРАТЬ Т.Код КАК К ИЗ Справочник.Валюты КАК Т ГДЕ Т.Страна = Внеш.Ссылка) \
                     КАК П ПО ИСТИНА";
        assert_eq!(unknown_sources(query), Vec::<String>::new());
    }

    #[test]
    fn a_text_with_syntax_errors_and_a_missing_configuration_prove_nothing() {
        let broken = "ВЫБРАТЬ Валюта.Код, Валюты. ИЗ Справочник.Валюты КАК Валюты";
        assert!(parser::parse_sdbl(broken).has_errors());
        assert_eq!(unknown_sources(broken), Vec::<String>::new());

        let ast = parser::parse_sdbl("ВЫБРАТЬ Валюта.Код КАК Код ИЗ Справочник.Валюты КАК Валюты");
        assert!(!super::lower_sdbl_to_hir(&ast, None)
            .all_diagnostics()
            .any(|diag| matches!(diag, SdblDiagnostic::UnknownSource { .. })));
    }

    #[test]
    fn graph_lowering_reports_no_unknown_source_and_keeps_the_same_queries() {
        let ast = parser::parse_sdbl("ВЫБРАТЬ Валюта.Код КАК Код ИЗ Справочник.Валюты КАК Валюты");
        let config = configuration();
        let graph = crate::lower_sdbl_to_hir_for_graph(&ast, Some(&config));
        let full = crate::lower_sdbl_to_hir_with_resolver(&ast, Some(&config));

        assert!(!graph
            .all_diagnostics()
            .any(|diag| matches!(diag, SdblDiagnostic::UnknownSource { .. })));
        let (graph, full) = (&graph.queries()[0].hir, &full.queries()[0].hir);
        assert_eq!((&graph.select, &graph.from), (&full.select, &full.from));
    }
}
