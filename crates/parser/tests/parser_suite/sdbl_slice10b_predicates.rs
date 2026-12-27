use parser::parse_sdbl;
use syntax::SyntaxKind;

fn parse_no_errors(input: &str) -> syntax::SyntaxNode {
    let parse = parse_sdbl(input);
    assert!(
        !parse.has_errors(),
        "Expected clean parse for {input:?}, got errors: {:?}",
        parse.errors()
    );
    let root = parse.syntax_node();
    assert_eq!(root.text().to_string(), input, "Root must cover full input");
    root
}

fn count_kind(root: &syntax::SyntaxNode, kind: SyntaxKind) -> usize {
    root.descendants().filter(|n| n.kind() == kind).count()
}

fn first_of_kind(root: &syntax::SyntaxNode, kind: SyntaxKind) -> syntax::SyntaxNode {
    root.descendants()
        .find(|n| n.kind() == kind)
        .unwrap_or_else(|| panic!("Expected at least one {kind:?} in tree:\n{root:#?}"))
}

fn first_selected_field_direct_child_kinds(input: &str) -> Vec<SyntaxKind> {
    let parse = parse_sdbl(input);
    let root = parse.syntax_node();
    let field = first_of_kind(&root, SyntaxKind::SDBL_SELECTED_FIELD);
    field.children().map(|n| n.kind()).collect()
}

#[test]
fn test_slice10b_comparison_eq() {
    let root = parse_no_errors("ВЫБРАТЬ * ИЗ Т ГДЕ А = 1");
    assert!(
        count_kind(&root, SyntaxKind::SDBL_COMPARISON_EXPR) >= 1,
        "= must emit SdblComparisonExpr"
    );
}

#[test]
fn test_slice10b_comparison_neq() {
    let root = parse_no_errors("ВЫБРАТЬ * ИЗ Т ГДЕ А <> 1");
    assert!(count_kind(&root, SyntaxKind::SDBL_COMPARISON_EXPR) >= 1);
}

#[test]
fn test_slice10b_comparison_lt() {
    let root = parse_no_errors("ВЫБРАТЬ * ИЗ Т ГДЕ А < 1");
    assert!(count_kind(&root, SyntaxKind::SDBL_COMPARISON_EXPR) >= 1);
}

#[test]
fn test_slice10b_comparison_le() {
    let root = parse_no_errors("ВЫБРАТЬ * ИЗ Т ГДЕ А <= 1");
    assert!(count_kind(&root, SyntaxKind::SDBL_COMPARISON_EXPR) >= 1);
}

#[test]
fn test_slice10b_comparison_gt() {
    let root = parse_no_errors("ВЫБРАТЬ * ИЗ Т ГДЕ А > 1");
    assert!(count_kind(&root, SyntaxKind::SDBL_COMPARISON_EXPR) >= 1);
}

#[test]
fn test_slice10b_comparison_ge() {
    let root = parse_no_errors("ВЫБРАТЬ * ИЗ Т ГДЕ А >= 1");
    assert!(count_kind(&root, SyntaxKind::SDBL_COMPARISON_EXPR) >= 1);
}

#[test]
fn test_slice10b_in_value_list_two_elements() {
    let root = parse_no_errors("ВЫБРАТЬ * ИЗ Т ГДЕ Поле В (1, 2)");
    assert!(count_kind(&root, SyntaxKind::SDBL_IN_EXPR) >= 1);
}

#[test]
fn test_slice10b_in_empty_list_recoverable() {
    let parse = parse_sdbl("ВЫБРАТЬ * ИЗ Т ГДЕ Поле В ()");
    let tree = format!("{:#?}", parse.syntax_node());
    assert!(
        tree.contains("SDBL_IN_EXPR"),
        "Empty IN () must still emit SdblInExpr (recoverable). Tree: {}",
        tree
    );
}

#[test]
fn test_slice10b_not_in_with_subquery() {
    let root = parse_no_errors("ВЫБРАТЬ * ИЗ Т ГДЕ Поле НЕ В (ВЫБРАТЬ Х ИЗ С)");
    let in_expr = first_of_kind(&root, SyntaxKind::SDBL_IN_EXPR);
    let in_text = in_expr.text().to_string().to_uppercase();
    assert!(in_text.contains("НЕ"));
    assert!(in_text.contains("ВЫБРАТЬ"));
    assert!(
        count_kind(&root, SyntaxKind::SDBL_SUBQUERY) >= 1,
        "IN with subquery must produce SdblSubquery"
    );
}

#[test]
fn test_slice10b_in_hierarchy_canonical_russian() {
    let root = parse_no_errors("ВЫБРАТЬ * ИЗ Т ГДЕ Товары.Ссылка В ИЕРАРХИИ (&Корень)");
    assert!(
        count_kind(&root, SyntaxKind::SDBL_IN_HIERARCHY_EXPR) >= 1,
        "В ИЕРАРХИИ must emit SdblInHierarchyExpr"
    );
}

#[test]
fn test_slice10b_in_hierarchy_english() {
    let root = parse_no_errors("ВЫБРАТЬ * ИЗ Т ГДЕ Field IN HIERARCHY (&Root)");
    assert!(count_kind(&root, SyntaxKind::SDBL_IN_HIERARCHY_EXPR) >= 1);
}

#[test]
fn test_slice10b_in_hierarchy_with_subquery() {
    let root = parse_no_errors(
        "ВЫБРАТЬ * ИЗ Т ГДЕ Поле В ИЕРАРХИИ (ВЫБРАТЬ Ссылка ИЗ Справочник.Подразделения)",
    );
    assert!(
        count_kind(&root, SyntaxKind::SDBL_IN_HIERARCHY_EXPR) >= 1,
        "В ИЕРАРХИИ with subquery must emit SdblInHierarchyExpr"
    );
    assert!(
        count_kind(&root, SyntaxKind::SDBL_SUBQUERY) >= 1,
        "В ИЕРАРХИИ with subquery must produce SdblSubquery"
    );
}

#[test]
fn test_slice10b_is_null_russian_canonical() {
    let root = parse_no_errors("ВЫБРАТЬ * ИЗ Т ГДЕ Поле ЕСТЬ NULL");
    assert!(count_kind(&root, SyntaxKind::SDBL_IS_NULL_EXPR) >= 1);
}

#[test]
fn test_slice10b_is_null_english() {
    let root = parse_no_errors("ВЫБРАТЬ * ИЗ Т ГДЕ Поле IS NULL");
    assert!(count_kind(&root, SyntaxKind::SDBL_IS_NULL_EXPR) >= 1);
}

#[test]
fn test_slice10b_is_not_null_english() {
    let root = parse_no_errors("ВЫБРАТЬ * ИЗ Т ГДЕ Поле IS NOT NULL");
    let is_null = first_of_kind(&root, SyntaxKind::SDBL_IS_NULL_EXPR);
    assert!(
        is_null.text().to_string().to_uppercase().contains("NOT"),
        "IS NOT NULL must carry NOT inside the SdblIsNullExpr text"
    );
}

