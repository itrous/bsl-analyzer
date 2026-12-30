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
    parameters: &[
        RuleParameter::boolean("requireTrailingEmptyLine"),
    ],
};

pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let code = DiagnosticCode::DocCommentDescriptionEndsOnDot;

    if ctx.is_disabled_with_metadata(code) {
        return Vec::new();
    }

    let require_trailing_empty =
        ctx.config.get_bool(code, "requireTrailingEmptyLine").unwrap_or(false);

    let module_data = ctx.module_data();
    let mut diagnostics = Vec::new();

    for method_id in module_data.procedures.iter().chain(module_data.functions.iter()) {
        let Some(structure) = ctx.method_doc_structure(*method_id) else {
            continue;
        };

        for desc in &structure.multiline_descriptions {
            if desc.non_empty_lines() < 2 || desc.last_line_ends_with_see_link {
                continue;
            }
            let Some((last_text, last_range)) = desc.last_line() else {
                continue;
            };
            if last_text.chars().last().is_some_and(char::is_alphanumeric) {
                diagnostics.push(Diagnostic {
                    code,
                    message: "Многострочное описание в документирующем комментарии должно заканчиваться точкой"
                        .to_string(),
                    severity: ctx.severity(code),
                    range: last_range,
                    tags: ctx.tags(code),
                    fixes: vec![],
                });
            }
        }

        if require_trailing_empty && structure.line_count > 1 && !structure.ends_with_empty_line {
            diagnostics.push(Diagnostic {
                code,
                message: "Добавьте пустую строку комментария (//) между многострочным описанием и объявлением метода"
                    .to_string(),
                severity: ctx.severity(code),
                range: structure.last_line_range,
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
        config.enabled.push(DiagnosticCode::DocCommentDescriptionEndsOnDot);
        config
    }

    #[test]
    fn disabled_by_default() {
        let code = r#"// Первая строка описания
// вторая строка без точки
Процедура Тест()
КонецПроцедуры"#;
        assert!(
            check_ast_diagnostic_with_config(code, DiagnosticsConfig::default(), check).is_empty()
        );
    }

    #[test]
    fn reports_multiline_descriptions_without_dot_and_skips_single_line_and_examples() {
        let code = r#"// Однострочное описание без точки допустимо
Процедура Однострочное()
КонецПроцедуры

// Первая строка описания
// вторая строка без точки
//
// Параметры:
//  Код - Число - описание параметра
//    на второй строке без точки
//  Имя - Строка - описание с точкой
//    на второй строке.
//
// Пример:
//  Тест(1, "а")
//  без точки в примере
Процедура Многострочное(Код, Имя)
КонецПроцедуры"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        expect![[r#"
            DocCommentDescriptionEndsOnDot @ 6:4..6:27
              message: Многострочное описание в документирующем комментарии должно заканчиваться точкой
              severity: Hint
            DocCommentDescriptionEndsOnDot @ 10:7..10:33
              message: Многострочное описание в документирующем комментарии должно заканчиваться точкой
              severity: Hint"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn skips_multiline_description_ending_with_dot_or_see_link() {
        let code = r#"// Первая строка описания
// вторая строка с точкой.
//
// Параметры:
//  Данные - Структура - описание:
//   * Код - Число - код записи
//     в справочнике.
Процедура Корректное(Данные)
КонецПроцедуры

// Подробности алгоритма:
// См. Модуль.Метод
Процедура СоСсылкой()
КонецПроцедуры"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        assert!(diags.is_empty(), "unexpected diagnostics: {:?}", diags);
    }

    #[test]
    fn checks_optional_trailing_empty_comment_line_separator() {
        let code = r#"// Однострочное описание без пустой строки допустимо
Процедура Однострочное()
КонецПроцедуры

// Первая строка описания
// вторая строка с точкой.
Процедура БезРазделителя()
КонецПроцедуры

// Первая строка описания
// вторая строка с точкой.
//
Процедура СРазделителем()
КонецПроцедуры"#;
        let mut config = enabled_config();
        config.parameters.insert(
            DiagnosticCode::DocCommentDescriptionEndsOnDot,
            serde_json::json!({"requireTrailingEmptyLine": true}),
        );
        let diags = check_ast_diagnostic_with_config(code, config, check);
        expect![[r#"
            DocCommentDescriptionEndsOnDot @ 6:1..6:27
              message: Добавьте пустую строку комментария (//) между многострочным описанием и объявлением метода
              severity: Hint"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn preserves_scalar_description_starting_with_iz() {
        let code = r#"// Параметры:
//  Код - Строка - из JSON
//    или из XML
//  Ссылка - Строка - из СправочникСсылка.Товары
//    для печати
Процедура Тест(Код, Ссылка)
КонецПроцедуры"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        assert_eq!(diags.len(), 2);

        let fixed_coll = r#"// Parameters:
//  Items - FixedCollection - of String
//    values for export
Procedure Test(Items)
EndProcedure"#;
        assert!(check_ast_diagnostic_with_config(fixed_coll, enabled_config(), check).is_empty());
    }

    #[test]
    fn single_word_continuation_does_not_break_description() {
        let code = r#"// Параметры:
//  Код - Строка - код
//  покупателя
Процедура Тест(Код)
КонецПроцедуры"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        assert_eq!(diags.len(), 1);
    }
}
