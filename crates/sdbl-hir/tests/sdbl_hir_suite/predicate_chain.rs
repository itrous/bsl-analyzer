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