#[test]
fn test_slice10b_between_canonical_russian_dates() {
    let root = parse_no_errors(
        "ВЫБРАТЬ * ИЗ Т ГДЕ Дата МЕЖДУ ДАТАВРЕМЯ(2012, 10, 01) И ДАТАВРЕМЯ(2012, 10, 31)",
    );
    assert!(count_kind(&root, SyntaxKind::SDBL_BETWEEN_EXPR) >= 1);
}

#[test]
fn test_slice10b_between_integer_bounds() {
    let root = parse_no_errors("ВЫБРАТЬ * ИЗ Т ГДЕ Поле МЕЖДУ 1 И 5");
    assert!(count_kind(&root, SyntaxKind::SDBL_BETWEEN_EXPR) >= 1);
}

#[test]
fn test_slice10b_between_missing_and_recovery() {
    let parse = parse_sdbl("ВЫБРАТЬ * ИЗ Т ГДЕ Поле МЕЖДУ 1");
    let tree = format!("{:#?}", parse.syntax_node());
    assert!(
        tree.contains("SDBL_BETWEEN_EXPR"),
        "BETWEEN without AND must still emit SdblBetweenExpr (recovery). Tree: {}",
        tree
    );
}

#[test]
fn test_slice10b_like_canonical_russian() {
    let root = parse_no_errors("ВЫБРАТЬ * ИЗ Т ГДЕ Наименование ПОДОБНО \"%Иван%\"");
    assert!(count_kind(&root, SyntaxKind::SDBL_LIKE_EXPR) >= 1);
}

#[test]
fn test_slice10b_like_with_escape_local_allowance() {
    let parse = parse_sdbl("ВЫБРАТЬ * ИЗ Т ГДЕ Поле ПОДОБНО \"abc%\" СПЕЦСИМВОЛ \"!\"");
    let tree = format!("{:#?}", parse.syntax_node());
    assert!(
        tree.contains("SDBL_LIKE_EXPR"),
        "ПОДОБНО ... СПЕЦСИМВОЛ must emit SdblLikeExpr.\nTree: {}",
        tree
    );
}

#[test]
fn test_slice10b_refs_canonical_russian() {
    let root = parse_no_errors("ВЫБРАТЬ * ИЗ Т ГДЕ Регистратор ССЫЛКА Документ.ПриходнаяНакладная");
    assert!(count_kind(&root, SyntaxKind::SDBL_REFS_EXPR) >= 1);
}

#[test]
fn test_slice10b_refs_deep_mdo_chain() {
    let root = parse_no_errors("SELECT * FROM T WHERE Field REFS Catalog.Products.Item");
    let refs = first_of_kind(&root, SyntaxKind::SDBL_REFS_EXPR);
    let text = refs.text().to_string();
    assert!(text.contains("Catalog"));
    assert!(text.contains("Products"));
    assert!(text.contains("Item"));
}

#[test]
fn test_slice10b_cast_number_two_args() {
    let root = parse_no_errors("ВЫБРАТЬ ВЫРАЗИТЬ(Поле КАК ЧИСЛО(8, 2)) ИЗ Т");
    assert!(count_kind(&root, SyntaxKind::SDBL_TYPE) >= 1);
    assert!(count_kind(&root, SyntaxKind::SDBL_FUNCTION_CALL) >= 1);
}

#[test]
fn test_slice10b_cast_string_with_length() {
    let root = parse_no_errors("ВЫБРАТЬ ВЫРАЗИТЬ(Поле КАК СТРОКА(200)) ИЗ Т");
    assert!(count_kind(&root, SyntaxKind::SDBL_TYPE) >= 1);
}

#[test]
fn test_slice10b_cast_date_no_params() {
    let root = parse_no_errors("ВЫБРАТЬ ВЫРАЗИТЬ(Поле КАК ДАТА) ИЗ Т");
    assert!(count_kind(&root, SyntaxKind::SDBL_TYPE) >= 1);
}

#[test]
fn test_slice10b_cast_mdo_with_member_access_canonical() {
    let root = parse_no_errors(
        "ВЫБРАТЬ ВЫРАЗИТЬ(Регистратор КАК Документ.ПриходнаяНакладная).Поставщик ИЗ Т",
    );
    let func_call = first_of_kind(&root, SyntaxKind::SDBL_FUNCTION_CALL);
    let func_text = func_call.text().to_string();
    assert!(
        func_text.contains("Поставщик"),
        "Member access on CAST result must be preserved as a child of SdblFunctionCall. Got: {}",
        func_text
    );
    assert!(count_kind(&root, SyntaxKind::SDBL_TYPE) >= 1);
}

#[test]
fn test_slice10b_cast_mdo_simple() {
    let root = parse_no_errors("ВЫБРАТЬ ВЫРАЗИТЬ(Поле КАК Справочник.Товары) ИЗ Т");
    assert!(count_kind(&root, SyntaxKind::SDBL_TYPE) >= 1);
}

#[test]
fn test_slice10b_case_searched_canonical_russian() {
    let root = parse_no_errors(
        "ВЫБРАТЬ ВЫБОР КОГДА Товары.ЭтоГруппа = ИСТИНА ТОГДА \"Это группа\" ИНАЧЕ \"Это элемент\" КОНЕЦ КАК ПризнакГруппы ИЗ Т",
    );
    let case = first_of_kind(&root, SyntaxKind::SDBL_CASE_EXPR);
    let first_child_kind = case.children().next().map(|n| n.kind());
    assert_eq!(
        first_child_kind,
        Some(SyntaxKind::SDBL_WHEN_CLAUSE),
        "Searched CASE first child node must be SdblWhenClause (no operand). Got: {:?}",
        first_child_kind
    );
}

#[test]
fn test_slice10b_case_simple_form_operand_first() {
    let root = parse_no_errors("ВЫБРАТЬ ВЫБОР Поле КОГДА 1 ТОГДА \"А\" ИНАЧЕ \"Б\" КОНЕЦ ИЗ Т");
    let case = first_of_kind(&root, SyntaxKind::SDBL_CASE_EXPR);
    let first_child_kind = case.children().next().map(|n| n.kind());
    assert_ne!(
        first_child_kind,
        Some(SyntaxKind::SDBL_WHEN_CLAUSE),
        "Simple CASE first child node must be the operand, not SdblWhenClause. Got: {:?}",
        first_child_kind
    );
}

#[test]
fn test_slice10b_case_multiple_when_clauses() {
    let root =
        parse_no_errors("ВЫБРАТЬ ВЫБОР КОГДА А = 1 ТОГДА \"X\" КОГДА А = 2 ТОГДА \"Y\" КОНЕЦ ИЗ Т");
    assert!(
        count_kind(&root, SyntaxKind::SDBL_WHEN_CLAUSE) >= 2,
        "CASE with two WHEN clauses must emit two SdblWhenClause nodes"
    );
}

