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
    if let sdbl_hir::SdblDiagnostic::GroupingError { kind, range } = diag {
        crate::sdbl_utils::dispatch_simple(
            config,
            DiagnosticCode::QueryGroupingError,
            &sdbl_hir::grouping_error_message(kind),
            *range,
            mapper,
            query_text,
            diagnostics,
        );
    }
}

pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    crate::sdbl_utils::collect_sdbl_via_dispatch(ctx, DiagnosticCode::QueryGroupingError, dispatch)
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
            .filter(|d| d.code == DiagnosticCode::QueryGroupingError)
            .collect();
        expected.assert_eq(&format_diags(query, &diagnostics));
    }

    #[test]
    fn aggregate_in_where_reports_and_suggests_having() {
        check(
            "ВЫБРАТЬ 1 КАК Код, 2 КАК Сумма ПОМЕСТИТЬ ВТ;\n\
             ВЫБРАТЬ Т.Код КАК Код, СУММА(Т.Сумма) КАК Итог\n\
             ИЗ ВТ КАК Т\n\
             ГДЕ СУММА(Т.Сумма) > 0\n\
             СГРУППИРОВАТЬ ПО Т.Код",
            expect![[r#"
                QueryGroupingError @ 4:5..4:19
                  message: Агрегатная функция «СУММА» не допускается в секции ГДЕ: перенесите условие в секцию ИМЕЮЩИЕ
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn aggregate_in_having_ok() {
        check(
            "ВЫБРАТЬ 1 КАК Код, 2 КАК Сумма ПОМЕСТИТЬ ВТ;\n\
             ВЫБРАТЬ Т.Код КАК Код, СУММА(Т.Сумма) КАК Итог\n\
             ИЗ ВТ КАК Т\n\
             СГРУППИРОВАТЬ ПО Т.Код\n\
             ИМЕЮЩИЕ СУММА(Т.Сумма) > 0",
            expect![""],
        );
    }

    #[test]
    fn aggregate_inside_where_subquery_ok() {
        check(
            "ВЫБРАТЬ 1 КАК Код, 2 КАК Сумма ПОМЕСТИТЬ ВТ;\n\
             ВЫБРАТЬ Т.Код КАК Код\n\
             ИЗ ВТ КАК Т\n\
             ГДЕ Т.Сумма В (ВЫБРАТЬ МАКСИМУМ(С.Сумма) ИЗ ВТ КАК С)",
            expect![""],
        );
    }

    #[test]
    fn ungrouped_field_with_aggregate_reports() {
        check(
            "ВЫБРАТЬ 1 КАК Код, 2 КАК Сумма ПОМЕСТИТЬ ВТ;\n\
             ВЫБРАТЬ Т.Код КАК Код, СУММА(Т.Сумма) КАК Итог\n\
             ИЗ ВТ КАК Т",
            expect![[r#"
                QueryGroupingError @ 2:9..2:14
                  message: Поле "Т.Код" не входит в группу СГРУППИРОВАТЬ ПО и не используется в агрегатной функции
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn ungrouped_field_english_reports() {
        check(
            "SELECT 1 AS Code, 2 AS Amount INTO TT;\n\
             SELECT T.Code AS Code, SUM(T.Amount) AS Total\n\
             FROM TT AS T",
            expect![[r#"
                QueryGroupingError @ 2:8..2:14
                  message: Поле "T.Code" не входит в группу СГРУППИРОВАТЬ ПО и не используется в агрегатной функции
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn grouped_field_ok() {
        check(
            "ВЫБРАТЬ 1 КАК Код, 2 КАК Сумма ПОМЕСТИТЬ ВТ;\n\
             ВЫБРАТЬ Т.Код КАК Код, СУММА(Т.Сумма) КАК Итог\n\
             ИЗ ВТ КАК Т\n\
             СГРУППИРОВАТЬ ПО Т.Код",
            expect![""],
        );
    }

    #[test]
    fn grouped_expression_and_constants_and_value_fn_ok() {
        check(
            "ВЫБРАТЬ\n\
                 1 КАК Константа,\n\
                 &Парам КАК Парам,\n\
                 ЗНАЧЕНИЕ(Справочник.Товары.ПустаяСсылка) КАК Пустая,\n\
                 НАЧАЛОПЕРИОДА(Т.Дата, ДЕНЬ) КАК День,\n\
                 СУММА(Т.Сумма) КАК Итог\n\
             ИЗ Документ.Продажи КАК Т\n\
             СГРУППИРОВАТЬ ПО НАЧАЛОПЕРИОДА(Т.Дата, ДЕНЬ)",
            expect![""],
        );
    }

    #[test]
    fn aggregate_in_join_on_reports() {
        check(
            "ВЫБРАТЬ 1 КАК Код, 2 КАК Сумма ПОМЕСТИТЬ ВТ;\n\
             ВЫБРАТЬ Т1.Код КАК Код\n\
             ИЗ ВТ КАК Т1\n\
             ВНУТРЕННЕЕ СОЕДИНЕНИЕ ВТ КАК Т2 ПО СУММА(Т1.Сумма) = Т2.Сумма",
            expect![[r#"
                QueryGroupingError @ 4:36..4:51
                  message: Агрегатная функция «СУММА» не допускается в условии соединения ПО
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn unqualified_group_by_matches_qualified_column_with_join() {
        check(
            "ВЫБРАТЬ 1 КАК Код, 2 КАК Сумма ПОМЕСТИТЬ ВТ;\n\
             ВЫБРАТЬ 6 КАК Код2 ПОМЕСТИТЬ ВТ2;\n\
             ВЫБРАТЬ Т1.Код КАК Код, СУММА(Т1.Сумма) КАК Сумма\n\
             ИЗ ВТ КАК Т1\n\
             ВНУТРЕННЕЕ СОЕДИНЕНИЕ ВТ2 КАК Т2 ПО Т1.Код = Т2.Код2\n\
             СГРУППИРОВАТЬ ПО Код",
            expect![""],
        );
        check(
            "SELECT 1 AS KeyA INTO TA; SELECT 1 AS KeyB INTO TB;\n\
             SELECT KeyA, COUNT(*) AS N\n\
             FROM TA AS A INNER JOIN TB AS B ON A.KeyA = B.KeyB\n\
             GROUP BY A.KeyA",
            expect![""],
        );
    }

    #[test]
    fn function_case_and_period_unit_and_deref_of_grouped_ref_ok() {
        check(
            "ВЫБРАТЬ НАЧАЛОПЕРИОДА(Т.Дата, ДЕНЬ), СУММА(Т.Сумма)\n\
             ИЗ Документ.Продажи КАК Т\n\
             СГРУППИРОВАТЬ ПО началопериода(Т.Дата, ДЕНЬ)",
            expect![""],
        );
        check(
            "ВЫБРАТЬ \"abc\" КАК Наименование, 1 КАК Цена ПОМЕСТИТЬ ВТ;\n\
             ВЫБРАТЬ ЛЕВ(Т.Наименование, 1) КАК П, СУММА(Т.Цена) КАК С\n\
             ИЗ ВТ КАК Т СГРУППИРОВАТЬ ПО лев(Т.Наименование, 1)",
            expect![""],
        );
        check(
            "ВЫБРАТЬ ВЫРАЗИТЬ(&Д КАК ДАТА) КАК Дата ПОМЕСТИТЬ ВТ;\n\
             ВЫБРАТЬ НАЧАЛОПЕРИОДА(Т.Дата, МЕСЯЦ), КОЛИЧЕСТВО(*)\n\
             ИЗ ВТ КАК Т СГРУППИРОВАТЬ ПО Т.Дата",
            expect![""],
        );
        check(
            "ВЫБРАТЬ Т.Ссылка.Наименование, КОЛИЧЕСТВО(*) КАК Всего\n\
             ИЗ Справочник.Номенклатура КАК Т\n\
             СГРУППИРОВАТЬ ПО Т.Ссылка",
            expect![""],
        );
    }

    #[test]
    fn cast_with_different_primitive_target_in_group_by_reports() {
        check(
            "ВЫБРАТЬ 1 КАК Код, 2 КАК Сумма ПОМЕСТИТЬ ВТ;\n\
             ВЫБРАТЬ ВЫРАЗИТЬ(Т.Код КАК СТРОКА(10)) КАК К, СУММА(Т.Сумма) КАК С\n\
             ИЗ ВТ КАК Т\n\
             СГРУППИРОВАТЬ ПО ВЫРАЗИТЬ(Т.Код КАК ЧИСЛО(10))",
            expect![[r#"
                QueryGroupingError @ 2:18..2:23
                  message: Поле "Т.Код" не входит в группу СГРУППИРОВАТЬ ПО и не используется в агрегатной функции
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn correlated_outer_ref_in_subquery_having_ok() {
        check(
            "SELECT 1 AS K, 2 AS Lim INTO TT;\n\
             SELECT A.K FROM TT AS A\n\
             WHERE A.K IN (SELECT B.K FROM TT AS B GROUP BY B.K HAVING SUM(B.Lim) > A.Lim)",
            expect![""],
        );
    }

    #[test]
    fn full_table_name_bilingual_period_unit_and_case_insensitive_cast_ok() {
        check(
            "ВЫБРАТЬ Справочник.Товары.Код, КОЛИЧЕСТВО(*)\n\
             ИЗ Справочник.Товары СГРУППИРОВАТЬ ПО Код",
            expect![""],
        );
        check(
            "ВЫБРАТЬ НАЧАЛОПЕРИОДА(Т.Дата, МЕСЯЦ), КОЛИЧЕСТВО(*)\n\
             ИЗ Документ.Продажи КАК Т\n\
             СГРУППИРОВАТЬ ПО BEGINOFPERIOD(Т.Дата, MONTH)",
            expect![""],
        );
        check(
            "ВЫБРАТЬ ВЫРАЗИТЬ(Т.Объект КАК Справочник.Товары), КОЛИЧЕСТВО(*)\n\
             ИЗ ВТ КАК Т\n\
             СГРУППИРОВАТЬ ПО ВЫРАЗИТЬ(Т.Объект КАК Справочник.товары)",
            expect![""],
        );
    }

    #[test]
    fn date_and_string_literals_in_group_by_are_not_equal() {
        check(
            "SELECT 1 AS X INTO TT;\n\
             SELECT CASE WHEN T.X = 1 THEN '20240101' ELSE NULL END AS D, COUNT(*)\n\
             FROM TT AS T\n\
             GROUP BY CASE WHEN T.X = 1 THEN \"20240101\" ELSE NULL END",
            expect![[r#"
                QueryGroupingError @ 2:18..2:21
                  message: Поле "T.X" не входит в группу СГРУППИРОВАТЬ ПО и не используется в агрегатной функции
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn derived_table_asterisk_reports_ungrouped_columns() {
        check(
            "SELECT D.*, COUNT(*) FROM (SELECT 1 AS X, 2 AS Y) AS D GROUP BY D.X",
            expect![[r#"
                QueryGroupingError @ 1:8..1:11
                  message: Поле "D.Y" не входит в группу СГРУППИРОВАТЬ ПО и не используется в агрегатной функции
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn correlated_unqualified_and_full_path_outer_refs_ok() {
        use bsl_metadata::{Attribute, AttributeType, Configuration, MdoType, MetadataObject};

        check(
            "SELECT 1 AS K, 2 AS Lim INTO TA;\n\
             SELECT 1 AS K, 3 AS Amount INTO TB;\n\
             SELECT A.K FROM TA AS A\n\
             WHERE A.K IN (SELECT B.K FROM TB AS B GROUP BY B.K HAVING SUM(B.Amount) > Lim)",
            expect![""],
        );

        let mut cfg = Configuration::new("Test");
        let mut t = MetadataObject::new(MdoType::Catalog, "Товары");
        t.add_attribute(Attribute {
            name: "Код".into(),
            name_en: None,
            attr_type: AttributeType::String { length: Some(10) },
        });
        t.add_attribute(Attribute {
            name: "Цена".into(),
            name_en: None,
            attr_type: AttributeType::Number { precision: 15, scale: 2 },
        });
        cfg.add_metadata_object(t);
        let query = "ВЫБРАТЬ Код ИЗ Справочник.Товары \
                     ГДЕ Код В (ВЫБРАТЬ В.Код ИЗ Справочник.Товары КАК В \
                     СГРУППИРОВАТЬ ПО В.Код ИМЕЮЩИЕ СУММА(В.Цена) > Справочник.Товары.Цена)";
        let diags: Vec<_> =
            validate_query_text(&DiagnosticsConfig::all_enabled(), Some(&cfg), query)
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::QueryGroupingError)
                .collect();
        assert!(diags.is_empty(), "expected no QueryGroupingError, got {diags:?}");
    }

    #[test]
    fn shadowed_table_is_distinguished_from_explicit_alias_in_group_by() {
        check(
            "SELECT Catalog.Items.Code, COUNT(*) \
             FROM (SELECT 1 AS Code) AS Items LEFT JOIN Catalog.Items ON TRUE \
             GROUP BY Items.Code",
            expect![[r#"
                QueryGroupingError @ 1:8..1:26
                  message: Поле "Catalog.Items.Code" не входит в группу СГРУППИРОВАТЬ ПО и не используется в агрегатной функции
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn nested_bilingual_attribute_in_group_by_ok() {
        use bsl_metadata::{Attribute, AttributeType, Configuration, MdoType, MetadataObject};

        let mut cfg = Configuration::new("Test");
        let mut nom = MetadataObject::new(MdoType::Catalog, "Номенклатура");
        nom.add_attribute(Attribute {
            name: "Код".into(),
            name_en: Some("Code".into()),
            attr_type: AttributeType::String { length: Some(10) },
        });
        cfg.add_metadata_object(nom);
        let mut tov = MetadataObject::new(MdoType::Catalog, "Товары");
        tov.add_attribute(Attribute {
            name: "Номенклатура".into(),
            name_en: Some("Item".into()),
            attr_type: AttributeType::Ref {
                mdo_type: MdoType::Catalog,
                name: "Номенклатура".into(),
            },
        });
        cfg.add_metadata_object(tov);
        let query = "ВЫБРАТЬ Т.Номенклатура.Code ИЗ Справочник.Товары КАК Т \
                     СГРУППИРОВАТЬ ПО Т.Номенклатура.Код";
        let diags: Vec<_> =
            validate_query_text(&DiagnosticsConfig::all_enabled(), Some(&cfg), query)
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::QueryGroupingError)
                .collect();
        assert!(diags.is_empty(), "expected no QueryGroupingError, got {diags:?}");
    }

    #[test]
    fn correlated_unqualified_deref_and_incomplete_outer_stay_silent() {
        check(
            "SELECT 1 AS K, CAST(&P AS Catalog.Items) AS Product INTO TA;\n\
             SELECT 1 AS K, 3 AS Qty INTO TB;\n\
             SELECT A.K FROM TA AS A\n\
             WHERE A.K IN (SELECT B.K FROM TB AS B GROUP BY B.K HAVING SUM(B.Qty) > Product.Price)",
            expect![""],
        );
        check(
            "ВЫБРАТЬ Т.Код ИЗ Справочник.Товары КАК Т\n\
             ГДЕ Т.Код В (ВЫБРАТЬ В.Код ИЗ Справочник.Номенклатура КАК В \
             СГРУППИРОВАТЬ ПО В.Код ИМЕЮЩИЕ СУММА(В.Цена) > Цена)",
            expect![""],
        );
    }

    #[test]
    fn composite_bilingual_group_by_is_order_independent() {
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

        for (first, second) in [("One", "Two"), ("Two", "One")] {
            let query = format!(
                "SELECT CAST(&A AS Catalog.{first}) AS R INTO TT \
                 UNION ALL SELECT CAST(&B AS Catalog.{second}); \
                 SELECT T.R.Code, COUNT(*) FROM TT AS T GROUP BY T.R.Код"
            );
            let diags: Vec<_> =
                validate_query_text(&DiagnosticsConfig::all_enabled(), Some(&cfg), &query)
                    .into_iter()
                    .filter(|d| d.code == DiagnosticCode::QueryGroupingError)
                    .collect();
            assert_eq!(
                diags.len(),
                1,
                "order {first}/{second}: expected 1 QueryGroupingError, got {diags:?}"
            );
        }
    }

    #[test]
    fn wide_composite_attribute_preserves_bilingual_synonyms_in_group_by() {
        use bsl_metadata::{Attribute, AttributeType, Configuration, MdoType, MetadataObject};

        let mut cfg = Configuration::new("Test");
        let mut types = Vec::new();
        for i in 0..17 {
            let name = format!("C{i}");
            let mut obj = MetadataObject::new(MdoType::Catalog, name.clone());
            obj.add_attribute(Attribute {
                name: "Код".into(),
                name_en: Some("Code".into()),
                attr_type: AttributeType::String { length: Some(10) },
            });
            cfg.add_metadata_object(obj);
            types.push(AttributeType::Ref { mdo_type: MdoType::Catalog, name });
        }
        let mut root = MetadataObject::new(MdoType::Catalog, "Root");
        root.add_attribute(Attribute {
            name: "R".into(),
            name_en: None,
            attr_type: AttributeType::Composite { types },
        });
        cfg.add_metadata_object(root);

        let diags: Vec<_> = validate_query_text(
            &DiagnosticsConfig::all_enabled(),
            Some(&cfg),
            "SELECT T.R.Code FROM Catalog.Root AS T GROUP BY T.R.Код",
        )
        .into_iter()
        .filter(|d| d.code == DiagnosticCode::QueryGroupingError)
        .collect();
        assert!(diags.is_empty(), "expected no QueryGroupingError, got {diags:?}");
    }

    #[test]
    fn temp_table_asterisk_reports_ungrouped_columns() {
        check(
            "SELECT 1 AS X, 2 AS Y INTO TT;\n\
             SELECT T.*, COUNT(*) FROM TT AS T GROUP BY T.X",
            expect![[r#"
                QueryGroupingError @ 2:8..2:11
                  message: Поле "T.Y" не входит в группу СГРУППИРОВАТЬ ПО и не используется в агрегатной функции
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn bilingual_value_function_path_matches_in_group_by() {
        check(
            "SELECT CAST(&P AS Catalog.Items) AS R INTO TT;\n\
             SELECT ISNULL(T.R, VALUE(Catalog.Items.EmptyRef)) AS R, COUNT(*)\n\
             FROM TT AS T\n\
             GROUP BY ISNULL(T.R, VALUE(Справочник.Items.ПустаяСсылка))",
            expect![""],
        );
    }

    #[test]
    fn bilingual_primitive_type_function_matches_in_group_by() {
        check(
            "SELECT CASE WHEN VALUETYPE(T.X) = TYPE(NUMBER) THEN 1 ELSE 0 END AS G, COUNT(*)\n\
             FROM (SELECT 1 AS X) AS T\n\
             GROUP BY CASE WHEN VALUETYPE(T.X) = TYPE(ЧИСЛО) THEN 1 ELSE 0 END",
            expect![""],
        );
    }

    #[test]
    fn union_derived_table_with_second_branch_wildcard_preserves_outer_ambiguity() {
        let cfg = bsl_metadata::Configuration::new("Test");
        let query = "SELECT 1 AS Code INTO TT;\n\
                     SELECT A.Code FROM TT AS A INNER JOIN TT AS B ON A.Code = B.Code\n\
                     WHERE A.Code IN (\n\
                         SELECT D.X FROM (SELECT 1 AS X UNION ALL SELECT S.* FROM (SELECT 2 AS X) AS S) AS D\n\
                         WHERE Code = 1\n\
                     )";
        let diags: Vec<_> =
            validate_query_text(&DiagnosticsConfig::all_enabled(), Some(&cfg), query)
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::AmbiguousFieldInQuery)
                .collect();
        assert_eq!(diags.len(), 1, "expected outer AmbiguousFieldInQuery, got {diags:?}");
    }
}
