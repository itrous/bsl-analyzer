//! Predicate tails chain and group to the left: the platform reads `А = Б В (...)` as
//! `(А = Б) В (...)`, so a tail takes the predicate completed before it as its operand.

use parser::parse_sdbl;
use syntax::{SyntaxKind, SyntaxNode};

fn predicate_label(kind: SyntaxKind) -> Option<&'static str> {
    match kind {
        SyntaxKind::SDBL_COMPARISON_EXPR => Some("Cmp"),
        SyntaxKind::SDBL_IN_EXPR => Some("In"),
        SyntaxKind::SDBL_IN_HIERARCHY_EXPR => Some("InHier"),
        SyntaxKind::SDBL_IS_NULL_EXPR => Some("IsNull"),
        SyntaxKind::SDBL_BETWEEN_EXPR => Some("Between"),
        SyntaxKind::SDBL_LIKE_EXPR => Some("Like"),
        SyntaxKind::SDBL_REFS_EXPR => Some("Refs"),
        _ => None,
    }
}

fn has_predicate(node: &SyntaxNode) -> bool {
    node.descendants().any(|n| predicate_label(n.kind()).is_some())
}

/// Predicates as nested `Name(operands)`; a node that holds no predicate is its text, and a
/// wrapper around exactly one operand is looked through.
fn shape(node: &SyntaxNode) -> String {
    if let Some(label) = predicate_label(node.kind()) {
        let operands: Vec<String> = node.children().map(|child| shape(&child)).collect();
        return format!("{label}({})", operands.join(" "));
    }
    if !has_predicate(node) {
        return node.text().to_string().split_whitespace().collect::<Vec<_>>().join(" ");
    }
    let children: Vec<SyntaxNode> = node.children().collect();
    if children.len() == 1 {
        return shape(&children[0]);
    }
    let parts: Vec<String> = children.iter().map(shape).collect();
    format!("[{}]", parts.join(" "))
}

fn where_shape(condition: &str) -> String {
    let input = format!("ВЫБРАТЬ 1 ИЗ Т КАК Т ГДЕ {condition}");
    let parse = parse_sdbl(&input);
    assert!(!parse.has_errors(), "{input:?} must parse cleanly, got {:?}", parse.errors());
    let root = parse.syntax_node();
    assert_eq!(root.text().to_string(), input);
    let clause = root
        .descendants()
        .find(|n| n.kind() == SyntaxKind::SDBL_WHERE_CLAUSE)
        .expect("a WHERE clause");
    let operands: Vec<String> = clause.children().map(|child| shape(&child)).collect();
    operands.join(" ")
}

#[test]
fn comparison_then_in_subquery_groups_left() {
    assert_eq!(
        where_shape("Т.ПометкаУдаления = ИСТИНА В (ВЫБРАТЬ ПЕРВЫЕ 1 ИСТИНА КАК П ИЗ Справочник.Валюты КАК В1)"),
        "In(Cmp(Т.ПометкаУдаления ИСТИНА) ВЫБРАТЬ ПЕРВЫЕ 1 ИСТИНА КАК П ИЗ Справочник.Валюты КАК В1)"
    );
}

#[test]
fn comparison_then_in_list_groups_left() {
    assert_eq!(where_shape("А <> Б В (1, 2)"), "In(Cmp(А Б) 1 2)");
}

#[test]
fn comparison_then_not_in_groups_left() {
    assert_eq!(where_shape("А = Б НЕ В (1, 2)"), "In(Cmp(А Б) 1 2)");
    let input = "ВЫБРАТЬ 1 ГДЕ А = Б НЕ В (1)";
    let root = parse_sdbl(input).syntax_node();
    let in_expr = root.descendants().find(|n| n.kind() == SyntaxKind::SDBL_IN_EXPR).unwrap();
    assert!(
        in_expr
            .children_with_tokens()
            .filter_map(|element| element.into_token())
            .any(|token| token.kind() == SyntaxKind::KW_NOT),
        "the negation belongs to the `В` node, not to the comparison inside it"
    );
}

#[test]
fn comparison_then_is_null_groups_left() {
    assert_eq!(where_shape("А = Н ЕСТЬ NULL"), "IsNull(Cmp(А Н))");
    assert_eq!(where_shape("А = Н ЕСТЬ НЕ NULL"), "IsNull(Cmp(А Н))");
}

#[test]
fn between_does_not_take_the_following_logical_and() {
    assert_eq!(where_shape("А = Б МЕЖДУ 1 И 2 И Г = 3"), "[Between(Cmp(А Б) 1 2) Cmp(Г 3)]");
}

#[test]
fn a_tail_after_an_in_list_takes_it_as_the_left_operand() {
    assert_eq!(where_shape("Ч В (1, 2) = А"), "Cmp(In(Ч 1 2) А)");
}

#[test]
fn comparison_chain_groups_left() {
    assert_eq!(where_shape("А = Б = ИСТИНА"), "Cmp(Cmp(А Б) ИСТИНА)");
    assert_eq!(where_shape("А = Ч МЕЖДУ 0 И 2"), "Between(Cmp(А Ч) 0 2)");
}