#[test]
fn test_slice10b_count_asterisk() {
    let root = parse_no_errors("ВЫБРАТЬ КОЛИЧЕСТВО(*) ИЗ Т");
    assert!(count_kind(&root, SyntaxKind::SDBL_FUNCTION_CALL) >= 1);
}

#[test]
fn test_slice10b_dot_chain_column_ref() {
    let root = parse_no_errors("ВЫБРАТЬ Т.Х.Y ИЗ Т");
    let column_ref = first_of_kind(&root, SyntaxKind::SDBL_COLUMN_REF);
    let text = column_ref.text().to_string();
    assert!(text.contains("Т") && text.contains("Х") && text.contains("Y"));
}

#[test]
fn test_slice10b_inline_tabular_fields() {
    let root = parse_no_errors("ВЫБРАТЬ Т.ТабЧасть.(Поле1, Поле2) ИЗ Т");
    assert!(count_kind(&root, SyntaxKind::SDBL_INLINE_TABLE_FIELDS) >= 1);
    let inline = first_of_kind(&root, SyntaxKind::SDBL_INLINE_TABLE_FIELDS);
    let inner_field_count =
        inline.descendants().filter(|n| n.kind() == SyntaxKind::SDBL_SELECTED_FIELD).count();
    assert!(
        inner_field_count >= 2,
        "SdblInlineTableFields must contain at least two SdblSelectedField descendants (one per field)"
    );
}

#[test]
fn test_slice10b_distinct_aggregate_prefix_canonical() {
    let root = parse_no_errors("ВЫБРАТЬ КОЛИЧЕСТВО(РАЗЛИЧНЫЕ ЗаказТовара.Клиент) ИЗ Т");
    assert!(count_kind(&root, SyntaxKind::SDBL_FUNCTION_CALL) >= 1);
    let func = first_of_kind(&root, SyntaxKind::SDBL_FUNCTION_CALL);
    assert!(
        func.text().to_string().to_uppercase().contains("РАЗЛИЧНЫЕ"),
        "Aggregate function with DISTINCT prefix must keep РАЗЛИЧНЫЕ in its text"
    );
}

#[test]
fn test_slice10b_func_call_clause_keyword_recovery_en() {
    let input = "SELECT func(x, FROM T)";
    let parse = parse_sdbl(input);
    let root = parse.syntax_node();

    let from_clauses =
        root.descendants().filter(|n| n.kind() == SyntaxKind::SDBL_FROM_CLAUSE).count();
    assert!(
        from_clauses >= 1,
        "Outer SELECT must keep its FROM clause despite the unbalanced func call.\nTree: {:#?}",
        root
    );

    let func_call = first_of_kind(&root, SyntaxKind::SDBL_FUNCTION_CALL);
    let func_text = func_call.text().to_string();
    assert!(
        !func_text.to_uppercase().contains("FROM"),
        "Function call must NOT consume FROM as an argument: got `{}`",
        func_text
    );
}

#[test]
fn test_slice10b_func_call_clause_keyword_recovery_ru() {
    let input = "ВЫБРАТЬ функ(х, ИЗ Т)";
    let parse = parse_sdbl(input);
    let root = parse.syntax_node();

    let from_clauses =
        root.descendants().filter(|n| n.kind() == SyntaxKind::SDBL_FROM_CLAUSE).count();
    assert!(
        from_clauses >= 1,
        "Outer ВЫБРАТЬ must keep its ИЗ clause despite the unbalanced func call.\nTree: {:#?}",
        root
    );

    let func_call = first_of_kind(&root, SyntaxKind::SDBL_FUNCTION_CALL);
    let func_text = func_call.text().to_string();
    assert!(
        !func_text.to_uppercase().contains("ИЗ"),
        "Function call must NOT consume ИЗ as an argument: got `{}`",
        func_text
    );
}

#[test]
fn test_slice10b_select_field_comparison_descendant_guard() {
    let kinds = first_selected_field_direct_child_kinds("ВЫБРАТЬ Поле = 1 ИЗ Т");
    assert!(
        kinds.contains(&SyntaxKind::SDBL_LOGICAL_OR_EXPR),
        "SelectedField must have SdblLogicalOrExpr as direct child. Got: {:?}",
        kinds
    );
    assert!(
        !kinds.contains(&SyntaxKind::SDBL_COMPARISON_EXPR),
        "SelectedField must NOT have bare SdblComparisonExpr. Got: {:?}",
        kinds
    );
}

#[test]
fn test_slice10b_select_field_in_descendant_guard() {
    let kinds = first_selected_field_direct_child_kinds("ВЫБРАТЬ Поле В (1, 2) ИЗ Т");
    assert!(kinds.contains(&SyntaxKind::SDBL_LOGICAL_OR_EXPR));
    assert!(!kinds.contains(&SyntaxKind::SDBL_IN_EXPR));
}

#[test]
fn test_slice10b_select_field_between_descendant_guard() {
    let kinds = first_selected_field_direct_child_kinds("ВЫБРАТЬ Поле МЕЖДУ 1 И 5 ИЗ Т");
    assert!(kinds.contains(&SyntaxKind::SDBL_LOGICAL_OR_EXPR));
    assert!(!kinds.contains(&SyntaxKind::SDBL_BETWEEN_EXPR));
}

#[test]
fn test_slice10b_select_field_is_null_descendant_guard() {
    let kinds = first_selected_field_direct_child_kinds("ВЫБРАТЬ Поле ЕСТЬ NULL ИЗ Т");
    assert!(kinds.contains(&SyntaxKind::SDBL_LOGICAL_OR_EXPR));
    assert!(!kinds.contains(&SyntaxKind::SDBL_IS_NULL_EXPR));
}

#[test]
fn test_slice10b_select_field_case_descendant_guard() {
    let kinds =
        first_selected_field_direct_child_kinds("ВЫБРАТЬ ВЫБОР КОГДА 1 = 1 ТОГДА \"А\" КОНЕЦ ИЗ Т");
    assert!(kinds.contains(&SyntaxKind::SDBL_LOGICAL_OR_EXPR));
    assert!(!kinds.contains(&SyntaxKind::SDBL_CASE_EXPR));
}

#[test]
fn test_slice10b_not_between_captures_kwnot() {
    let root = parse_no_errors("ВЫБРАТЬ * ИЗ Т ГДЕ Поле НЕ МЕЖДУ 1 И 5");
    let between = first_of_kind(&root, SyntaxKind::SDBL_BETWEEN_EXPR);
    let between_text = between.text().to_string().to_uppercase();
    assert!(
        between_text.contains("НЕ"),
        "NOT BETWEEN must keep НЕ inside SdblBetweenExpr; got `{}`",
        between_text
    );
    assert!(between_text.contains("МЕЖДУ"));
}

