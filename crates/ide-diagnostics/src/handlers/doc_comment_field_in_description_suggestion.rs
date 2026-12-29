use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Info,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 2,
    activated_by_default: false,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Badpractice],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let code = DiagnosticCode::DocCommentFieldInDescriptionSuggestion;

    if ctx.is_disabled_with_metadata(code) {
        return Vec::new();
    }

    let module_data = ctx.module_data();
    let mut diagnostics = Vec::new();

    for method_id in module_data.procedures.iter().chain(module_data.functions.iter()) {
        let Some(structure) = ctx.method_doc_structure(*method_id) else {
            continue;
        };
        for &range in &structure.misplaced_field_lines {
            diagnostics.push(Diagnostic {
                code,
                message: "Строка похожа на описание поля структуры, но попала в текст описания вместо типа"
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
        config.enabled.push(DiagnosticCode::DocCommentFieldInDescriptionSuggestion);
        config
    }

    #[test]
    fn disabled_by_default() {
        let code = r#"// Описание метода.
//  * Код - Число - Код записи.
Процедура Тест()
КонецПроцедуры"#;
        assert!(
            check_ast_diagnostic_with_config(code, DiagnosticsConfig::default(), check).is_empty()
        );
    }

    #[test]
    fn reports_formal_field_in_description_and_ignores_parsed_fields_and_prose() {
        let code = r#"// Описание метода.
//  * Код - Число - Поле в корневом описании.
Процедура ОшибкаВКорне()
КонецПроцедуры

// Возвращает данные с особенностями:
//  * поддерживается кэширование;
//  * Важно - проверить права перед вызовом.
//
// Параметры:
//  Данные - Структура:
//   * Код - Число - Корректное поле внутри Структура.
Процедура Корректное(Данные)
КонецПроцедуры

// Параметры:
//  * СиротскоеПоле - Строка - нет владельца типа.
Процедура ОшибкаВПараметрах()
КонецПроцедуры"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        expect![[r#"
            DocCommentFieldInDescriptionSuggestion @ 2:5..2:46
              message: Строка похожа на описание поля структуры, но попала в текст описания вместо типа
              severity: Hint
            DocCommentFieldInDescriptionSuggestion @ 17:5..17:51
              message: Строка похожа на описание поля структуры, но попала в текст описания вместо типа
              severity: Hint"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn supports_english_field_suggestions() {
        let code = r#"// Method description.
//  * Code - Number - Field placed in root description.
//
// Parameters:
//  Data - Structure:
//   * Code - Number - Properly nested field.
Procedure Test(Data)
EndProcedure"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        expect![[r#"
            DocCommentFieldInDescriptionSuggestion @ 2:5..2:56
              message: Строка похожа на описание поля структуры, но попала в текст описания вместо типа
              severity: Hint"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn keeps_fields_under_inline_return_hyperlink() {
        let code = r#"// Возвращаемое значение: См. Схемы.Создать
//  * Код - Строка
Функция Тест()
    Возврат Новый Структура;
КонецФункции"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        assert!(diags.is_empty(), "unexpected diagnostics: {:?}", diags);
    }
}
