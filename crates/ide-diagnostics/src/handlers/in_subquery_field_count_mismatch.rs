use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsConfig, DiagnosticsContext};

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
    if let sdbl_hir::SdblDiagnostic::InSubqueryFieldCountMismatch {
        expected, actual, range, ..
    } = diag
    {
        crate::sdbl_utils::dispatch_simple(
            config,
            DiagnosticCode::InSubqueryFieldCountMismatch,
            &sdbl_hir::in_subquery_field_count_mismatch_message(*expected, *actual),
            *range,
            mapper,
            query_text,
            diagnostics,
        );
    }
}

pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    crate::sdbl_utils::collect_sdbl_via_dispatch(
        ctx,
        DiagnosticCode::InSubqueryFieldCountMismatch,
        dispatch,
    )
}

#[cfg(test)]
mod tests {
    use crate::standalone_query::validate_query_text;
    use crate::test_utils::format_diags;
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use expect_test::{expect, Expect};

    fn check(query: &str, expected: Expect) {
        let config = DiagnosticsConfig::all_enabled();
        let diagnostics: Vec<_> = validate_query_text(&config, None, query)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::InSubqueryFieldCountMismatch)
            .collect();
        expected.assert_eq(&format_diags(query, &diagnostics));
    }

    #[test]
    fn single_lhs_two_rhs_columns_highlights_second_column() {
        check(
            "ВЫБРАТЬ 1 КАК Код, 2 КАК Сумма ПОМЕСТИТЬ ВТ;\n\
             ВЫБРАТЬ Т.Код КАК Код ИЗ ВТ КАК Т\n\
             ГДЕ Т.Код В (ВЫБРАТЬ Строки.Код КАК Код, Строки.Сумма КАК Сумма ИЗ ВТ КАК Строки)",
            expect![[r#"
                InSubqueryFieldCountMismatch @ 3:42..3:64
                  message: Несовпадение числа полей в операторе В: слева 1, подзапрос возвращает 2
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn single_lhs_single_rhs_column_ok() {
        check(
            "ВЫБРАТЬ 1 КАК Код, 2 КАК Сумма ПОМЕСТИТЬ ВТ;\n\
             ВЫБРАТЬ Т.Код КАК Код ИЗ ВТ КАК Т\n\
             ГДЕ Т.Код В (ВЫБРАТЬ Строки.Код КАК Код ИЗ ВТ КАК Строки)",
            expect![""],
        );
    }

    #[test]
    fn tuple_lhs_matching_two_columns_ok() {
        check(
            "ВЫБРАТЬ 1 КАК Код, 2 КАК Сумма ПОМЕСТИТЬ ВТ;\n\
             ВЫБРАТЬ Т.Код КАК Код ИЗ ВТ КАК Т\n\
             ГДЕ (Т.Код, Т.Сумма) В (ВЫБРАТЬ Строки.Код КАК Код, Строки.Сумма КАК Сумма ИЗ ВТ КАК Строки)",
            expect![""],
        );
    }

    #[test]
    fn tuple_lhs_fewer_rhs_columns_reports() {
        check(
            "SELECT 1 AS Code, 2 AS Amount INTO TT;\n\
             SELECT T.Code AS Code FROM TT AS T\n\
             WHERE (T.Code, T.Amount) IN (SELECT Rows.Code AS Code FROM TT AS Rows)",
            expect![[r#"
                InSubqueryFieldCountMismatch @ 3:37..3:54
                  message: Несовпадение числа полей в операторе В: слева 2, подзапрос возвращает 1
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn asterisk_over_unenumerable_source_stays_silent() {
        check(
            "ВЫБРАТЬ 1 КАК Код, 2 КАК Сумма ПОМЕСТИТЬ ВТ;\n\
             ВЫБРАТЬ Т.Код КАК Код ИЗ ВТ КАК Т\n\
             ГДЕ Т.Код В (ВЫБРАТЬ * ИЗ ВТ КАК Строки)",
            expect![""],
        );
    }

    #[test]
    fn nested_expression_does_not_count_as_extra_column() {
        check(
            "ВЫБРАТЬ Т.Код КАК Код ИЗ Справочник.Товары КАК Т\n\
             ГДЕ Т.Код В (ВЫБРАТЬ ЕСТЬNULL(С.Код, 0) + 1 КАК Код ИЗ Справочник.Товары КАК С)",
            expect![""],
        );
    }
}