#[test]
fn test_slice10b_not_like_captures_kwnot() {
    let root = parse_no_errors("ВЫБРАТЬ * ИЗ Т ГДЕ Поле НЕ ПОДОБНО \"X%\"");
    let like = first_of_kind(&root, SyntaxKind::SDBL_LIKE_EXPR);
    let like_text = like.text().to_string().to_uppercase();
    assert!(
        like_text.contains("НЕ"),
        "NOT LIKE must keep НЕ inside SdblLikeExpr; got `{}`",
        like_text
    );
    assert!(like_text.contains("ПОДОБНО"));
}

#[test]
fn test_slice10b_orphan_not_no_predicate_wrapper() {
    let parse = parse_sdbl("ВЫБРАТЬ * ИЗ Т ГДЕ 1 НЕ 2");
    let root = parse.syntax_node();
    let predicate_wrapper_count = root
        .descendants()
        .filter(|n| {
            matches!(
                n.kind(),
                SyntaxKind::SDBL_IN_EXPR
                    | SyntaxKind::SDBL_IN_HIERARCHY_EXPR
                    | SyntaxKind::SDBL_IS_NULL_EXPR
                    | SyntaxKind::SDBL_BETWEEN_EXPR
                    | SyntaxKind::SDBL_LIKE_EXPR
                    | SyntaxKind::SDBL_REFS_EXPR
                    | SyntaxKind::SDBL_COMPARISON_EXPR
            )
        })
        .count();
    assert_eq!(
        predicate_wrapper_count, 0,
        "Orphan-NOT input `1 НЕ 2` must NOT emit any predicate/comparison wrapper (mini-spec §IDE-recovery allowances #14). Tree:\n{:#?}",
        root
    );

    let has_ne_token = root
        .descendants_with_tokens()
        .filter_map(|c| c.into_token())
        .any(|t| t.text().eq_ignore_ascii_case("НЕ"));
    assert!(
        has_ne_token,
        "Orphan НЕ must remain as a stray token in the syntax tree.\nTree:\n{:#?}",
        root
    );
}

/// Conditions broken off before a mandatory word: what the message names and the node that
/// has to survive.
const UNFINISHED: &[(&str, &str, SyntaxKind)] = &[
    ("Т.Код ЕСТЬ", "'NULL' после 'ЕСТЬ'", SyntaxKind::SDBL_IS_NULL_EXPR),
    ("Т.Код ЕСТЬ НЕ", "'NULL' после 'ЕСТЬ'", SyntaxKind::SDBL_IS_NULL_EXPR),
    ("T.Code IS NOT", "'NULL' после 'ЕСТЬ'", SyntaxKind::SDBL_IS_NULL_EXPR),
    ("Т.Код МЕЖДУ 1", "'И' / 'AND'", SyntaxKind::SDBL_BETWEEN_EXPR),
    ("T.Code BETWEEN 1", "'И' / 'AND'", SyntaxKind::SDBL_BETWEEN_EXPR),
    ("ВЫБОР КОГДА Т.Код = 1 КОНЕЦ", "'ТОГДА' / 'THEN'", SyntaxKind::SDBL_WHEN_CLAUSE),
    ("CASE WHEN T.Code = 1 ELSE 2 END", "'ТОГДА' / 'THEN'", SyntaxKind::SDBL_WHEN_CLAUSE),
    // The missing `КОНЕЦ` stands at the same place and adds no error of its own.
    ("ВЫБОР КОГДА Т.Код = 1", "'ТОГДА' / 'THEN'", SyntaxKind::SDBL_WHEN_CLAUSE),
    ("ВЫБОР КОГДА Т.Код ЕСТЬ", "'NULL' после 'ЕСТЬ'", SyntaxKind::SDBL_WHEN_CLAUSE),
    ("ВЫБОР КОГДА Т.Код = 1 ТОГДА 2", "'КОНЕЦ' / 'END'", SyntaxKind::SDBL_WHEN_CLAUSE),
    ("ВЫРАЗИТЬ(Т.Код)", "'КАК' / 'AS' и тип", SyntaxKind::SDBL_FUNCTION_CALL),
    ("ВЫРАЗИТЬ(Т.Код НЕ)", "после 'НЕ' / 'NOT'", SyntaxKind::SDBL_FUNCTION_CALL),
    ("ВЫРАЗИТЬ()", "'КАК' / 'AS' и тип", SyntaxKind::SDBL_FUNCTION_CALL),
    ("CAST(T.Code NUMBER(10))", "'КАК' / 'AS' и тип", SyntaxKind::SDBL_FUNCTION_CALL),
    ("Т.Код НЕ = 1", "после 'НЕ' / 'NOT'", SyntaxKind::SDBL_COMPARISON_EXPR),
    ("T.Code NOT", "после 'НЕ' / 'NOT'", SyntaxKind::SDBL_COLUMN_REF),
];

#[test]
fn an_unfinished_condition_names_the_missing_word_once_and_keeps_the_tail() {
    for (condition, expected, kind) in UNFINISHED {
        for tail in ["", " УПОРЯДОЧИТЬ ПО А"] {
            let input = format!(
                "ВЫБРАТЬ Т.Код КАК А ИЗ Справочник.Валюты КАК Т ГДЕ 1 = 1 И {condition}{tail}"
            );
            let parse = parse_sdbl(&input);
            let messages: Vec<_> = parse.errors().iter().map(|e| e.message().to_string()).collect();
            assert_eq!(messages.len(), 1, "{input}: {messages:?}");
            assert!(messages[0].contains(expected), "{input}: {messages:?}");

            let root = parse.syntax_node();
            assert_eq!(root.text().to_string(), input);
            let filter = first_of_kind(&root, SyntaxKind::SDBL_WHERE_CLAUSE);
            assert!(count_kind(&filter, *kind) >= 1, "{input}: {root:#?}");
            let orders = count_kind(&root, SyntaxKind::SDBL_ORDER_CLAUSE);
            assert_eq!(orders, usize::from(!tail.is_empty()), "{input}");
        }
    }
}

