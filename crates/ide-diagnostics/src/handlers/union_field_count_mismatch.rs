use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsConfig, DiagnosticsContext};
use hir::IdConversion;
use rustc_hash::{FxHashMap, FxHashSet};
use sdbl_hir::{self, Name};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Blocker,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 5,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Error, MetadataTag::Sql],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub(crate) fn dispatch(
    config: &DiagnosticsConfig,
    diag: &sdbl_hir::SdblDiagnostic,
    mapper: &crate::sdbl_utils::SdblPositionMapper,
    query_text: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    if let sdbl_hir::SdblDiagnostic::UnionFieldCountMismatch { expected, actual, range, .. } = diag
    {
        let code = DiagnosticCode::UnionFieldCountMismatch;
        diagnostics.push(Diagnostic {
            code,
            message: sdbl_hir::union_field_count_mismatch_message(*expected, *actual),
            severity: config.severity(code),
            range: mapper.map_range(*range, query_text),
            tags: config.tags(code),
            fixes: vec![],
        });
    }
}

/// Whether the owner body of `sdbl_id` holds one of `parameters` as a string literal of its own
/// (outside the query literal itself and any `+` concatenation feeding it), ampersand included:
/// `СтрЗаменить(Текст, "&Поля", Поля)`, `Замены.Вставить("&Поля", Поля)`.
/// A parameter is given its value by the bare name, so such a string marks a place in a template,
/// and a list of fields may come where one column was counted.
// shortcut: scans any string literal `"&Name"` in the same body without per-query dataflow or
// execution-order binding (needed for map-stored replacements like `Замены.Вставить`); upgrade to
// flow analysis if real methods with multiple queries or execute-before-replace hit missed errors.
pub(crate) fn has_a_placeholder(
    bodies: &hir::ModuleBodies,
    sdbl_id: hir::SdblExprId,
    parameters: &[Name],
) -> bool {
    if parameters.is_empty() {
        return false;
    }
    let Some(body) = (match sdbl_id.owner {
        hir::DefWithBodyId::Method(local_id) => bodies.body(local_id),
        hir::DefWithBodyId::ModuleCode => bodies.module_code(),
    }) else {
        return false;
    };
    let query_expr = sdbl_id.expr_id;
    let concat_pieces = own_concat_exprs(body, query_expr);
    let marks = |text: &str, parameter: &Name| {
        text.trim_start_matches(|c: char| c == ',' || c.is_whitespace())
            .strip_prefix('&')
            .and_then(|text| text.strip_prefix(parameter.as_str()))
            .is_some_and(|rest| rest.chars().all(|c| c == ',' || c.is_whitespace()))
    };
    body.exprs_iter().any(|(expr_id, expr)| {
        if expr_id == query_expr || concat_pieces.contains(&expr_id) {
            return false;
        }
        let hir::Expr::Literal(hir::Literal::String(text)) = expr else {
            return false;
        };
        parameters.iter().any(|parameter| marks(text, parameter))
    })
}

fn own_concat_exprs(body: &hir::Body, query_expr: hir::ExprId) -> FxHashSet<hir::ExprId> {
    let mut add_parents: FxHashMap<hir::ExprId, hir::ExprId> = FxHashMap::default();
    for (expr_id, expr) in body.exprs_iter() {
        if let hir::Expr::BinaryOp { lhs, rhs, op: hir::BinaryOp::Add } = expr {
            add_parents.insert(hir::ExprId::from_idx(*lhs), expr_id);
            add_parents.insert(hir::ExprId::from_idx(*rhs), expr_id);
        }
    }
    let mut root = query_expr;
    while let Some(&parent) = add_parents.get(&root) {
        root = parent;
    }
    if root == query_expr {
        return FxHashSet::default();
    }
    let mut result = FxHashSet::default();
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        if !result.insert(id) {
            continue;
        }
        if let hir::Expr::BinaryOp { lhs, rhs, op: hir::BinaryOp::Add } = body.expr(id) {
            stack.push(hir::ExprId::from_idx(*lhs));
            stack.push(hir::ExprId::from_idx(*rhs));
        }
    }
    result
}

pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    crate::sdbl_utils::collect_sdbl_via_dispatch(
        ctx,
        DiagnosticCode::UnionFieldCountMismatch,
        dispatch,
    )
}

#[cfg(test)]
mod tests {
    use crate::standalone_query::validate_query_text;
    use crate::test_utils::format_diags;
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use expect_test::{expect, Expect};

    /// The count of a plain select list is a fact of the query text, so the rule is checked here
    /// without a resolver on purpose.
    fn check(query: &str, expected: Expect) {
        let config = DiagnosticsConfig::all_enabled();
        let diagnostics: Vec<_> = validate_query_text(&config, None, query)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::UnionFieldCountMismatch)
            .collect();
        expected.assert_eq(&format_diags(query, &diagnostics));
    }

    #[test]
    fn positive_second_part_has_fewer_fields() {
        check(
            "ВЫБРАТЬ
	Б.Наименование КАК Наименование,
	Б.ПометкаУдаления КАК ПометкаУдаления
ИЗ
	Справочник.ИнформационныеБазы КАК Б
ОБЪЕДИНИТЬ ВСЕ
ВЫБРАТЬ
	Т.Наименование КАК Наименование
ИЗ
	Справочник.ИнформационныеБазы КАК Т",
            expect![[r#"
                UnionFieldCountMismatch @ 8:2..8:33
                  message: Разное количество полей в объединяемых запросах: в первом запросе 2, в этом 1
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn negative_equal_counts() {
        check(
            "ВЫБРАТЬ
	Б.Наименование КАК Наименование,
	Б.ПометкаУдаления КАК ПометкаУдаления
ИЗ
	Справочник.ИнформационныеБазы КАК Б
ОБЪЕДИНИТЬ ВСЕ
ВЫБРАТЬ
	Т.Наименование КАК Наименование,
	Т.ПометкаУдаления КАК ПометкаУдаления
ИЗ
	Справочник.ИнформационныеБазы КАК Т",
            expect![[""]],
        );
    }

    #[test]
    fn negative_asterisk_over_an_unenumerable_source_is_silent() {
        check(
            "ВЫБРАТЬ
	Б.*
ИЗ
	Справочник.ИнформационныеБазы КАК Б
ОБЪЕДИНИТЬ ВСЕ
ВЫБРАТЬ
	Т.Наименование КАК Наименование
ИЗ
	Справочник.ИнформационныеБазы КАК Т",
            expect![[""]],
        );
    }

    #[test]
    fn positive_only_the_mismatching_part_of_three_is_reported() {
        check(
            "ВЫБРАТЬ А.Код КАК Код ИЗ Справочник.Валюты КАК А
ОБЪЕДИНИТЬ ВСЕ
ВЫБРАТЬ Б.Код КАК Код ИЗ Справочник.Валюты КАК Б
ОБЪЕДИНИТЬ ВСЕ
ВЫБРАТЬ Г.Код КАК Код, Г.Наименование КАК Наименование ИЗ Справочник.Валюты КАК Г",
            expect![[r#"
                UnionFieldCountMismatch @ 5:9..5:55
                  message: Разное количество полей в объединяемых запросах: в первом запросе 1, в этом 2
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn positive_union_inside_a_derived_table() {
        check(
            "ВЫБРАТЬ Т.Код КАК Код ИЗ (
ВЫБРАТЬ А.Код КАК Код, А.Наименование КАК Наименование ИЗ Справочник.Валюты КАК А
ОБЪЕДИНИТЬ ВСЕ
ВЫБРАТЬ Б.Код КАК Код ИЗ Справочник.Валюты КАК Б) КАК Т",
            expect![[r#"
                UnionFieldCountMismatch @ 4:9..4:22
                  message: Разное количество полей в объединяемых запросах: в первом запросе 2, в этом 1
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn positive_union_inside_in_subquery() {
        check(
            "ВЫБРАТЬ Т.Код КАК Код ИЗ Справочник.Валюты КАК Т
ГДЕ Т.Код В (ВЫБРАТЬ А.Код ИЗ Справочник.Валюты КАК А
ОБЪЕДИНИТЬ ВСЕ
ВЫБРАТЬ Б.Код, Б.Наименование ИЗ Справочник.Валюты КАК Б)",
            expect![[r#"
                UnionFieldCountMismatch @ 4:9..4:30
                  message: Разное количество полей в объединяемых запросах: в первом запросе 1, в этом 2
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn asterisk_over_a_derived_table_is_counted_through_its_select_list() {
        check(
            "ВЫБРАТЬ Т.* ИЗ (ВЫБРАТЬ А.Код КАК Код, А.Наименование КАК Наименование ИЗ Справочник.Валюты КАК А) КАК Т
ОБЪЕДИНИТЬ ВСЕ
ВЫБРАТЬ Б.Код КАК Код ИЗ Справочник.Валюты КАК Б",
            expect![[r#"
                UnionFieldCountMismatch @ 3:9..3:22
                  message: Разное количество полей в объединяемых запросах: в первом запросе 2, в этом 1
                  severity: Blocker"#]],
        );
        check(
            "ВЫБРАТЬ Т.* ИЗ (ВЫБРАТЬ А.Код КАК Код, А.Наименование КАК Наименование ИЗ Справочник.Валюты КАК А) КАК Т
ОБЪЕДИНИТЬ ВСЕ
ВЫБРАТЬ Б.Код КАК Код, Б.Наименование КАК Наименование ИЗ Справочник.Валюты КАК Б",
            expect![[""]],
        );
    }

    #[test]
    fn a_syntax_error_silences_the_count() {
        check(
            "ВЫБРАТЬ А.Код КАК Код, А.Наименование КАК Наименование ИЗ Справочник.Валюты КАК А
ОБЪЕДИНИТЬ ВСЕ
ВЫБРАТЬ Б.Код КАК Код ИЗ Справочник.Валюты КАК Б ГДЕ ((",
            expect![[""]],
        );
    }

    #[test]
    fn negative_comma_source_with_unlowered_join_asterisk_is_silent() {
        check(
            "SELECT * FROM (SELECT 1 AS X) AS A, (SELECT 2 AS Y) AS B INNER JOIN (SELECT 3 AS Z) AS C ON B.Y = C.Z
UNION ALL
SELECT 1 AS X, 2 AS Y, 3 AS Z",
            expect![[""]],
        );
    }

    #[test]
    fn positive_union_mismatch_in_virtual_table_param_is_reported() {
        let query = "ВЫБРАТЬ О.Товар ИЗ РегистрНакопления.Товары.Остатки(&Дата, Товар В (ВЫБРАТЬ С.Ссылка ИЗ Справочник.Номенклатура КАК С ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ Н.Ссылка, Н.Код ИЗ Справочник.Номенклатура КАК Н)) КАК О";
        let found: Vec<_> = validate_query_text(&DiagnosticsConfig::all_enabled(), None, query)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::UnionFieldCountMismatch)
            .collect();
        assert_eq!(found.len(), 1, "{found:?}");
    }

    #[test]
    fn negative_synthetic_query_parse_error_silences_union_mismatch() {
        let ds = validate_query_text(
            &DiagnosticsConfig::all_enabled(),
            None,
            "SELECT (SELECT 1 AS X) AS X, 2 AS Y UNION ALL SELECT 3 AS X",
        );
        assert!(ds.iter().any(|d| d.code == DiagnosticCode::QueryParseError));
        assert!(!ds.iter().any(|d| d.code == DiagnosticCode::UnionFieldCountMismatch));
    }
}
