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
    if let sdbl_hir::SdblDiagnostic::ChainedInPredicate { range } = diag {
        crate::sdbl_utils::dispatch_simple(
            config,
            DiagnosticCode::ChainedInPredicateInQuery,
            sdbl_hir::CHAINED_IN_PREDICATE_MESSAGE,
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
        DiagnosticCode::ChainedInPredicateInQuery,
        dispatch,
    )
}

#[cfg(test)]
mod tests {
    use crate::standalone_query::validate_query_text;
    use crate::{DiagnosticCode, DiagnosticsConfig};

    /// The predicates reported in `query`, each by its text.
    fn reported(query: &str) -> Vec<&str> {
        let findings = validate_query_text(&DiagnosticsConfig::all_enabled(), None, query);
        assert!(
            findings.iter().all(|d| d.code != DiagnosticCode::QueryParseError),
            "{query}: the grammar accepts the query"
        );
        findings
            .iter()
            .filter(|d| d.code == DiagnosticCode::ChainedInPredicateInQuery)
            .map(|d| &query[usize::from(d.range.start())..usize::from(d.range.end())])
            .collect()
    }

    fn numbers(condition: &str) -> String {
        format!("ВЫБРАТЬ Т.А КАК А ИЗ (ВЫБРАТЬ 1 КАК А) КАК Т ГДЕ {condition}")
    }

    fn references(condition: &str) -> String {
        format!(
            "ВЫБРАТЬ Т.Ссылка КАК С ИЗ (ВЫБРАТЬ ПЕРВЫЕ 1 Н.Ссылка КАК Ссылка \
             ИЗ Справочник.Номенклатура КАК Н) КАК Т ГДЕ {condition}"
        )
    }

    /// Every condition ends with «Ошибка SDBL» on the platform.
    #[test]
    fn reports_what_the_platform_fails_to_execute() {
        for condition in [
            "Т.А В (1, 2) В (ИСТИНА)",
            "Т.А В (1) В (ИСТИНА)",
            "(Т.А В (1, 2)) В (ИСТИНА)",
            "Т.А В (1, 2) НЕ В (ЛОЖЬ)",
            "Т.А В (ВЫБРАТЬ 1) В (ВЫБРАТЬ ИСТИНА)",
            "Т.А В (1, 2) В (ВЫБРАТЬ ИСТИНА)",
            "Т.А В (ВЫБРАТЬ 1) В (ИСТИНА)",
            "Т.А = 1 В (ИСТИНА) В (ИСТИНА)",
            "Т.А В (1, 2) = ИСТИНА В (ИСТИНА)",
            "(ИСТИНА = (Т.А В (1, 2))) В (ИСТИНА)",
            "Т.А В (1, 2) = ИСТИНА = ИСТИНА В (ИСТИНА)",
            "Т.А В (1, 2) В ИЕРАРХИИ (ЗНАЧЕНИЕ(Справочник.Номенклатура.ПустаяСсылка))",
            "Т.А В (1, 2) НЕ В ИЕРАРХИИ (ЗНАЧЕНИЕ(Справочник.Номенклатура.ПустаяСсылка))",
            "Т.А В (1, 2) МЕЖДУ ЛОЖЬ И ИСТИНА",
            "(Т.А В (1, 2)) МЕЖДУ ЛОЖЬ И ИСТИНА",
            "Т.А В (1, 2) НЕ МЕЖДУ ЛОЖЬ И ИСТИНА",
            "(Т.А В (1, 2)) НЕ МЕЖДУ ЛОЖЬ И ИСТИНА",
            "Т.А = 1 В (ИСТИНА) МЕЖДУ ЛОЖЬ И ИСТИНА",
        ] {
            assert_eq!(reported(&numbers(condition)), [condition], "{condition}");
        }
        assert_eq!(
            reported(&numbers("НЕ (Т.А В (1, 2)) В (ИСТИНА)")),
            ["(Т.А В (1, 2)) В (ИСТИНА)"]
        );
        assert_eq!(reported("ВЫБРАТЬ (1 В (1, 2)) В (ИСТИНА) КАК П"), ["(1 В (1, 2)) В (ИСТИНА)"]);
        assert_eq!(
            reported("ВЫБРАТЬ ВЫБОР КОГДА 1 В (1, 2) В (ИСТИНА) ТОГДА 1 ИНАЧЕ 0 КОНЕЦ КАК П"),
            ["1 В (1, 2) В (ИСТИНА)"]
        );
        assert_eq!(reported("SELECT 1 IN (1, 2) IN (TRUE) AS P"), ["1 IN (1, 2) IN (TRUE)"]);
    }