#[test]
fn a_value_after_a_missing_then_is_the_result_of_the_branch() {
    for value in [
        "Т.Сумма",
        "5",
        "&Сумма",
        "-5",
        "(Т.Сумма + 1)",
        "ЕСТЬNULL(Т.Сумма, 0)",
        "ВЫБОР КОГДА Т.В = 1 ТОГДА 2 КОНЕЦ",
        "",
    ] {
        for rest in ["ИНАЧЕ 0 КОНЕЦ", "КОНЕЦ", "КОГДА Т.Код = 2 ТОГДА 3 КОНЕЦ"]
        {
            let case = format!("ВЫБОР КОГДА Т.Код = 1 {value} {rest}");
            let input = format!("ВЫБРАТЬ {case} КАК П ИЗ Справочник.Валюты КАК Т ГДЕ Т.Б = 1");
            let parse = parse_sdbl(&input);
            let messages: Vec<_> = parse.errors().iter().map(|e| e.message().to_string()).collect();
            assert_eq!(messages.len(), 1, "{input}: {messages:?}");
            assert!(messages[0].contains("'ТОГДА' / 'THEN'"), "{input}: {messages:?}");

            let root = parse.syntax_node();
            assert_eq!(root.text().to_string(), input);
            let text_of = |kind| first_of_kind(&root, kind).text().to_string();
            assert_eq!(text_of(SyntaxKind::SDBL_CASE_EXPR).trim_end(), case);
            assert_eq!(text_of(SyntaxKind::SDBL_ALIAS).trim_end(), "КАК П", "{input}");
            assert_eq!(text_of(SyntaxKind::SDBL_TABLE_REF).trim_end(), "Справочник.Валюты");
            assert_eq!(text_of(SyntaxKind::SDBL_WHERE_CLAUSE), "ГДЕ Т.Б = 1", "{input}");
        }
    }
}

#[test]
fn a_branch_broken_off_after_its_condition_takes_nothing_from_the_field() {
    for case in ["ВЫБОР КОГДА Т.Код = 1", "(ВЫБОР КОГДА Т.Код = 1)", "CASE WHEN T.Code = 1"]
    {
        let input = format!("ВЫБРАТЬ {case} КАК П ИЗ Справочник.Валюты КАК Т");
        let parse = parse_sdbl(&input);
        assert_eq!(parse.errors().len(), 1, "{input}: {:?}", parse.errors());
        let alias = first_of_kind(&parse.syntax_node(), SyntaxKind::SDBL_ALIAS);
        assert_eq!(alias.text().to_string().trim_end(), "КАК П", "{input}");
    }
}

/// Text that fits nowhere is skipped up to the next word of the `ВЫБОР`: read as an alias, that
/// word would take the rest of the query out of the tree.
#[test]
fn a_leftover_inside_a_case_keeps_the_rest_of_the_query() {
    let subquery = "ИЕРАРХИИ (ВЫБРАТЬ С.Ссылка ИЗ Справочник.Г КАК С)";
    for (case, expected) in [
        ("КОГДА Т.Код = 1 ТОГДА Т.Сумма 5 ИНАЧЕ 0 КОНЕЦ", "Пропуск"),
        ("КОГДА Т.Код = 1 ТОГДА Т.Сумма Т.В ИНАЧЕ 0 КОНЕЦ", "Пропуск"),
        ("КОГДА Т.Код = 1 ТОГДА 1 ИНАЧЕ Т.Сумма 5 КОНЕЦ", "Пропуск"),
        ("WHEN T.Code = 1 THEN T.Sum 5 ELSE 0 END", "Пропуск"),
        ("КОГДА Т.Код = 1 ТОГДА 2 КАК 0 КОНЕЦ", "Пропуск"),
        ("КОГДА Т.Код = 1 ТОГДА 2 { 0 КОНЕЦ", "Пропуск"),
        ("КОГДА Т.Код = 1 ТОГДА 2 ТОГДА 3 КОНЕЦ", "'КОНЕЦ' / 'END'"),
        ("КОГДА Т.А ТОГДА Т.В ТОГДА 1 ИНАЧЕ 2 КОНЕЦ ИНАЧЕ 0 КОНЕЦ", "'КОНЕЦ' / 'END'"),
        ("КОГДА Т.Код = 1 ТОГДА 2", "'КОНЕЦ' / 'END'"),
        ("КОГДА Т.Код = 1 ТОГДА 2 5 6", "'КОНЕЦ' / 'END'"),
        ("КОГДА Т.Код = 1 Т.Сумма", "'ТОГДА' / 'THEN'"),
        ("КОГДА Т.Код = 1 Т.Сумма 5 ИНАЧЕ 0 КОНЕЦ", "'ТОГДА' / 'THEN'"),
        ("КОГДА Т.Код = 1 5 ТОГДА 2 ИНАЧЕ 0 КОНЕЦ", "'ТОГДА' / 'THEN'"),
        (&format!("КОГДА Т.Код {subquery} ТОГДА 2 КОНЕЦ"), "'ТОГДА' / 'THEN'"),
        (&format!("КОГДА Т.Код {subquery} ТОГДА 2 ИНАЧЕ 0 КОНЕЦ"), "'ТОГДА' / 'THEN'"),
        ("КОГДА Т.Код = 1 ТОГДА Т.Код ЕСТЬ 5 ИНАЧЕ 0 КОНЕЦ", "'NULL' после 'ЕСТЬ'"),
        ("КОГДА Т.Код = 1 ТОГДА Т.Код МЕЖДУ 1 5 ИНАЧЕ 0 КОНЕЦ", "'И' / 'AND'"),
        ("КОГДА Т.Код = 1 ТОГДА 1 ИНАЧЕ Т.Код НЕ 5 КОНЕЦ", "после 'НЕ' / 'NOT'"),
        ("Т.Код НЕ 1 ТОГДА 2 ИНАЧЕ 0 КОНЕЦ", "после 'НЕ' / 'NOT'"),
    ] {
        for (before, after) in [("ВЫБОР", ""), ("СУММА(ВЫБОР", ")")] {
            let input = format!(
                "ВЫБРАТЬ {before} {case}{after} КАК П, Т.Б КАК Б \
                 ИЗ Справочник.Валюты КАК Т ГДЕ Т.Б = 1"
            );
            let root = assert_one_error(&input, expected);
            assert_eq!(names(&root), ["П", "Б", "Т"], "{input}");
            assert_eq!(count_kind(&root, SyntaxKind::SDBL_SELECTED_FIELD), 2, "{input}");
        }
    }
}

/// A stray token in an unclosed `ВЫБОР` costs the query neither the alias behind it nor the
/// next field, whatever the token opens or closes.
#[test]
fn a_stray_token_in_an_unclosed_case_leaves_the_alias_and_the_next_field() {
    for stray in ["5", "(", ")", "{", "}", "ТОГДА", "КАК"] {
        for (field, name) in [("КАК П", "П"), ("Итог", "Итог")] {
            let input = format!(
                "ВЫБРАТЬ ВЫБОР КОГДА Т.А = 1 ТОГДА 1 {stray} {field}, Т.Б КАК Б \
                 ИЗ Справочник.Валюты КАК Т ГДЕ Т.Б = 1"
            );
            let root = assert_one_error(&input, "'КОНЕЦ' / 'END'");
            assert_eq!(names(&root), [name, "Б", "Т"], "{input}");
        }
    }
}

