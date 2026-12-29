use crate::define_metadata;
use crate::metadata::*;
use crate::{BodyContext, Diagnostic, DiagnosticCode};
use hir::{Expr, ExprId, IdConversion, LocalRange, Name, StaticStringValue};
use stdx::case::CaseExt;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Minor,
    scope: DiagnosticScope::All,
    modules: &[],
    minutes_to_fix: 10,
    activated_by_default: false,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Brainoverload],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
    parameters: &[
        RuleParameter::non_negative("maxKeysCount"),
    ],
};

const DEFAULT_MAX_KEYS_COUNT: i64 = 3;

pub fn check_body(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    let code = DiagnosticCode::NumberOfKeysInStructureConstructor;

    if ctx.is_disabled_with_metadata(code) {
        return;
    }

    let max_keys_count =
        ctx.config.get_int(code, "maxKeysCount").unwrap_or(DEFAULT_MAX_KEYS_COUNT) as usize;

    let body = ctx.body();
    let mut candidates = Vec::new();
    for (expr_id, expr) in body.exprs_iter() {
        let Expr::New { type_name, args } = expr else {
            continue;
        };
        if !is_structure(type_name) {
            continue;
        }
        let Some(&first_arg) = args.first() else {
            continue;
        };
        candidates.push((expr_id, ExprId::from_idx(first_arg)));
    }

    if candidates.is_empty() {
        return;
    }

    let first_args: Vec<ExprId> = candidates.iter().map(|(_, arg)| *arg).collect();
    let resolved = ctx.static_string_values(&first_args);
    let source_map = ctx.source_map();

    for (expr_id, first_arg) in candidates {
        let Some(StaticStringValue::Literal(keys_literal)) = resolved.get(&first_arg) else {
            continue;
        };

        let keys_count = count_structure_keys(keys_literal);
        if keys_count <= max_keys_count {
            continue;
        }

        let Some(range) = source_map.expr_range(expr_id) else {
            continue;
        };

        acc.push(Diagnostic {
            code,
            message: format!(
                "Слишком много ключей в конструкторе Структура ({keys_count}, при допустимом {max_keys_count})"
            ),
            severity: ctx.severity(code),
            range,
            tags: ctx.tags(code),
            fixes: vec![],
        });
    }
}

/// Only mutable `Структура` / `Structure` can be populated via `.Вставить()` after creation;
/// `ФиксированнаяСтруктура` / `FixedStructure` is intentionally excluded.
fn is_structure(type_name: &Option<Name>) -> bool {
    let Some(name) = type_name else {
        return false;
    };

    matches!(name.as_str().fold_lower().as_str(), "структура" | "structure")
}

fn count_structure_keys(keys: &str) -> usize {
    keys.split(',').filter(|part| !part.trim().is_empty()).count()
}

#[cfg(test)]
mod tests {
    use super::check_body;
    use crate::test_utils::{check_body_diagnostic_with_config, format_diags};
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use expect_test::expect;

    fn enabled_config() -> DiagnosticsConfig {
        let mut config = DiagnosticsConfig::default();
        config.enabled.push(DiagnosticCode::NumberOfKeysInStructureConstructor);
        config
    }

    #[test]
    fn disabled_by_default() {
        let code = r#"
Данные = Новый Структура("А,Б,В,Г");
"#;
        let diags =
            check_body_diagnostic_with_config(code, DiagnosticsConfig::default(), check_body);
        expect![[r#""#]].assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn triggers_on_keys_without_values() {
        let code = r#"
Данные = Новый Структура("А,Б,В,Г");
"#;
        let diags = check_body_diagnostic_with_config(code, enabled_config(), check_body);
        expect![[r#"
            NumberOfKeysInStructureConstructor @ 2:10..2:36
              message: Слишком много ключей в конструкторе Структура (4, при допустимом 3)
              severity: Information"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn triggers_independent_of_value_count() {
        let code = r#"
Данные = Новый Структура("А, Б, В, Г", 1, 2);
"#;
        let diags = check_body_diagnostic_with_config(code, enabled_config(), check_body);
        expect![[r#"
            NumberOfKeysInStructureConstructor @ 2:10..2:45
              message: Слишком много ключей в конструкторе Структура (4, при допустимом 3)
              severity: Information"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn allows_up_to_default_limit() {
        let code = r#"
Данные = Новый Структура("А,Б,В");
Пустая = Новый Структура;
ПустаяСкобки = Новый Структура();
ХвостоваяЗапятая = Новый Структура("А, Б, В, ");
"#;
        let diags = check_body_diagnostic_with_config(code, enabled_config(), check_body);
        expect![[r#""#]].assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn supports_english_and_case_insensitive_names() {
        let code = r#"
Data = New Structure("A, B, C, D");
Данные = НОВЫЙ СТРУКТУРА("А,Б,В,Г");
"#;
        let diags = check_body_diagnostic_with_config(code, enabled_config(), check_body);
        expect![[r#"
            NumberOfKeysInStructureConstructor @ 2:8..2:35
              message: Слишком много ключей в конструкторе Структура (4, при допустимом 3)
              severity: Information
            NumberOfKeysInStructureConstructor @ 3:10..3:36
              message: Слишком много ключей в конструкторе Структура (4, при допустимом 3)
              severity: Information"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn evaluates_constant_string_concatenation_and_local_constants() {
        let code = r#"
Процедура Тест(ДопКлючи, СписокКлючей, ДругаяСтруктура)
    Ключи = "А, Б, " + "В, Г";
    ИзЛокальной = Новый Структура(Ключи);
    Данные = Новый Структура("А, Б, " + "В, Г");
    Динамика = Новый Структура("А, Б, " + ДопКлючи);
    ИзПеременной = Новый Структура(СписокКлючей);
    ИзСтруктуры = Новый Структура(ДругаяСтруктура);
КонецПроцедуры
"#;
        let diags = check_body_diagnostic_with_config(code, enabled_config(), check_body);
        expect![[r#"
            NumberOfKeysInStructureConstructor @ 4:19..4:41
              message: Слишком много ключей в конструкторе Структура (4, при допустимом 3)
              severity: Information
            NumberOfKeysInStructureConstructor @ 5:14..5:48
              message: Слишком много ключей в конструкторе Структура (4, при допустимом 3)
              severity: Information"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn skips_fixed_structure_and_other_constructors() {
        let code = r#"
Фикс = Новый ФиксированнаяСтруктура("А,Б,В,Г");
Fixed = New FixedStructure("A,B,C,D");
Другой = Новый Запрос("А,Б,В,Г");
"#;
        let diags = check_body_diagnostic_with_config(code, enabled_config(), check_body);
        expect![[r#""#]].assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn respects_custom_max_keys_count() {
        let code = r#"
Четыре = Новый Структура("А,Б,В,Г");
Шесть = Новый Структура("А,Б,В,Г,Д,Е");
"#;
        let mut config = enabled_config();
        config.parameters.insert(
            DiagnosticCode::NumberOfKeysInStructureConstructor,
            serde_json::json!({ "maxKeysCount": 5 }),
        );

        let diags = check_body_diagnostic_with_config(code, config, check_body);
        expect![[r#"
            NumberOfKeysInStructureConstructor @ 3:9..3:39
              message: Слишком много ключей в конструкторе Структура (6, при допустимом 5)
              severity: Information"#]]
        .assert_eq(&format_diags(code, &diags));
    }
}
