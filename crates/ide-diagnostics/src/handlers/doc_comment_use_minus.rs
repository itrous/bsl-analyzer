use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Info,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 1,
    activated_by_default: false,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Badpractice],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let code = DiagnosticCode::DocCommentUseMinus;

    if ctx.is_disabled_with_metadata(code) {
        return Vec::new();
    }

    let module_data = ctx.module_data();
    let mut diagnostics = Vec::new();

    for method_id in module_data.procedures.iter().chain(module_data.functions.iter()) {
        let Some(structure) = ctx.method_doc_structure(*method_id) else {
            continue;
        };
        for &range in &structure.forbidden_dashes {
            diagnostics.push(Diagnostic {
                code,
                message: "Используйте дефис (-) вместо тире в документирующем комментарии"
                    .to_string(),
                severity: ctx.severity(code),
                range,
                tags: ctx.tags(code),
                fixes: vec![],
            });
        }
    }

    diagnostics
}

#[cfg(test)]
mod tests {
    use super::check;
    use crate::test_utils::{check_ast_diagnostic_with_config, format_diags};
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use expect_test::expect;

    fn enabled_config() -> DiagnosticsConfig {
        let mut config = DiagnosticsConfig::default();
        config.enabled.push(DiagnosticCode::DocCommentUseMinus);
        config
    }

    #[test]
    fn disabled_by_default() {
        let code = r#"// Параметры:
//  Данные - Структура:
//   * Код — Число - Код.
Процедура Тест(Данные)
КонецПроцедуры"#;
        let diags = check_ast_diagnostic_with_config(code, DiagnosticsConfig::default(), check);
        assert!(diags.is_empty());
    }

    #[test]
    fn reports_forbidden_dash_in_field_and_parameter_descriptions() {
        let code = r#"// Описание — обычное тире в корневом описании допустимо.
//
// Параметры:
//  Данные - Структура:
//   * Код — Число - Код.
//   * Имя - Строка - описание — пояснение.
//  Флаг – Булево - флаг.
Процедура Тест(Данные, Флаг)
КонецПроцедуры"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        expect![[r#"
            DocCommentUseMinus @ 5:12..5:13
              message: Используйте дефис (-) вместо тире в документирующем комментарии
              severity: Hint
            DocCommentUseMinus @ 6:32..6:33
              message: Используйте дефис (-) вместо тире в документирующем комментарии
              severity: Hint
            DocCommentUseMinus @ 7:10..7:11
              message: Используйте дефис (-) вместо тире в документирующем комментарии
              severity: Hint"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn stops_after_first_non_text_part_and_excludes_examples() {
        let code = r#"// Описание — тире в корне допустимо.
//
// Параметры:
//  Данные - Строка - см. Схемы.Создать — тире после ссылки не отмечается.
//
// Возвращаемое значение:
//  Число - результат.
//
// Пример:
//  // Код — Число - в примере не проверяется.
Функция Тест(Данные)
    Возврат 1;
КонецФункции"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        assert!(diags.is_empty(), "unexpected diagnostics: {:?}", diags);
    }

    #[test]
    fn supports_english_sections_and_valid_ascii_hyphen() {
        let code = r#"// Root description — em-dash is allowed here.
//
// Parameters:
//  Data - Structure:
//   * Code - Number - Code.
//   * Name — String - Name.
//
// Returns:
//  Number — Result.
Function Test(Data)
    Return 1;
EndFunction"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        expect![[r#"
            DocCommentUseMinus @ 6:13..6:14
              message: Используйте дефис (-) вместо тире в документирующем комментарии
              severity: Hint
            DocCommentUseMinus @ 9:12..9:13
              message: Используйте дефис (-) вместо тире в документирующем комментарии
              severity: Hint"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn reports_trailing_forbidden_dash_before_wrapped_description() {
        let code = "// Параметры:\n//  Код - Число — \n//    код записи.\nПроцедура Тест(Код)\nКонецПроцедуры";
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        expect![[r#"
            DocCommentUseMinus @ 2:17..2:18
              message: Используйте дефис (-) вместо тире в документирующем комментарии
              severity: Hint"#]]
        .assert_eq(&format_diags(code, &diags));
    }
}