    /// Every condition runs on the platform.
    #[test]
    fn stays_silent_on_what_the_platform_executes() {
        for condition in [
            "Т.А = 1 В (ИСТИНА)",
            "(Т.А = 1) В (ИСТИНА)",
            "Т.А В (1, 2) = ИСТИНА",
            "Т.А = 1 В (ИСТИНА) = ИСТИНА",
            "Т.А ПОДОБНО \"а%\" В (ИСТИНА)",
            "Т.А В (1, 2) ЕСТЬ NULL",
            "Т.А = 1 В (ИСТИНА) ЕСТЬ NULL",
            "Т.А = 1 МЕЖДУ ЛОЖЬ И ИСТИНА",
            "Т.А В (1, 2) = ИСТИНА МЕЖДУ ЛОЖЬ И ИСТИНА",
            "Т.А В (1, 2) = ИСТИНА НЕ МЕЖДУ ЛОЖЬ И ИСТИНА",
            "Т.А НЕ В (1, 2) В (ИСТИНА)",
            "Т.А НЕ В (1, 2) НЕ В (ИСТИНА)",
            "Т.А НЕ В (1, 2) МЕЖДУ ЛОЖЬ И ИСТИНА",
            "Т.А НЕ В (1, 2) НЕ МЕЖДУ ЛОЖЬ И ИСТИНА",
            "(НЕ (Т.А В (1, 2))) В (ИСТИНА)",
            "(НЕ Т.А В (1, 2)) В (ЛОЖЬ)",
            "(НЕ (НЕ (Т.А В (1, 2)))) В (ИСТИНА)",
            "Т.А В (1, 2) = ЛОЖЬ В (ИСТИНА)",
            "Т.А В (1, 2) = 1 В (ИСТИНА)",
            "Т.А В (1, 2) = NULL В (ИСТИНА)",
        ] {
            assert!(reported(&numbers(condition)).is_empty(), "{condition}");
        }
        assert!(reported(
            "ВЫБРАТЬ Т.А КАК А ИЗ (ВЫБРАТЬ 1 КАК А, ИСТИНА КАК Б) КАК Т \
             ГДЕ Т.А В (1, 2) = Т.Б В (ИСТИНА)"
        )
        .is_empty());
        let empty = "ЗНАЧЕНИЕ(Справочник.Номенклатура.ПустаяСсылка)";
        let any = "ВЫБРАТЬ ПЕРВЫЕ 1 Н.Ссылка ИЗ Справочник.Номенклатура КАК Н";
        for condition in [
            format!("Т.Ссылка В ИЕРАРХИИ ({empty}) В (ИСТИНА, ЛОЖЬ)"),
            format!("(Т.Ссылка В ИЕРАРХИИ ({empty})) В (ИСТИНА, ЛОЖЬ)"),
            format!("Т.Ссылка В ИЕРАРХИИ ({empty}, {empty}) В (ИСТИНА, ЛОЖЬ)"),
            format!("Т.Ссылка В ИЕРАРХИИ ({any}) В (ИСТИНА, ЛОЖЬ)"),
            format!("Т.Ссылка НЕ В ИЕРАРХИИ ({empty}) В (ИСТИНА, ЛОЖЬ)"),
            format!("Т.Ссылка В ИЕРАРХИИ ({empty}) МЕЖДУ ЛОЖЬ И ИСТИНА"),
            format!("Т.Ссылка В ИЕРАРХИИ ({any}) МЕЖДУ ЛОЖЬ И ИСТИНА"),
            format!("Т.Ссылка В ИЕРАРХИИ ({empty}) = ИСТИНА"),
            format!("Т.Ссылка = {empty} В ИЕРАРХИИ ({empty})"),
        ] {
            assert!(reported(&references(&condition)).is_empty(), "{condition}");
        }
    }