/// Parses a query over `Справочник.Валюты` with a filter, expecting one error.
fn assert_one_error(input: &str, expected: &str) -> syntax::SyntaxNode {
    let parse = parse_sdbl(input);
    let messages: Vec<_> = parse.errors().iter().map(|e| e.message().to_string()).collect();
    assert_eq!(messages.len(), 1, "{input}: {messages:?}");
    assert!(messages[0].contains(expected), "{input}: {messages:?}");

    let root = parse.syntax_node();
    assert_eq!(root.text().to_string(), input);
    let text_of =
        |kind| root.descendants().filter(|n| n.kind() == kind).last().map(|n| n.text().to_string());
    assert_eq!(
        text_of(SyntaxKind::SDBL_TABLE_REF).as_deref().map(str::trim_end),
        Some("Справочник.Валюты"),
        "{input}"
    );
    assert_eq!(text_of(SyntaxKind::SDBL_WHERE_CLAUSE).as_deref(), Some("ГДЕ Т.Б = 1"), "{input}");
    root
}

/// The aliases of the fields and the sources, without their `КАК`.
fn names(root: &syntax::SyntaxNode) -> Vec<String> {
    let aliases = root.descendants().filter(|n| n.kind() == SyntaxKind::SDBL_ALIAS);
    aliases.map(|n| n.text().to_string().trim_start_matches("КАК ").trim_end().to_owned()).collect()
}

/// An optional join block with an unfinished condition stays verbatim (zero errors) and keeps
/// the enclosing query intact, just like any other broken `{…}` extension block.
#[test]
fn a_join_in_braces_with_an_unfinished_condition_stays_verbatim() {
    for condition in
        ["Т.К НЕ = Г.К", "ВЫРАЗИТЬ(Т.К) = Г.К", "Т.К = Г.К И ВЫРАЗИТЬ() = 1", "Т.К ЕСТЬ"]
    {
        let root = parse_no_errors(&format!(
            "ВЫБРАТЬ Т.К КАК К ИЗ Справочник.Валюты КАК Т \
             {{ЛЕВОЕ СОЕДИНЕНИЕ Справочник.Г КАК Г ПО {condition}}} ГДЕ Т.К = 1"
        ));
        assert_eq!(names(&root), ["К", "Т"], "{condition}");
        assert_eq!(count_kind(&root, SyntaxKind::SDBL_QUERY_EXTENSION), 1, "{condition}");
        assert_eq!(count_kind(&root, SyntaxKind::SDBL_WHERE_CLAUSE), 1, "{condition}");
    }
}

/// A broken branch value after a missing `ТОГДА` is rejected by `attempt` and skipped rather
/// than silently accepted into the tree without reporting its inner fault.
#[test]
fn a_broken_value_after_missing_then_is_not_accepted_silently() {
    for value in ["Т.Сумма НЕ = 2", "ВЫРАЗИТЬ(Т.Сумма)"] {
        let input = format!(
            "ВЫБРАТЬ ВЫБОР КОГДА Т.Код = 1 {value} КОНЕЦ КАК П \
             ИЗ Справочник.Валюты КАК Т ГДЕ Т.Б = 1"
        );
        let root = assert_one_error(&input, "'ТОГДА' / 'THEN'");
        assert_eq!(names(&root), ["П", "Т"], "{input}");
        let when = first_of_kind(&root, SyntaxKind::SDBL_WHEN_CLAUSE);
        assert_eq!(count_kind(&when, SyntaxKind::ERROR), 2, "{input}: {when:#?}");
    }
}

/// An implicit alias right after an unclosed `ВЫБОР` survives without being consumed as a stray token,
/// including before `)` of a subquery or `{` of a query extension.
#[test]
fn an_implicit_alias_after_an_unclosed_case_survives() {
    for input in [
        "ВЫБРАТЬ ВЫБОР КОГДА Т.А = 1 ТОГДА 1 Итог, Т.Б КАК Б ИЗ Справочник.Валюты КАК Т ГДЕ Т.Б = 1",
        "ВЫБРАТЬ ВЫБОР КОГДА Т.А = 1 ТОГДА 1 Итог ИЗ Справочник.Валюты КАК Т ГДЕ Т.Б = 1",
    ] {
        let root = assert_one_error(input, "'КОНЕЦ' / 'END'");
        assert_eq!(names(&root)[0], "Итог", "{input}");
    }

    let subq = parse_sdbl("SELECT S.Total FROM (SELECT CASE WHEN 1 THEN 2 Total) AS S");
    assert_eq!(count_kind(&subq.syntax_node(), SyntaxKind::SDBL_ALIAS), 2);

    let ext = parse_sdbl("ВЫБРАТЬ ВЫБОР КОГДА Т.А = 1 ТОГДА 1 Итог {ВЫБРАТЬ Т.А} ИЗ Т КАК Т");
    assert_eq!(names(&ext.syntax_node())[0], "Итог");

    let bare_ext = parse_sdbl("ВЫБРАТЬ ВЫБОР КОГДА Т.А = 1 ТОГДА 1 {ВЫБРАТЬ Т.А} ИЗ Т КАК Т");
    assert_eq!(count_kind(&bare_ext.syntax_node(), SyntaxKind::SDBL_QUERY_EXTENSION), 1);

    let unclosed_ext = parse_sdbl("ВЫБРАТЬ ВЫБОР КОГДА Т.А = 1 ТОГДА 1 {ВЫБРАТЬ Т.А");
    assert_eq!(count_kind(&unclosed_ext.syntax_node(), SyntaxKind::SDBL_QUERY_EXTENSION), 1);

    // An unclosed stray `{` right before `ИЗ` is skipped so `FROM` and `WHERE` survive.
    let stray_brace =
        parse_sdbl("ВЫБРАТЬ ВЫБОР КОГДА Т.А = 1 ТОГДА 1 { ИЗ Таблица КАК Т ГДЕ Т.Б = 1");
    assert_eq!(
        (
            count_kind(&stray_brace.syntax_node(), SyntaxKind::SDBL_FROM_CLAUSE),
            count_kind(&stray_brace.syntax_node(), SyntaxKind::SDBL_WHERE_CLAUSE),
        ),
        (1, 1)
    );

    // Dangling dot before explicit `AS End` still preserves the field alias.
    let dangling = parse_sdbl("SELECT CASE WHEN B THEN T. AS End FROM T");
    assert_eq!(count_kind(&dangling.syntax_node(), SyntaxKind::SDBL_ALIAS), 1);
}

