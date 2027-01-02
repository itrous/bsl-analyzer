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
    if let sdbl_hir::SdblDiagnostic::TypeMismatch { range, .. } = diag {
        crate::sdbl_utils::dispatch_simple(
            config,
            DiagnosticCode::QueryTypeMismatch,
            &diag.message(),
            *range,
            mapper,
            query_text,
            diagnostics,
        );
    }
}

pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    crate::sdbl_utils::collect_sdbl_via_dispatch(ctx, DiagnosticCode::QueryTypeMismatch, dispatch)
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
            .filter(|d| d.code == DiagnosticCode::QueryTypeMismatch)
            .collect();
        expected.assert_eq(&format_diags(query, &diagnostics));
    }

    #[test]
    fn number_on_lhs_of_like_reports() {
        check(
            "ВЫБРАТЬ ПЕРВЫЕ 1\n\
                 Товары.Ссылка КАК Товар\n\
             ИЗ\n\
                 Справочник.Номенклатура КАК Товары\n\
             ГДЕ\n\
                 1 ПОДОБНО \"А%\"",
            expect![[r#"
                QueryTypeMismatch @ 6:1..6:2
                  message: Несоответствие типов в левом операнде операции ПОДОБНО: ожидается Строка, получен Число
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn string_and_unknown_on_lhs_of_like_ok() {
        check(
            "ВЫБРАТЬ ПЕРВЫЕ 1\n\
                 Товары.Ссылка КАК Товар\n\
             ИЗ\n\
                 Справочник.Номенклатура КАК Товары\n\
             ГДЕ\n\
                 Товары.Наименование ПОДОБНО \"А%\"\n\
                 И &Парам ПОДОБНО \"Б%\"\n\
                 И (\"А\" + \"Б\") ПОДОБНО \"А%\"",
            expect![""],
        );
    }

    #[test]
    fn numeric_field_in_where_reports_non_boolean() {
        check(
            "ВЫБРАТЬ 1 КАК Код, 2 КАК Сумма ПОМЕСТИТЬ ВТ;\n\
             ВЫБРАТЬ Т.Код КАК Код\n\
             ИЗ ВТ КАК Т\n\
             ГДЕ Т.Сумма",
            expect![[r#"
                QueryTypeMismatch @ 4:5..4:12
                  message: Несоответствие типов в условии ГДЕ: ожидается Булево, получен Число
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn comparison_in_where_ok() {
        check(
            "ВЫБРАТЬ 1 КАК Код, 2 КАК Сумма ПОМЕСТИТЬ ВТ;\n\
             ВЫБРАТЬ Т.Код КАК Код\n\
             ИЗ ВТ КАК Т\n\
             ГДЕ Т.Сумма > 0",
            expect![""],
        );
    }

    #[test]
    fn unknown_parameter_in_where_stays_silent() {
        check(
            "ВЫБРАТЬ 1 КАК Код\n\
             ИЗ Справочник.Товары КАК Т\n\
             ГДЕ &Условие И Т.Флаг",
            expect![""],
        );
    }

    #[test]
    fn incompatible_comparison_types_reports() {
        check(
            "SELECT 1 AS Code INTO TT;\n\
             SELECT T.Code AS Code FROM TT AS T\n\
             WHERE T.Code = \"abc\"",
            expect![[r#"
                QueryTypeMismatch @ 3:16..3:21
                  message: Несоответствие типов в операции сравнения «=»: ожидается Число, получен Строка
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn sum_of_string_reports() {
        check(
            "ВЫБРАТЬ СУММА(\"текст\") КАК Сумма",
            expect![[r#"
                QueryTypeMismatch @ 1:15..1:22
                  message: Несоответствие типов в аргументе функции СУММА: ожидается Число, получен Строка
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn union_composite_column_stays_silent_for_both_branch_types() {
        check(
            "ВЫБРАТЬ \"А\" КАК Значение ПОМЕСТИТЬ ВТ\n\
             ОБЪЕДИНИТЬ ВСЕ\n\
             ВЫБРАТЬ 1;\n\
             ВЫБРАТЬ Т.Значение КАК З ИЗ ВТ КАК Т ГДЕ Т.Значение = 1",
            expect![""],
        );
    }

    #[test]
    fn date_literal_comparison_ok() {
        check(
            "SELECT CAST(&D AS DATE) AS D INTO TT;\n\
             SELECT T.D FROM TT AS T WHERE T.D >= '20240101'",
            expect![""],
        );
    }

    #[test]
    fn unresolved_nested_member_does_not_inherit_first_hop_ref_type() {
        check(
            "ВЫБРАТЬ ВЫРАЗИТЬ(&Товар КАК Справочник.Номенклатура) КАК Товар ПОМЕСТИТЬ ВТ;\n\
             ВЫБРАТЬ Т.Товар ИЗ ВТ КАК Т ГДЕ Т.Товар.Наименование ПОДОБНО \"А%\"",
            expect![""],
        );
    }

    #[test]
    fn union_temp_table_with_asterisk_expansion_ok() {
        check(
            "SELECT 1 AS A, 2 AS B, 3 AS C INTO TT\n\
             UNION ALL\n\
             SELECT S.*, 3 FROM (SELECT 1 AS A, \"x\" AS B) AS S;\n\
             SELECT T.B FROM TT AS T WHERE T.B = \"x\"",
            expect![""],
        );
    }

    #[test]
    fn union_derived_table_merges_branch_types() {
        check(
            "SELECT T.X FROM (SELECT \"A\" AS X UNION ALL SELECT 1) AS T WHERE T.X = 1",
            expect![""],
        );
    }

    #[test]
    fn chained_union_temp_tables_keep_flat_composite_type() {
        let mut q = String::from("SELECT 1 AS X INTO T0; SELECT \"s\" AS X INTO T1;");
        for i in 2..=12 {
            q += &format!(
                "SELECT A.X AS X INTO T{i} FROM T{} AS A UNION ALL SELECT B.X FROM T{} AS B;",
                i - 1,
                i - 2
            );
        }
        q += "SELECT Z.X FROM T12 AS Z";
        let package = sdbl_hir::lower_sdbl_to_hir_with_resolver(&parser::parse_sdbl(&q), None);
        fn leaves(t: &sdbl_hir::SdblType) -> usize {
            match t {
                sdbl_hir::SdblType::Composite { types } => types.iter().map(leaves).sum(),
                _ => 1,
            }
        }
        assert_eq!(leaves(&package.queries().last().unwrap().hir.select.fields[0].ty), 2);
    }

    #[test]
    fn composite_reference_merges_conflicting_attribute_types() {
        use bsl_metadata::{Attribute, AttributeType, Configuration, MdoType, MetadataObject};

        let mut cfg = Configuration::new("Test");
        for (name, attr_type) in [
            ("One", AttributeType::Number { precision: 9, scale: 0 }),
            ("Two", AttributeType::String { length: Some(20) }),
        ] {
            let mut obj = MetadataObject::new(MdoType::Catalog, name);
            obj.add_attribute(Attribute { name: "V".into(), name_en: None, attr_type });
            cfg.add_metadata_object(obj);
        }
        let query = "SELECT CAST(&A AS Catalog.One) AS R INTO TT \
                     UNION ALL SELECT CAST(&B AS Catalog.Two); \
                     SELECT T.R.V FROM TT AS T WHERE T.R.V = \"s\"";
        let diags: Vec<_> =
            validate_query_text(&DiagnosticsConfig::all_enabled(), Some(&cfg), query)
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::QueryTypeMismatch)
                .collect();
        assert!(diags.is_empty(), "expected no QueryTypeMismatch, got {diags:?}");
    }

    #[test]
    fn chained_aggregate_union_temp_tables_stay_flat() {
        let mut q =
            String::from("SELECT 1 AS X INTO T0; SELECT SUM(A.X) AS X INTO T1 FROM T0 AS A;");
        for i in 2..=12 {
            q += &format!(
                "SELECT SUM(A.X) AS X INTO T{i} FROM T{} AS A UNION ALL SELECT SUM(B.X) FROM T{} AS B;",
                i - 1,
                i - 2
            );
        }
        q += "SELECT Z.X FROM T12 AS Z";
        let package = sdbl_hir::lower_sdbl_to_hir_with_resolver(&parser::parse_sdbl(&q), None);
        fn leaves(t: &sdbl_hir::SdblType) -> usize {
            match t.unwrap_aggregate() {
                sdbl_hir::SdblType::Composite { types } => types.iter().map(leaves).sum(),
                _ => 1,
            }
        }
        assert_eq!(leaves(&package.queries().last().unwrap().hir.select.fields[0].ty), 1);
    }

    #[test]
    fn repeated_derived_asterisks_in_union_into_do_not_blow_up() {
        let mut s = "SELECT 1 AS X".to_string();
        for _ in 0..10 {
            s = format!("SELECT {} FROM ({s}) AS D", ["D.*"; 6].join(", "));
        }
        let q = format!("SELECT 1 AS X INTO TT UNION ALL {s}");
        let package = sdbl_hir::lower_sdbl_to_hir_with_resolver(&parser::parse_sdbl(&q), None);
        assert!(package.all_diagnostics().any(|d| matches!(
            d,
            sdbl_hir::SdblDiagnostic::UnionFieldCountMismatch { actual: 60_466_176, .. }
        )));
    }

    #[test]
    fn deep_nested_path_does_not_report_false_ambiguity() {
        let query = "SELECT T.Parent.Parent.Parent.Parent.Parent.Parent.Parent.Parent.Parent.Parent.Code FROM Catalog.Items AS T";
        let diags: Vec<_> = validate_query_text(&DiagnosticsConfig::all_enabled(), None, query)
            .into_iter()
            .filter(|d| {
                matches!(
                    d.code,
                    DiagnosticCode::AmbiguousFieldInQuery | DiagnosticCode::QueryTypeMismatch
                )
            })
            .collect();
        assert!(diags.is_empty(), "expected no false ambiguity/type error, got {diags:?}");
    }

    #[test]
    fn characteristic_value_attribute_stays_silent_in_comparison() {
        use bsl_metadata::{Attribute, AttributeType, Configuration, MdoType, MetadataObject};

        let mut cfg = Configuration::new("Test");
        let mut obj = MetadataObject::new(MdoType::Catalog, "Items");
        obj.add_attribute(Attribute {
            name: "V".into(),
            name_en: None,
            attr_type: AttributeType::CharacteristicValue { name: "Props".into() },
        });
        cfg.add_metadata_object(obj);
        let diags = validate_query_text(
            &DiagnosticsConfig::all_enabled(),
            Some(&cfg),
            "SELECT A.V FROM Catalog.Items AS A WHERE A.V = \"s\"",
        );
        assert!(
            !diags.iter().any(|d| d.code == DiagnosticCode::QueryTypeMismatch),
            "CharacteristicValue should not report QueryTypeMismatch: {diags:?}"
        );
    }

    #[test]
    fn composite_reference_merges_bilingual_synonym_attribute_types() {
        use bsl_metadata::{Attribute, AttributeType, Configuration, MdoType, MetadataObject};

        let mut cfg = Configuration::new("Test");
        let mut one = MetadataObject::new(MdoType::Catalog, "One");
        one.add_attribute(Attribute {
            name: "Код".into(),
            name_en: Some("Code".into()),
            attr_type: AttributeType::Number { precision: 9, scale: 0 },
        });
        cfg.add_metadata_object(one);
        let mut two = MetadataObject::new(MdoType::Catalog, "Two");
        two.add_attribute(Attribute {
            name: "Code".into(),
            name_en: None,
            attr_type: AttributeType::String { length: Some(20) },
        });
        cfg.add_metadata_object(two);
        let query = "SELECT CAST(&A AS Catalog.One) AS R INTO TT \
                     UNION ALL SELECT CAST(&B AS Catalog.Two); \
                     SELECT T.R.Code FROM TT AS T WHERE T.R.Code = \"s\"";
        let diags: Vec<_> =
            validate_query_text(&DiagnosticsConfig::all_enabled(), Some(&cfg), query)
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::QueryTypeMismatch)
                .collect();
        assert!(diags.is_empty(), "expected no QueryTypeMismatch, got {diags:?}");
    }

    #[test]
    fn union_dedups_case_variant_refs_and_preserves_unlimited_string() {
        use bsl_metadata::{Configuration, MdoType, MetadataObject};

        let same_ref_query = "SELECT CAST(&A AS Catalog.Items) AS R INTO TT \
                              UNION ALL SELECT CAST(&B AS Catalog.items); \
                              SELECT T.R.Code FROM TT AS T";
        let pkg =
            sdbl_hir::lower_sdbl_to_hir_with_resolver(&parser::parse_sdbl(same_ref_query), None);
        let tt_source = &pkg.queries()[2].hir.from[0];
        let tt_field =
            tt_source.metadata.as_ref().and_then(|m| m.find_field("R")).expect("R field on TT");
        assert!(
            matches!(&tt_field.ty, sdbl_hir::SdblType::Ref(_)),
            "case-variant refs must stay a single Ref, got {:?}",
            tt_field.ty
        );

        let mut cfg = Configuration::new("Test");
        cfg.add_metadata_object(MetadataObject::new(MdoType::Catalog, "Items"));
        cfg.add_metadata_object(MetadataObject::new(MdoType::Catalog, "Other"));
        let same_with_meta =
            validate_query_text(&DiagnosticsConfig::all_enabled(), Some(&cfg), same_ref_query);
        assert!(
            !same_with_meta.iter().any(|d| d.code == DiagnosticCode::QueryNestedFieldsByDot),
            "case-variant refs must not trigger QueryNestedFieldsByDot: {same_with_meta:?}"
        );
        let diff_with_meta = validate_query_text(
            &DiagnosticsConfig::all_enabled(),
            Some(&cfg),
            "SELECT CAST(&A AS Catalog.Items) AS R INTO TT \
             UNION ALL SELECT CAST(&B AS Catalog.Other); \
             SELECT T.R.Code FROM TT AS T",
        );
        assert!(
            diff_with_meta.iter().any(|d| d.code == DiagnosticCode::QueryNestedFieldsByDot),
            "distinct refs with metadata must trigger QueryNestedFieldsByDot: {diff_with_meta:?}"
        );

        let unlimited = validate_query_text(
            &DiagnosticsConfig::all_enabled(),
            None,
            "SELECT CAST(&A AS STRING) AS X INTO TT \
             UNION ALL SELECT CAST(&B AS STRING(10)); \
             SELECT T.X FROM TT AS T WHERE T.X = \"a\"",
        );
        assert!(
            unlimited.iter().any(|d| d.code == DiagnosticCode::UnlimitedLengthStringUsageInQuery),
            "UNION with unlimited string must keep UnlimitedLengthStringUsageInQuery: {unlimited:?}"
        );

        let no_meta_nested = validate_query_text(
            &DiagnosticsConfig::all_enabled(),
            None,
            "SELECT CAST(&A AS Catalog.One) AS R INTO TT \
             UNION ALL SELECT CAST(&B AS Catalog.Two); \
             SELECT T.R.Code FROM TT AS T",
        );
        assert!(
            !no_meta_nested.iter().any(|d| d.code == DiagnosticCode::QueryNestedFieldsByDot),
            "QueryNestedFieldsByDot must stay silent without resolver: {no_meta_nested:?}"
        );
    }

    #[test]
    fn incomplete_inner_source_does_not_inherit_outer_column_type() {
        check(
            "SELECT 1 AS Code INTO TT;\n\
             SELECT A.Code FROM TT AS A\n\
             WHERE A.Code IN (SELECT 1 FROM (SELECT D.* FROM (SELECT \"abc\" AS Code) AS D) AS B WHERE Code LIKE \"A%\")",
            expect![""],
        );
    }

    #[test]
    fn closed_derived_table_still_sees_outer_column_type() {
        check(
            "SELECT 1 AS Code INTO TT;\n\
             SELECT A.Code FROM TT AS A\n\
             WHERE A.Code IN (SELECT 1 FROM (SELECT 1 AS X) AS B WHERE Code LIKE \"A%\")",
            expect![[r#"
                QueryTypeMismatch @ 3:59..3:63
                  message: Несоответствие типов в левом операнде операции ПОДОБНО: ожидается Строка, получен Число
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn nullable_numeric_union_column_still_fails_like() {
        check(
            "SELECT 1 AS X INTO TT UNION ALL SELECT NULL;\n\
             SELECT T.X FROM TT AS T WHERE T.X LIKE \"a%\"",
            expect![[r#"
                QueryTypeMismatch @ 2:31..2:34
                  message: Несоответствие типов в левом операнде операции ПОДОБНО: ожидается Строка, получен Число | NULL
                  severity: Blocker"#]],
        );
    }
}
