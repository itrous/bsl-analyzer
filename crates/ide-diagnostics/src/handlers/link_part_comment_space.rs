use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};
use hir::docs::DocSeeLinkSpan;
use hir::ModItem;
use ide_db::TextRange;
use rustc_hash::FxHashSet;
use stdx::case::CaseExt;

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
    let code = DiagnosticCode::LinkPartCommentSpace;

    if ctx.is_disabled_with_metadata(code) {
        return Vec::new();
    }

    let tree = ctx.item_tree();
    let module_data = ctx.module_data();
    let local_methods: FxHashSet<String> = module_data
        .procedures
        .iter()
        .chain(module_data.functions.iter())
        .filter_map(|id| match tree.item_of(id.local_id) {
            Some(ModItem::Procedure(idx)) => Some(tree.procedure(*idx).name.as_str().fold_lower()),
            Some(ModItem::Function(idx)) => Some(tree.function(*idx).name.as_str().fold_lower()),
            _ => None,
        })
        .collect();

    let mut diagnostics = Vec::new();

    for method_id in module_data.procedures.iter().chain(module_data.functions.iter()) {
        let Some(structure) = ctx.method_doc_structure(*method_id) else {
            continue;
        };
        for link in &structure.see_links {
            if !link.has_space_after_marker && is_recognizable_link(link, &local_methods) {
                let range = TextRange::new(link.marker_range.start(), link.target_range.end());
                diagnostics.push(Diagnostic {
                    code,
                    message:
                        "Добавьте пробел после «См.» перед ссылкой в документирующем комментарии"
                            .to_string(),
                    severity: ctx.severity(code),
                    range,
                    tags: ctx.tags(code),
                    fixes: vec![],
                });
            }
        }
    }

    diagnostics
}

fn is_recognizable_link(link: &DocSeeLinkSpan, local_methods: &FxHashSet<String>) -> bool {
    link.is_url
        || link.followed_by_parens
        || link.target.contains('.')
        || local_methods.contains(&link.target.fold_lower())
}

#[cfg(test)]
mod tests {
    use super::check;
    use crate::test_utils::{check_ast_diagnostic_with_config, format_diags};
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use expect_test::expect;

    fn enabled_config() -> DiagnosticsConfig {
        let mut config = DiagnosticsConfig::default();
        config.enabled.push(DiagnosticCode::LinkPartCommentSpace);
        config
    }

    #[test]
    fn disabled_by_default() {
        let code = r#"// См.Схемы.Создать
Процедура Тест()
КонецПроцедуры"#;
        assert!(
            check_ast_diagnostic_with_config(code, DiagnosticsConfig::default(), check).is_empty()
        );
    }

    #[test]
    fn reports_missing_space_and_allows_space_tab_and_examples() {
        let code = r#"// См.Схемы.Создать
Процедура БезПробела()
КонецПроцедуры

// См. Схемы.Создать
Процедура СПробелом()
КонецПроцедуры

// См.	Схемы.Создать
Процедура СТэбом()
КонецПроцедуры

// Параметры:
//  Данные - см.Схемы.Создать
//
// Пример:
//  // См.Схемы.Создать
Процедура ВПараметре(Данные)
КонецПроцедуры

// См.БезПробела
Процедура СсылкаНаЛокальный()
КонецПроцедуры"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        expect![[r#"
            LinkPartCommentSpace @ 1:4..1:20
              message: Добавьте пробел после «См.» перед ссылкой в документирующем комментарии
              severity: Hint
            LinkPartCommentSpace @ 14:14..14:30
              message: Добавьте пробел после «См.» перед ссылкой в документирующем комментарии
              severity: Hint
            LinkPartCommentSpace @ 21:4..21:17
              message: Добавьте пробел после «См.» перед ссылкой в документирующем комментарии
              severity: Hint"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn supports_english_identifiers_after_see_marker() {
        let code = r#"// См.Schemas.Create
Procedure MissingSpace()
EndProcedure

// See Schemas.Create
Procedure ValidSpace()
EndProcedure"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        expect![[r#"
            LinkPartCommentSpace @ 1:4..1:21
              message: Добавьте пробел после «См.» перед ссылкой в документирующем комментарии
              severity: Hint"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn excludes_examples_under_hyperlink_and_quoted_map_keys() {
        let code = r#"// См. Схемы.Создать
// Пример:
//  // См.Схемы.Создать
//  // См.Схемы.DeprecatedMethod
Процедура Тест()
КонецПроцедуры

// См. Схемы.Создать
// Параметры:
//  Данные - Соответствие:
//   * "См.Схемы.Код" - Строка
Процедура ГиперссылкаСКлючом(Данные)
КонецПроцедуры

// Параметры:
//  Данные - Соответствие:
//   * "См.Схемы.Создать" - Строка
Процедура Проба(Данные)
КонецПроцедуры"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        assert!(diags.is_empty(), "unexpected diagnostics: {:?}", diags);
    }

    #[test]
    fn still_reports_missing_space_after_malformed_map_entry() {
        let code = r#"// Параметры:
//  Данные - Соответствие:
//   * "Ключ" -Строка - См.Схемы.Создать
Процедура Тест(Данные)
КонецПроцедуры"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        assert_eq!(diags.len(), 1);
    }

    #[test]
    fn keeps_examples_open_on_deprecated_code_and_skips_quoted_keys_everywhere() {
        let example_code = r#"// Пример:
//  Deprecated();
//  Deprecated(
//      "См.Схемы.Создать");
//  Deprecated = Истина;
//  Deprecated.Метод();
//  Deprecated. Метод();
//  // См.Схемы.Создать
Процедура Тест()
КонецПроцедуры"#;
        assert!(check_ast_diagnostic_with_config(example_code, enabled_config(), check).is_empty());

        let root_key = r#"// * "См.Схемы.Код" - Строка
Процедура Тест()
КонецПроцедуры"#;
        assert!(check_ast_diagnostic_with_config(root_key, enabled_config(), check).is_empty());

        let deprecated_key_param = r#"// Параметры:
//  Данные - Соответствие:
//   * "См.Схемы.DeprecatedMethod" - Строка - См.Схемы.Создать
Процедура Тест(Данные)
КонецПроцедуры"#;
        let diags = check_ast_diagnostic_with_config(deprecated_key_param, enabled_config(), check);
        assert_eq!(diags.len(), 1);
        assert_eq!(
            &deprecated_key_param
                [usize::from(diags[0].range.start())..usize::from(diags[0].range.end())],
            "См.Схемы.Создать"
        );

        let deprecated_section_key = r#"// Устарела.
// * "См.Схемы.Код" - Строка - См.Схемы.Создать
Процедура Тест()
КонецПроцедуры"#;
        let diags =
            check_ast_diagnostic_with_config(deprecated_section_key, enabled_config(), check);
        assert_eq!(diags.len(), 1);
        assert_eq!(
            &deprecated_section_key
                [usize::from(diags[0].range.start())..usize::from(diags[0].range.end())],
            "См.Схемы.Создать"
        );
    }
}