/// Recovery inside a nested `ВЫБОР` does not swallow the enclosing `ВЫБОР`'s `ТОГДА` / `ИНАЧЕ … КОНЕЦ`,
/// and distinguishes a stray `THEN` inside a closed nested `CASE` from an outer `THEN`.
#[test]
fn a_fault_inside_a_nested_case_keeps_the_outer_else() {
    let input = "ВЫБРАТЬ ВЫБОР КОГДА Т.А = 1 ТОГДА ВЫБОР КОГДА Т.Б = 2 ТОГДА 3 ТОГДА 4 КОНЕЦ \
                 ИНАЧЕ 0 КОНЕЦ КАК П ИЗ Справочник.Валюты КАК Т ГДЕ Т.Б = 1";
    let root = assert_one_error(input, "'КОНЕЦ' / 'END'");
    assert_eq!(names(&root), ["П", "Т"]);
    assert_eq!(count_kind(&root, SyntaxKind::SDBL_CASE_EXPR), 2);

    let in_cond = parse_sdbl(
        "SELECT CASE WHEN CASE WHEN B THEN TRUE ELSE FALSE THEN 3 ELSE 4 END AS R FROM T",
    );
    assert_eq!(in_cond.errors().len(), 1, "{:?}", in_cond.errors());
    assert_eq!(count_kind(&in_cond.syntax_node(), SyntaxKind::SDBL_CASE_EXPR), 2);

    let doubly_nested = parse_sdbl(
        "SELECT CASE WHEN A THEN CASE WHEN CASE WHEN B THEN TRUE ELSE FALSE THEN 3 ELSE &Fallback END ELSE 5 END AS R FROM T",
    );
    assert_eq!(count_kind(&doubly_nested.syntax_node(), SyntaxKind::SDBL_PARAMETER), 1);

    let keyword_alias_field = parse_sdbl(
        "SELECT CASE WHEN A THEN CASE WHEN CASE WHEN B THEN TRUE THEN FALSE END THEN 3 ELSE &Fallback END ELSE Итоги.Выбор END AS R FROM T AS Итоги",
    );
    assert_eq!(count_kind(&keyword_alias_field.syntax_node(), SyntaxKind::SDBL_PARAMETER), 1);

    let stray_inner_then = parse_sdbl(
        "SELECT CASE WHEN CASE WHEN B THEN TRUE THEN FALSE END THEN 3 ELSE 4 END AS R FROM T",
    );
    let outer = first_of_kind(&stray_inner_then.syntax_node(), SyntaxKind::SDBL_CASE_EXPR);
    assert!(outer.text().to_string().trim_end().ends_with("END THEN 3 ELSE 4 END"), "{outer:#?}");
}

/// Member access `).End` / `).Конец` in `CASE` recovery does not depend on whether the scan
/// table was first built at top level or inside parentheses, and stray `). DROP` still stops.
#[test]
fn member_dot_after_paren_in_case_scan_is_independent_of_first_recovery_depth() {
    let q = "SELECT CASE WHEN B = 1 CAST(A AS Catalog.T).End ELSE 0 END AS R FROM T";
    for prefix in ["SELECT (CASE WHEN X THEN 1 END); ", ""] {
        let root = parse_sdbl(&format!("{prefix}{q}")).syntax_node();
        assert_eq!(count_kind(&root, SyntaxKind::SDBL_FUNCTION_CALL), 1, "{prefix}");
    }

    let cast_leftover =
        parse_sdbl("SELECT CASE WHEN X THEN 1 ВЫРАЗИТЬ(А КАК СТРОКА).Конец ELSE 2 END");
    assert_eq!(cast_leftover.errors().len(), 1, "{:?}", cast_leftover.errors());
    assert_eq!(count_kind(&cast_leftover.syntax_node(), SyntaxKind::SDBL_CASE_EXPR), 1);

    let stray_paren_drop =
        parse_sdbl("SELECT (CASE WHEN X THEN 1 junk END), CASE WHEN B THEN 2 ) . DROP End");
    assert_eq!(count_kind(&stray_paren_drop.syntax_node(), SyntaxKind::SDBL_DROP_QUERY), 1);
}

/// `tokens_before` stops at `УНИЧТОЖИТЬ` / `DROP` even after a non-qualifying dot or line break,
/// and treats parens inside `{…}` extension blocks as opaque.
#[test]
fn an_unclosed_case_does_not_cross_drop_query_boundary() {
    for input in ["SELECT CASE WHEN 1 THEN 2 DROP End", "SELECT CASE WHEN 1 THEN 2 .\nDROP End"] {
        let parse = parse_sdbl(input);
        let root = parse.syntax_node();
        assert_eq!(root.text().to_string(), input);
        assert_eq!(count_kind(&root, SyntaxKind::SDBL_DROP_QUERY), 1, "{input}");
    }

    let braces =
        parse_sdbl("ВЫБРАТЬ ВЫБОР КОГДА Т.А = 1 ТОГДА 1 ( КОНЕЦ {ГДЕ ) } ИЗ Т КАК Т ГДЕ Т.Б = 1");
    let messages: Vec<_> = braces.errors().iter().map(|e| e.message().to_string()).collect();
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert!(messages[0].contains("Пропуск"), "{messages:?}");
    assert_eq!(names(&braces.syntax_node()), ["Т"]);
}

/// Independent missing words inside one expression are both reported when tokens separate them.
#[test]
fn independent_missing_words_in_one_expression_are_both_reported() {
    for input in [
        "SELECT CASE WHEN CAST(A) = 1 END AS P FROM T",
        "ВЫБРАТЬ 1 ИЗ Т ГДЕ Т.Код МЕЖДУ ВЫРАЗИТЬ(Т.А) + 1",
        "ВЫБРАТЬ ВЫРАЗИТЬ(ВЫРАЗИТЬ(Т.А) + 1) ИЗ Т",
    ] {
        let parse = parse_sdbl(input);
        assert_eq!(parse.errors().len(), 2, "{input}: {:?}", parse.errors());
    }
}

/// Chained `ЕСТЬ` / `IS` without `NULL` after a comparison still reports missing `NULL` and keeps the tail.
#[test]
fn chained_is_without_null_reports_missing_null_and_keeps_tail() {
    let input = "ВЫБРАТЬ 1 ИЗ Т КАК Т ГДЕ А = 1 ЕСТЬ УПОРЯДОЧИТЬ ПО А";
    let parse = parse_sdbl(input);
    let messages: Vec<_> = parse.errors().iter().map(|e| e.message().to_string()).collect();
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert!(messages[0].contains("'NULL' после 'ЕСТЬ'"), "{messages:?}");
    let root = parse.syntax_node();
    assert_eq!(count_kind(&root, SyntaxKind::SDBL_IS_NULL_EXPR), 1);
    assert_eq!(count_kind(&root, SyntaxKind::SDBL_ORDER_CLAUSE), 1);
}

/// Many flat unclosed `CASE` expressions (including with `End.A` qualifiers) recover in linear time.
#[test]
fn flat_sequence_of_unclosed_cases_recovers_without_quadratic_blowup() {
    for (label, input) in [
        ("plain", format!("SELECT {}0", "CASE WHEN X THEN 1 junk + ".repeat(10_000))),
        (
            "end-qualifier",
            format!("SELECT {}0 FROM T AS End", "CASE WHEN X THEN End.A junk + ".repeat(10_000)),
        ),
    ] {
        let start = std::time::Instant::now();
        let parse = parse_sdbl(&input);
        let elapsed = start.elapsed();
        assert_eq!(parse.syntax_node().text().to_string(), input, "{label}");
        assert!(parse.has_errors(), "{label}");
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "{label}: expected linear recovery, took {elapsed:?}"
        );
    }
}