    /// Not measured, so not claimed: a condition inside another expression, another comparison
    /// and a list that only holds a condition.
    #[test]
    fn stays_silent_beyond_the_measured_boundaries() {
        for condition in [
            "(Т.А В (1, 2) И Т.А = 1) В (ИСТИНА)",
            "ВЫБОР КОГДА Т.А В (1, 2) ТОГДА 1 ИНАЧЕ 0 КОНЕЦ В (1)",
            "Т.А В (1, 2) <> ИСТИНА В (ИСТИНА)",
            "ИСТИНА В (Т.А В (1, 2))",
            "Т.А В (1, 2) И Т.А В (1)",
        ] {
            assert!(reported(&numbers(condition)).is_empty(), "{condition}");
        }
    }

    #[test]
    fn a_chain_and_a_nested_query_are_reported_once() {
        assert_eq!(
            reported(&numbers("Т.А В (1, 2) В (ИСТИНА) В (ИСТИНА)")),
            ["Т.А В (1, 2) В (ИСТИНА)"]
        );
        assert_eq!(
            reported(&numbers("Т.А В (ВЫБРАТЬ 1 ГДЕ 1 В (1, 2) В (ИСТИНА))")),
            ["1 В (1, 2) В (ИСТИНА)"]
        );
        assert_eq!(
            reported("ВЫБРАТЬ 1 КАК П ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ 2 ГДЕ 1 В (1, 2) В (ИСТИНА)"),
            ["1 В (1, 2) В (ИСТИНА)"]
        );
        assert_eq!(
            reported(
                "SELECT 1 AS K FROM T AS X, U AS Y \
                 INNER JOIN (SELECT 1 AS V WHERE 1 IN (1, 2) IN (TRUE)) AS Z ON TRUE"
            ),
            ["1 IN (1, 2) IN (TRUE)"]
        );
        assert_eq!(
            reported(
                "ВЫБРАТЬ 1 КАК П ИЗ Справочник.Товары КАК Т1, Справочник.Цены КАК Т2 \
                 ВНУТРЕННЕЕ СОЕДИНЕНИЕ Справочник.Склады КАК Т3 \
                 ПО Т3.Ссылка В (ВЫБРАТЬ 1 КАК Х ГДЕ 1 В (1) В (2))"
            ),
            ["1 В (1) В (2)"]
        );
    }

    #[test]
    fn incomplete_parser_recovery_predicate_is_not_reported() {
        for query in [
            "SELECT 1 WHERE 1 IN (1) IN",
            "SELECT 1 WHERE 1 IN (1) IN ()",
            "SELECT 1 WHERE 1 IN (1) BETWEEN TRUE",
            "SELECT 1 WHERE 1 IN (1) IN (&P REFS Catalog.)",
        ] {
            let ds = validate_query_text(&DiagnosticsConfig::all_enabled(), None, query);
            assert!(
                ds.iter().any(|d| d.code == DiagnosticCode::QueryParseError),
                "{query}: expected parse error"
            );
            assert!(
                ds.iter().all(|d| d.code != DiagnosticCode::ChainedInPredicateInQuery),
                "{query}: recovery node must not produce ChainedInPredicateInQuery"
            );
        }
    }

