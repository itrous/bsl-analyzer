use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};
use hir::docs::split_leading_param_candidate;
use hir::ModItem;
use rustc_hash::FxHashSet;
use stdx::case::CaseExt;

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
    let code = DiagnosticCode::DocCommentParameterInDescriptionSuggestion;

    if ctx.is_disabled_with_metadata(code) {
        return Vec::new();
    }

    let tree = ctx.item_tree();
    let module_data = ctx.module_data();
    let mut diagnostics = Vec::new();

    for method_id in module_data.procedures.iter().chain(module_data.functions.iter()) {
        let params = match tree.item_of(method_id.local_id) {
            Some(ModItem::Procedure(idx)) => &tree.procedure(*idx).params,
            Some(ModItem::Function(idx)) => &tree.function(*idx).params,
            _ => continue,
        };
        if params.is_empty() {
            continue;
        }

        let Some(structure) = ctx.method_doc_structure(*method_id) else {
            continue;
        };
        if structure.is_hyperlink || structure.has_parameters_section {
            continue;
        }

        let param_names: FxHashSet<String> =
            params.iter().map(|p| p.name.as_str().fold_lower()).collect();

        // Skip the first non-empty line of root description (first sentence).
        for (line_text, range) in structure.root_description.lines.iter().skip(1) {
            let Some(candidate) = split_leading_param_candidate(line_text) else {
                continue;
            };
            if param_names.contains(&candidate.fold_lower()) {
                diagnostics.push(Diagnostic {
                    code,
                    message: format!(
                        "Похоже, описание параметра \"{candidate}\" попало в общее описание; добавьте секцию «Параметры:»"
                    ),
                    severity: ctx.severity(code),
                    range: *range,
                    tags: ctx.tags(code),
                    fixes: vec![],
                });
            }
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
        config.enabled.push(DiagnosticCode::DocCommentParameterInDescriptionSuggestion);
        config
    }

    #[test]
    fn disabled_by_default() {
        let code = r#"// Выполняет обработку.
//  Код - Число - Код записи.
Процедура Обработать(Код)
КонецПроцедуры"#;
        assert!(
            check_ast_diagnostic_with_config(code, DiagnosticsConfig::default(), check).is_empty()
        );
    }

    #[test]
    fn reports_formal_parameter_on_second_line_when_parameters_section_absent() {
        let code = r#"// Выполняет обработку.
//  Код - Число - Код записи.
//  НеПараметр - Строка - Неизвестное имя игнорируется.
Процедура Обработать(код)
КонецПроцедуры

// Код - обрабатывает запись на первой строке.
Процедура ПерваяСтрока(Код)
КонецПроцедуры

// Выполняет обработку.
//  Код - Число - секция Параметры уже есть.
// Параметры:
//  Код - Число - Код записи.
Процедура ССекцией(Код)
КонецПроцедуры"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        expect![[r#"
            DocCommentParameterInDescriptionSuggestion @ 2:5..2:30
              message: Похоже, описание параметра "Код" попало в общее описание; добавьте секцию «Параметры:»
              severity: Hint"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn supports_english_parameters_suggestion() {
        let code = r#"// Processes a record.
//  Code - Number - Record code.
Procedure Process(Code)
EndProcedure

// Processes a record.
// Parameters:
//  Code - Number - Record code.
Procedure ProcessWithSection(Code)
EndProcedure"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        expect![[r#"
            DocCommentParameterInDescriptionSuggestion @ 2:5..2:33
              message: Похоже, описание параметра "Code" попало в общее описание; добавьте секцию «Параметры:»
              severity: Hint"#]]
        .assert_eq(&format_diags(code, &diags));
    }
}