/// What stands in place of the missing word belongs to no rule. It is the same fault, so
/// skipping it adds no error at the same position.
#[test]
fn text_in_place_of_a_missing_word_is_not_a_second_error() {
    for (condition, expected) in [
        ("Т.Код ЕСТЬ 5", "'NULL' после 'ЕСТЬ'"),
        ("T.Code IS NOT 5", "'NULL' после 'ЕСТЬ'"),
        ("Т.Код МЕЖДУ 1 5", "'И' / 'AND'"),
        ("Т.Код НЕ 5", "после 'НЕ' / 'NOT'"),
        ("ВЫРАЗИТЬ(Т.Код, КАК СТРОКА(10))", "'КАК' / 'AS' и тип"),
        ("ВЫРАЗИТЬ(Т.Код, СТРОКА(10))", "'КАК' / 'AS' и тип"),
    ] {
        for (before, after) in [
            ("ВЫБРАТЬ Т.Код КАК П ИЗ Справочник.Валюты КАК Т ГДЕ ", ""),
            ("ВЫБРАТЬ ", " КАК П ИЗ Справочник.Валюты КАК Т"),
            ("ВЫБРАТЬ ВЫБОР КОГДА ", " ТОГДА 1 КОНЕЦ КАК П ИЗ Справочник.Валюты КАК Т"),
        ] {
            let input = format!("{before}{condition}{after}");
            let parse = parse_sdbl(&input);
            let messages: Vec<_> = parse.errors().iter().map(|e| e.message().to_string()).collect();
            assert_eq!(messages.len(), 1, "{input}: {messages:?}");
            assert!(messages[0].contains(expected), "{input}: {messages:?}");

            let root = parse.syntax_node();
            assert_eq!(root.text().to_string(), input);
            let text_of = |kind| first_of_kind(&root, kind).text().to_string();
            assert_eq!(text_of(SyntaxKind::SDBL_ALIAS).trim_end(), "КАК П", "{input}");
            assert_eq!(text_of(SyntaxKind::SDBL_TABLE_REF).trim_end(), "Справочник.Валюты");
        }
    }
    // A second argument is still read as one.
    let parse = parse_sdbl("ВЫБРАТЬ ВЫРАЗИТЬ(Т.Код, СТРОКА(10)) КАК П ИЗ Т КАК Т");
    assert_eq!(count_kind(&parse.syntax_node(), SyntaxKind::SDBL_FUNCTION_CALL), 2);
    // The comma ends no filter, so everything behind it is one leftover.
    let parse = parse_sdbl("ВЫБРАТЬ Т.Код КАК П ИЗ Т КАК Т ГДЕ Т.Код МЕЖДУ 1, 5");
    assert_eq!(parse.errors().len(), 1, "{:?}", parse.errors());
}

#[test]
fn a_fault_away_from_the_missing_word_is_still_reported() {
    for (condition, count) in
        [("Т.Код = 1 5", 1), ("Т.Код НЕ = 1 5", 2), ("ВЫБОР КОГДА Т.Код = 1 ИНАЧЕ 2", 2)]
    {
        for input in [
            format!("ВЫБРАТЬ Т.Код КАК П ИЗ Справочник.Валюты КАК Т ГДЕ {condition}"),
            format!("ВЫБРАТЬ {condition} КАК П ИЗ Справочник.Валюты КАК Т"),
        ] {
            let parse = parse_sdbl(&input);
            assert_eq!(parse.errors().len(), count, "{input}: {:?}", parse.errors());
        }
    }
}

/// The operand or the paren missing at the same place already has its own error.
#[test]
fn an_error_at_the_same_place_replaces_the_missing_word() {
    for condition in ["Т.Код МЕЖДУ", "ВЫРАЗИТЬ(Т.Код"] {
        let input = format!("ВЫБРАТЬ Т.Код КАК П ИЗ Справочник.Валюты КАК Т ГДЕ {condition}");
        let parse = parse_sdbl(&input);
        assert_eq!(parse.errors().len(), 1, "{input}: {:?}", parse.errors());
    }
}

#[test]
fn every_complete_form_beside_these_words_stays_clean() {
    for condition in [
        "Т.Дата = ТЕКУЩАЯДАТА()",
        "Т.Код ЕСТЬ NULL",
        "Т.Код ЕСТЬ НЕ NULL",
        "НЕ Т.Код ЕСТЬ NULL",
        "T.Code IS NOT NULL",
        "Т.Код НЕ МЕЖДУ 1 И 5 И Т.Имя = \"А\"",
        "Т.Дата МЕЖДУ &Начало И ДОБАВИТЬКДАТЕ(&Начало, МЕСЯЦ, -1)",
        "T.Code NOT BETWEEN -1 AND 1",
        "Т.Код НЕ В (1, 2)",
        "Т.Код НЕ В (&Коды)",
        "(Т.Код, Т.Имя) НЕ В (ВЫБРАТЬ С.Код, С.Имя ИЗ С КАК С)",
        "Т.Ссылка НЕ В ИЕРАРХИИ (&Группа)",
        "T.Ref NOT IN HIERARCHY (&Group)",
        "Т.Имя НЕ ПОДОБНО \"А!%\" СПЕЦСИМВОЛ \"!\"",
        "T.Name NOT LIKE &Mask ESCAPE \"!\"",
        "НЕ Т.Флаг",
        "НЕ (Т.Код = 1 ИЛИ НЕ &Флаг)",
        "ВЫБОР КОГДА Т.Код ЕСТЬ NULL ТОГДА 1 КОГДА Т.Код МЕЖДУ 1 И 2 ТОГДА 2 КОНЕЦ = 1",
        "ВЫБОР Т.Код КОГДА 1 ТОГДА &А ИНАЧЕ &Б КОНЕЦ = 1",
        "CASE T.Code WHEN 1 THEN 2 ELSE 3 END = 3",
        "ВЫРАЗИТЬ(Т.Док КАК Документ.Заказ).Номер НЕ В (&Номера)",
        "ВЫРАЗИТЬ(Т.Код + 1 КАК ЧИСЛО(10, 2)) > 0",
        "CAST(&Value AS STRING(10)) = \"A\"",
        "Т.Есть = 1 И Т.Между = 2 И Т.Не = 3",
        "Т.Код МЕЖДУ &А И &Б {ГДЕ Т.Код НЕ В (&Коды), Т.Имя КАК Имя}",
    ] {
        parse_no_errors(&format!("ВЫБРАТЬ Т.Код КАК А ИЗ Справочник.Валюты КАК Т ГДЕ {condition}"));
    }
    parse_no_errors(
        "ВЫБРАТЬ 1 КАК А ИЗ РегистрНакопления.Продажи.Остатки(\
         {(&Дата)}, Товар НЕ В (&Товары) {(Склад)}) КАК П",
    );
}
