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
    if let sdbl_hir::SdblDiagnostic::TempTableAppendMismatch { table_name, problem, range } = diag {
        crate::sdbl_utils::dispatch_simple(
            config,
            DiagnosticCode::QueryTempTableAppendMismatch,
            &sdbl_hir::temp_table_append_mismatch_message(table_name, problem),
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
        DiagnosticCode::QueryTempTableAppendMismatch,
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
            .filter(|d| {
                matches!(
                    d.code,
                    DiagnosticCode::QueryTempTableAppendMismatch | DiagnosticCode::QueryParseError
                )
            })
            .collect();
        expected.assert_eq(&format_diags(query, &diagnostics));
    }

    #[test]
    fn missing_column_in_append_reports() {
        check(
            "ВЫБРАТЬ 1 КАК Код, 2 КАК Сумма ПОМЕСТИТЬ ВТ;\n\
             ВЫБРАТЬ 3 КАК Код ДОБАВИТЬ ВТ",
            expect![[r#"
                QueryTempTableAppendMismatch @ 2:28..2:30
                  message: Не заполнены все поля временной таблицы "ВТ": отсутствует поле "Сумма"
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn matching_columns_in_append_clean() {
        check(
            "ВЫБРАТЬ 1 КАК Код, 2 КАК Сумма ПОМЕСТИТЬ ВТ;\n\
             ВЫБРАТЬ 3 КАК Код, 4 КАК Сумма ДОБАВИТЬ ВТ",
            expect![""],
        );
    }

    #[test]
    fn type_mismatch_in_append_reports() {
        check(
            "ВЫБРАТЬ 1 КАК Код, 2 КАК Сумма ПОМЕСТИТЬ ВТ;\n\
             ВЫБРАТЬ \"три\" КАК Код, 4 КАК Сумма ДОБАВИТЬ ВТ",
            expect![[r#"
                QueryTempTableAppendMismatch @ 2:9..2:14
                  message: Несоответствие типов при добавлении во временную таблицу "ВТ" в поле "Код": ожидается Число, получен Строка
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn extra_column_in_append_reports() {
        check(
            "SELECT 1 AS Code, 2 AS Amount INTO TT;\n\
             SELECT 3 AS Code, 4 AS Amount, 5 AS Extra ADD TT",
            expect![[r#"
                QueryTempTableAppendMismatch @ 2:32..2:42
                  message: Поле "Extra" отсутствует во временной таблице "TT"
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn repeated_append_keeps_schema_and_validates_all() {
        check(
            "ВЫБРАТЬ 1 КАК Код, 2 КАК Сумма ПОМЕСТИТЬ ВТ;\n\
             ВЫБРАТЬ 3 КАК Код, 4 КАК Сумма ДОБАВИТЬ ВТ;\n\
             ВЫБРАТЬ 5 КАК Код, 6 КАК Сумма ДОБАВИТЬ ВТ",
            expect![""],
        );
    }

    #[test]
    fn append_does_not_trigger_temp_table_without_index() {
        let config = DiagnosticsConfig::all_enabled();
        let query = "ВЫБРАТЬ 1 КАК Код ПОМЕСТИТЬ ВТ ИНДЕКСИРОВАТЬ ПО Код;\n\
                     ВЫБРАТЬ 2 КАК Код ДОБАВИТЬ ВТ";
        let diags = validate_query_text(&config, None, query);
        assert!(
            !diags.iter().any(|d| d.code == DiagnosticCode::QueryTempTableWithoutIndex),
            "ADD must not require INDEX BY: {diags:?}"
        );
    }

    fn config_with_compat(mode: &str) -> bsl_metadata::Configuration {
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Configuration uuid="10000000-0000-0000-0000-000000000000">
        <Properties>
            <Name>Test</Name>
            <CompatibilityMode>{mode}</CompatibilityMode>
        </Properties>
    </Configuration>
</MetaDataObject>"#
        );
        bsl_metadata::Configuration::from_xml_str(&xml).expect("parse config xml")
    }

    #[test]
    fn append_unavailable_in_older_compatibility_mode() {
        let cfg = config_with_compat("Version8_3_24");
        let config = DiagnosticsConfig::all_enabled();
        let query = "ВЫБРАТЬ 1 КАК Код ПОМЕСТИТЬ ВТ;\n\
                     ВЫБРАТЬ 2 КАК Код ДОБАВИТЬ ВТ";
        let diags: Vec<_> = validate_query_text(&config, Some(&cfg), query)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::QueryTempTableAppendMismatch)
            .collect();
        expect![[r#"
            QueryTempTableAppendMismatch @ 2:19..2:27
              message: Оператор ДОБАВИТЬ во временную таблицу "ВТ" недоступен в текущем режиме совместимости (доступен с версии 8.3.25)
              severity: Blocker"#]]
        .assert_eq(&format_diags(query, &diags));
    }

    #[test]
    fn append_allowed_in_8_3_25_compatibility_mode() {
        let cfg = config_with_compat("Version8_3_25");
        let config = DiagnosticsConfig::all_enabled();
        let query = "ВЫБРАТЬ 1 КАК Код ПОМЕСТИТЬ ВТ;\n\
                     ВЫБРАТЬ 2 КАК Код ДОБАВИТЬ ВТ";
        let diags: Vec<_> = validate_query_text(&config, Some(&cfg), query)
            .into_iter()
            .filter(|d| {
                matches!(
                    d.code,
                    DiagnosticCode::QueryTempTableAppendMismatch | DiagnosticCode::QueryParseError
                )
            })
            .collect();
        assert!(diags.is_empty(), "expected no diagnostics on 8.3.25, got {diags:?}");
    }

    #[test]
    fn append_union_checks_column_types_across_branches() {
        check(
            "SELECT 1 AS X INTO TT;\n\
             SELECT \"a\" AS X ADD TT UNION ALL SELECT \"b\"",
            expect![[r#"
                QueryTempTableAppendMismatch @ 2:8..2:11
                  message: Несоответствие типов при добавлении во временную таблицу "TT" в поле "X": ожидается Число, получен Строка
                  severity: Blocker
                QueryTempTableAppendMismatch @ 2:41..2:44
                  message: Несоответствие типов при добавлении во временную таблицу "TT" в поле "X": ожидается Число, получен Строка
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn append_composite_source_into_narrower_target_reports() {
        check(
            "SELECT 1 AS X INTO TT;\n\
             SELECT 2 AS X INTO Src UNION ALL SELECT \"s\";\n\
             SELECT S.X AS X ADD TT FROM Src AS S",
            expect![[r#"
                QueryTempTableAppendMismatch @ 3:8..3:11
                  message: Несоответствие типов при добавлении во временную таблицу "TT" в поле "X": ожидается Число, получен Число | Строка
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn append_duplicate_target_column_reports() {
        check(
            "SELECT 1 AS X INTO TT;\n\
             SELECT 2 AS X, 3 AS x ADD TT",
            expect![[r#"
                QueryTempTableAppendMismatch @ 2:16..2:22
                  message: Поле "X" указано повторно при добавлении во временную таблицу "TT"
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn append_union_with_multi_source_asterisk_stays_silent() {
        check(
            "SELECT 1 AS P, 2 AS Q, \"s\" AS R INTO TT;\n\
             SELECT 1 AS P, 2 AS Q, \"s\" AS R ADD TT\n\
             UNION ALL\n\
             SELECT * FROM (SELECT 1 AS X) AS A INNER JOIN (SELECT 2 AS Y) AS B ON A.X = B.Y, (SELECT \"s\" AS Z) AS C",
            expect![""],
        );
    }

    #[test]
    fn append_composite_with_different_catalog_ref_reports() {
        check(
            "SELECT CAST(&A AS Catalog.One) AS R INTO TT;\n\
             SELECT CAST(&A AS Catalog.One) AS R INTO Src UNION ALL SELECT CAST(&B AS Catalog.Two);\n\
             SELECT S.R AS R ADD TT FROM Src AS S",
            expect![[r#"
                QueryTempTableAppendMismatch @ 3:8..3:11
                  message: Несоответствие типов при добавлении во временную таблицу "TT" в поле "R": ожидается Справочник.One, получен Справочник.One | Справочник.Two
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn append_string_into_nullable_numeric_column_reports() {
        check(
            "SELECT 1 AS X INTO TT UNION ALL SELECT NULL;\n\
             SELECT \"s\" AS X ADD TT",
            expect![[r#"
                QueryTempTableAppendMismatch @ 2:8..2:11
                  message: Несоответствие типов при добавлении во временную таблицу "TT" в поле "X": ожидается Число | NULL, получен Строка
                  severity: Blocker"#]],
        );
    }
}
