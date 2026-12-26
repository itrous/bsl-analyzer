//! A predicate tail that follows another one lowers with that predicate as its left operand,
//! and what stands after it is lowered like any other part of the condition.

use sdbl_hir::{lower_sdbl_to_hir, ExprHir, InValues, SdblDiagnostic};

#[test]
fn a_query_after_a_comparison_and_in_is_lowered_with_the_condition() {
    let query = "ВЫБРАТЬ Т.Код КАК Код ИЗ Справочник.Товары КАК Т \
                 ГДЕ Т.ПометкаУдаления = ИСТИНА В (ВЫБРАТЬ ВЫДУМАННАЯФУНКЦИЯ(Ц.Товар) ИЗ РегистрСведений.Цены КАК Ц)";
    let package = lower_sdbl_to_hir(&parser::parse_sdbl(query), None);

    let Some(ExprHir::In { expr, values: InValues::Subquery(nested), negated, .. }) =
        &package.queries()[0].hir.where_clause
    else {
        panic!(
            "expected a membership test against a query, got {:?}",
            package.queries()[0].hir.where_clause
        );
    };
    assert!(!negated);
    assert!(
        matches!(expr.as_ref(), ExprHir::BinaryOp { .. }),
        "the tested operand is the comparison, got {expr:?}"
    );
    assert_eq!(nested.from[0].alias.as_ref().map(|a| a.as_str()), Some("Ц"));

    let unknown: Vec<&str> = package
        .all_diagnostics()
        .filter_map(|diagnostic| match diagnostic {
            SdblDiagnostic::UnknownFunction { function_name, .. } => Some(function_name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(unknown, ["ВЫДУМАННАЯФУНКЦИЯ"], "the query after `В` is checked");
}

#[test]
fn is_null_after_a_comparison_keeps_its_own_negation_and_operand() {
    let query = "ВЫБРАТЬ 1 КАК Поле ИЗ Справочник.Товары КАК Т ГДЕ Т.Код = NULL ЕСТЬ НЕ NULL";
    let package = lower_sdbl_to_hir(&parser::parse_sdbl(query), None);
    let Some(ExprHir::IsNull { expr, negated, .. }) = &package.queries()[0].hir.where_clause else {
        panic!("expected a null test, got {:?}", package.queries()[0].hir.where_clause);
    };
    assert!(negated);
    assert!(matches!(expr.as_ref(), ExprHir::BinaryOp { .. }));
}

#[test]
fn deep_predicate_chain_lowers_within_small_stack() {
    std::thread::Builder::new()
        .stack_size(1024 * 1024)
        .spawn(|| {
            let mut nested_eq = String::from("ИСТИНА");
            for _ in 0..20 {
                nested_eq = format!("({nested_eq}){}", " = ИСТИНА".repeat(50));
            }
            let mut nested_mixed = String::from("ИСТИНА");
            for _ in 0..10 {
                nested_mixed = format!("({nested_mixed}){}", " = ИСТИНА В (ИСТИНА)".repeat(30));
            }
            for (label, query) in [
                ("flat-eq", format!("ВЫБРАТЬ 1 ГДЕ ИСТИНА{}", " = ИСТИНА".repeat(4000))),
                ("flat-in", format!("ВЫБРАТЬ 1 ГДЕ ИСТИНА{}", " В (ИСТИНА)".repeat(4000))),
                ("nested-eq", format!("ВЫБРАТЬ 1 ГДЕ {nested_eq}")),
                ("nested-mixed", format!("ВЫБРАТЬ 1 ГДЕ {nested_mixed}")),
            ] {
                let parse = parser::parse_sdbl(&query);
                assert!(parse.has_errors(), "{label}: excessive predicate chain must be capped");
                let _package = lower_sdbl_to_hir(&parse, None);
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn outer_query_diagnostics_stay_on_outer_query_with_chained_subquery() {
    let query = "ВЫБРАТЬ ВЫДУМАННАЯФУНКЦИЯ(1) КАК Поле ГДЕ 1 = 1 В (ВЫБРАТЬ ИСТИНА)";
    let package = lower_sdbl_to_hir(&parser::parse_sdbl(query), None);
    let outer = &package.queries()[0].hir;
    assert!(
        outer.diagnostics.iter().any(|d| matches!(d, SdblDiagnostic::UnknownFunction { .. })),
        "outer query must keep its own diagnostic, got {outer:#?}"
    );
}