#[test]
fn comparisons_and_in_chain_after_like_and_each_other() {
    assert_eq!(where_shape("С ПОДОБНО \"а%\" = А"), "Cmp(Like(С \"а%\") А)");
    assert_eq!(where_shape("С ПОДОБНО \"а%\" В (ИСТИНА)"), "In(Like(С \"а%\") ИСТИНА)");
    assert_eq!(where_shape("А = Б В (ИСТИНА) = А"), "Cmp(In(Cmp(А Б) ИСТИНА) А)");
}

#[test]
fn one_is_null_may_follow_a_chain() {
    assert_eq!(where_shape("А = Б В (1) ЕСТЬ NULL"), "IsNull(In(Cmp(А Б) 1))");
    assert_eq!(where_shape("Ч В (1, 2) ЕСТЬ NULL"), "IsNull(In(Ч 1 2))");
    assert_eq!(where_shape("С ПОДОБНО \"а%\" ЕСТЬ NULL"), "IsNull(Like(С \"а%\"))");
}

#[test]
fn between_follows_any_predicate_but_a_between() {
    assert_eq!(where_shape("Н ЕСТЬ NULL МЕЖДУ ЛОЖЬ И ИСТИНА"), "Between(IsNull(Н) ЛОЖЬ ИСТИНА)");
    assert_eq!(where_shape("А = Б НЕ МЕЖДУ ЛОЖЬ И ИСТИНА"), "Between(Cmp(А Б) ЛОЖЬ ИСТИНА)");
    assert_eq!(
        where_shape("Р ССЫЛКА Справочник.Валюты МЕЖДУ ЛОЖЬ И ИСТИНА"),
        "Between(Refs(Р) ЛОЖЬ ИСТИНА)"
    );
}

#[test]
fn tails_the_platform_refuses_stay_reported() {
    // Measured on 8.3.27: each of these is a syntax error there too, and the remainder
    // after the first predicate must stay unparsed so `QueryParseError` still says so.
    for condition in [
        "Н ЕСТЬ NULL = А",
        "Н ЕСТЬ NULL В (1)",
        "Ч МЕЖДУ 0 И 2 = А",
        "Ч МЕЖДУ 0 И 2 МЕЖДУ 0 И 1",
        "Р ССЫЛКА Справочник.Валюты = А",
        "А = Б ЕСТЬ NULL = А",
        "А = Б ПОДОБНО \"а%\"",
        "А = Б ССЫЛКА Справочник.Валюты",
    ] {
        let input = format!("ВЫБРАТЬ 1 ИЗ Т КАК Т ГДЕ {condition}");
        let parse = parse_sdbl(&input);
        assert!(parse.has_errors(), "{input:?} must be reported");
        assert_eq!(parse.syntax_node().text().to_string(), input);
    }
}

#[test]
fn a_parenthesised_right_hand_side_keeps_its_own_grouping() {
    assert_eq!(where_shape("А = (Б В (1, 2))"), "Cmp(А In(Б 1 2))");
}

#[test]
fn the_chain_works_inside_a_case_condition() {
    let input = "ВЫБРАТЬ ВЫБОР КОГДА Х.Значение <> ИСТИНА В (ВЫБРАТЬ ИСТИНА ИЗ Справочник.Валюты КАК В1) ТОГДА ИСТИНА КОНЕЦ ИЗ Т КАК Х";
    let parse = parse_sdbl(input);
    assert!(!parse.has_errors(), "got {:?}", parse.errors());
    let root = parse.syntax_node();
    let in_expr = root.descendants().find(|n| n.kind() == SyntaxKind::SDBL_IN_EXPR).unwrap();
    assert_eq!(in_expr.children().next().map(|n| n.kind()), Some(SyntaxKind::SDBL_COMPARISON_EXPR));
}

#[test]
fn a_leading_not_before_a_comparison_keeps_the_old_reading() {
    // `НЕ` is taken ahead of the tail it belongs to; with a comparison behind it the
    // comparison node carries it, as it did before tails chained.
    let input = "ВЫБРАТЬ 1 ГДЕ А НЕ = 1";
    let root = parse_sdbl(input).syntax_node();
    let cmp = root.descendants().find(|n| n.kind() == SyntaxKind::SDBL_COMPARISON_EXPR).unwrap();
    assert!(cmp
        .children_with_tokens()
        .filter_map(|element| element.into_token())
        .any(|token| token.kind() == SyntaxKind::KW_NOT));
}

#[test]
fn an_unfinished_tail_after_a_comparison_is_still_reported() {
    for input in [
        "ВЫБРАТЬ 1 ГДЕ Т.Код = 1 2",
        "ВЫБРАТЬ 1 ГДЕ А = 1 ЕСТЬ",
        "ВЫБРАТЬ 1 ГДЕ А = 1 НЕ",
        "ВЫБРАТЬ 1 ГДЕ А = 1 МЕЖДУ 0",
        "ВЫБРАТЬ Т.Код ИЗ Справочник.Валюты КАК Т ГДЕ Т.ПометкаУдаления = ИСТИНА МЕЖДУ ЛОЖЬ УПОРЯДОЧИТЬ ПО Т.Код",
        "ВЫБРАТЬ 1 ГДЕ А ЕСТЬ NULL МЕЖДУ ЛОЖЬ",
        "ВЫБРАТЬ 1 ГДЕ Р ССЫЛКА Справочник.Валюты МЕЖДУ ЛОЖЬ",
    ] {
        let parse = parse_sdbl(input);
        assert!(parse.has_errors(), "{input:?} must still be reported");
        assert_eq!(parse.syntax_node().text().to_string(), input);
    }
}