    #[test]
    fn bsl_templates_and_foreign_sql_are_suppressed() {
        for src in [
            r#"Процедура Тест()
    Запрос = Новый Запрос;
    Запрос.Текст = "ВЫБРАТЬ 1 КАК Число ГДЕ 1 В (1, 2) В (ИСТИНА)";
    Запрос.Текст = СтрЗаменить(Запрос.Текст, "В (ИСТИНА)", "= ИСТИНА");
    Запрос.Выполнить();
КонецПроцедуры"#,
            r#"Процедура Тест(Соединение)
    Соединение.Execute("SELECT id FROM orders WHERE (status IN (1, 2)) IN (FALSE)");
КонецПроцедуры"#,
            r#"Процедура Тест(Доп)
    Запрос = Новый Запрос("ВЫБРАТЬ 1 КАК Число ГДЕ 1 В (1, 2) В (ИСТИНА)" + Доп);
    Запрос.Выполнить();
КонецПроцедуры"#,
        ] {
            assert!(
                crate::test_utils::check_diagnostics_for(
                    src,
                    DiagnosticCode::ChainedInPredicateInQuery
                )
                .is_empty(),
                "{src}"
            );
        }

        let attested_en = r#"Procedure Test()
    Query = New Query;
    Query.Text = "SELECT 1 AS A WHERE 1 IN (1, 2) IN (TRUE)";
    Query.Execute();
EndProcedure"#;
        assert_eq!(
            crate::test_utils::check_diagnostics_for(
                attested_en,
                DiagnosticCode::ChainedInPredicateInQuery
            )
            .len(),
            1
        );

        let joined_unmodified = r#"Процедура Тест(Флаг)
    Т = ?(Флаг, "ВЫБРАТЬ ПЕРВЫЕ 1 1 В (1, 2) В (ИСТИНА) КАК П", "ВЫБРАТЬ 0 КАК П");
    З = Новый Запрос(СтрЗаменить(Т, " 1 ", " 2 "));
    З.Выполнить();
КонецПроцедуры"#;
        assert_eq!(
            crate::test_utils::check_diagnostics_for(
                joined_unmodified,
                DiagnosticCode::ChainedInPredicateInQuery
            )
            .len(),
            1
        );
    }

    #[test]
    fn weaving_interceptor_sees_base_module_shadowing_of_str_replace() {
        let mut f = test_fixture::CfeFixtureBuilder::new("");
        f.add_base_module(
            "Caller",
            "Процедура Test() Экспорт\nКонецПроцедуры\n\
             Функция СтрЗаменить(Знач А, Знач Б, Знач В)\n\tВозврат А;\nКонецФункции\n",
        )
        .add_extension("Own", "");
        let src = "&После(\"Test\")\nПроцедура Changed()\n\
             \tТ = СтрЗаменить(\"ВЫБРАТЬ 1 КАК П ГДЕ 1 В (1, 2) В (ИСТИНА)\", \"В (ИСТИНА)\", \"= ИСТИНА\");\n\
             \tЗ = Новый Запрос(Т);\n\
             \tЗ.Выполнить();\n\
             КонецПроцедуры\n";
        let d = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            src,
            f.build(),
            &[],
            DiagnosticsConfig::all_enabled(),
            |_| {},
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        );
        assert_eq!(
            d.iter().filter(|x| x.code == DiagnosticCode::ChainedInPredicateInQuery).count(),
            1
        );
    }

    #[test]
    fn a_query_in_a_module_is_reported_at_its_place() {
        let module = "Процедура Проверить()\n    Запрос = Новый Запрос;\n    Запрос.Текст = \"ВЫБРАТЬ 1 КАК П\n    |ГДЕ 1 В (1, 2) В (ИСТИНА)\";\n    Запрос.Выполнить();\nКонецПроцедуры\n";
        crate::test_utils::check_diagnostics_snapshot_for(
            module,
            DiagnosticCode::ChainedInPredicateInQuery,
            expect_test::expect![[r#"
                ChainedInPredicateInQuery @ 4:10..4:31
                  message: Запрос завершится ошибкой выполнения «Ошибка SDBL»: слева от предиката стоит условие «В (...)». Сравните его результат через «=» или разделите условия
                  severity: Blocker"#]],
        );
    }
}
