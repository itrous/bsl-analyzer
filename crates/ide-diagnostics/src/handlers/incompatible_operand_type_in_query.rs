use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsConfig, DiagnosticsContext};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Critical,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 10,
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
    if let sdbl_hir::SdblDiagnostic::LikeOperandNotString { range, .. } = diag {
        crate::sdbl_utils::dispatch_simple(
            config,
            DiagnosticCode::IncompatibleOperandTypeInQuery,
            &diag.message(),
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
        DiagnosticCode::IncompatibleOperandTypeInQuery,
        dispatch,
    )
}

#[cfg(test)]
mod tests {
    use crate::test_utils::check_diagnostics_snapshot_for;
    use crate::{validate_query_text, DiagnosticCode, DiagnosticsConfig};
    use expect_test::expect;

    fn codes(query: &str) -> Vec<DiagnosticCode> {
        validate_query_text(&DiagnosticsConfig::default(), None, query)
            .into_iter()
            .map(|diagnostic| diagnostic.code)
            .filter(|code| {
                matches!(
                    code,
                    DiagnosticCode::IncompatibleOperandTypeInQuery
                        | DiagnosticCode::UnlimitedLengthStringUsageInQuery
                )
            })
            .collect()
    }

    #[test]
    fn number_left_of_like_is_reported_in_a_module() {
        let code = "Процедура Тест()\n    Запрос = Новый Запрос;\n    Запрос.Текст = \"ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Товары КАК Т ГДЕ 1 ПОДОБНО \"\"А%\"\"\";\nКонецПроцедуры";
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::IncompatibleOperandTypeInQuery,
            expect![[r#"
                IncompatibleOperandTypeInQuery @ 3:69..3:70
                  message: Значение слева от ПОДОБНО не может быть строкой (слева Число, шаблон Строка): платформа отклонит запрос с ошибкой «Неверные параметры "ПОДОБНО"»
                  severity: Critical"#]],
        );
    }

    #[test]
    fn each_type_error_of_a_bare_query_text_gets_its_code() {
        for (condition, expected) in [
            ("1 ПОДОБНО \"А%\"", DiagnosticCode::IncompatibleOperandTypeInQuery),
            (
                "ВЫРАЗИТЬ(Т.Имя КАК СТРОКА) = Т.Имя",
                DiagnosticCode::UnlimitedLengthStringUsageInQuery,
            ),
        ] {
            let query = format!("ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Товары КАК Т ГДЕ {condition}");
            assert_eq!(codes(&query), [expected], "{condition}");
        }
        assert_eq!(
            codes("ВЫБРАТЬ МАКСИМУМ(ВЫРАЗИТЬ(Т.Имя КАК СТРОКА)) КАК А ИЗ Справочник.Товары КАК Т"),
            [DiagnosticCode::UnlimitedLengthStringUsageInQuery]
        );
    }

    #[test]
    fn accepted_operands_of_a_bare_query_text_stay_silent() {
        for condition in
            ["Т.Имя ПОДОБНО \"А%\"", "ВЫРАЗИТЬ(ВЫРАЗИТЬ(Т.Имя КАК СТРОКА) КАК СТРОКА(80)) = Т.Имя"]
        {
            let query = format!("ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Товары КАК Т ГДЕ {condition}");
            assert!(codes(&query).is_empty(), "{condition}");
        }
        assert!(codes("ВЫБРАТЬ МАКСИМУМ(1) КАК А ИЗ Справочник.Товары КАК Т").is_empty());
    }
}
