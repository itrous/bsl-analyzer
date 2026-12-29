use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};
use hir::docs::{is_bsl_identifier, DocTypeSlot, DocTypeSpan};
use rustc_hash::FxHashSet;
use stdx::case::CaseExt;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Minor,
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
    let code = DiagnosticCode::DocCommentFieldName;

    if ctx.is_disabled_with_metadata(code) {
        return Vec::new();
    }

    let module_data = ctx.module_data();
    let mut diagnostics = Vec::new();

    for method_id in module_data.procedures.iter().chain(module_data.functions.iter()) {
        let Some(structure) = ctx.method_doc_structure(*method_id) else {
            continue;
        };
        for param in &structure.parameters {
            for slot in &param.slots {
                check_slot(ctx, code, slot, &mut diagnostics);
            }
        }
        for slot in &structure.return_slots {
            check_slot(ctx, code, slot, &mut diagnostics);
        }
    }

    diagnostics
}

fn check_slot(
    ctx: &DiagnosticsContext,
    code: DiagnosticCode,
    slot: &DocTypeSlot,
    out: &mut Vec<Diagnostic>,
) {
    let slot_elem_kv = slot.description_element.as_ref().is_some_and(is_key_and_value_container);
    for ty in &slot.types {
        check_type_span(ctx, code, ty, slot_elem_kv, out);
    }
    if let Some(elem) = &slot.description_element {
        check_type_span(ctx, code, elem, false, out);
    }
}

fn check_type_span(
    ctx: &DiagnosticsContext,
    code: DiagnosticCode,
    ty: &DocTypeSpan,
    slot_elem_kv: bool,
    out: &mut Vec<Diagnostic>,
) {
    let key_and_value = slot_elem_kv || is_key_and_value_container(ty);
    let mut seen: FxHashSet<String> = FxHashSet::default();

    for field in &ty.fields {
        if !is_bsl_identifier(&field.name) {
            out.push(Diagnostic {
                code,
                message: format!(
                    "Некорректное имя поля \"{}\" в документирующем комментарии",
                    field.name
                ),
                severity: ctx.severity(code),
                range: field.name_range,
                tags: ctx.tags(code),
                fixes: vec![],
            });
        } else if !seen.insert(field.name.fold_lower()) {
            out.push(Diagnostic {
                code,
                message: format!(
                    "Дублирующееся имя поля \"{}\" в документирующем комментарии",
                    field.name
                ),
                severity: ctx.severity(code),
                range: field.name_range,
                tags: ctx.tags(code),
                fixes: vec![],
            });
        } else if key_and_value && !is_key_and_value_member(&field.name) {
            out.push(Diagnostic {
                code,
                message: format!(
                    "Недопустимое поле \"{}\" для КлючИЗначение (допустимы только Ключ и Значение)",
                    field.name
                ),
                severity: ctx.severity(code),
                range: field.name_range,
                tags: ctx.tags(code),
                fixes: vec![],
            });
        }

        for field_slot in &field.slots {
            check_slot(ctx, code, field_slot, out);
        }
    }

    for elem in &ty.element_types {
        check_type_span(ctx, code, elem, false, out);
    }
    for entry in &ty.map_entries {
        check_slot(ctx, code, &entry.slot, out);
    }
}

fn is_key_and_value_container(ty: &DocTypeSpan) -> bool {
    is_key_and_value_name(&ty.bare_name) || ty.element_types.iter().any(is_key_and_value_container)
}

fn is_key_and_value_name(name: &str) -> bool {
    matches!(name.fold_lower().as_str(), "ключизначение" | "keyandvalue")
}

fn is_key_and_value_member(name: &str) -> bool {
    matches!(name.fold_lower().as_str(), "ключ" | "значение" | "key" | "value")
}

#[cfg(test)]
mod tests {
    use super::check;
    use crate::test_utils::{check_ast_diagnostic_with_config, format_diags};
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use expect_test::expect;

    fn enabled_config() -> DiagnosticsConfig {
        let mut config = DiagnosticsConfig::default();
        config.enabled.push(DiagnosticCode::DocCommentFieldName);
        config
    }

    #[test]
    fn disabled_by_default() {
        let code = r#"// Параметры:
//  Данные - Структура:
//   * 1Код - Число - Код.
Процедура Тест(Данные)
КонецПроцедуры"#;
        assert!(
            check_ast_diagnostic_with_config(code, DiagnosticsConfig::default(), check).is_empty()
        );
    }

    #[test]
    fn reports_invalid_name_and_case_insensitive_sibling_duplicate() {
        let code = r#"// Параметры:
//  Данные - Структура:
//   * 1Код - Число - Некорректное имя.
//   * Код — Число - Код.
//   * код - Число - Дубль поля.
//   * Имя - Строка - Уникальное поле.
Процедура Тест(Данные)
КонецПроцедуры"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        expect![[r#"
            DocCommentFieldName @ 3:8..3:12
              message: Некорректное имя поля "1Код" в документирующем комментарии
              severity: Information
            DocCommentFieldName @ 5:8..5:11
              message: Дублирующееся имя поля "код" в документирующем комментарии
              severity: Information"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn validates_key_and_value_members_and_allows_nested_structure_fields() {
        let code = r#"// Параметры:
//  Соответствие1 - Соответствие из КлючИЗначение:
//   * Ключ - Строка - ключ.
//   * Значение - Структура:
//    ** Поле - Число - поле вложенной структуры.
//    ** Ключ - Строка - имя на другом уровне допустимо.
//   * ЛишнееПоле - Число - не входит в КлючИЗначение.
Процедура Тест(Соответствие1)
КонецПроцедуры"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        expect![[r#"
            DocCommentFieldName @ 7:8..7:18
              message: Недопустимое поле "ЛишнееПоле" для КлючИЗначение (допустимы только Ключ и Значение)
              severity: Information"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn supports_english_key_and_value_and_valid_fields() {
        let code = r#"// Parameters:
//  Good - Map of KeyAndValue:
//   * Key - String - key.
//   * Value - Number - value.
//  Bad - Map of KeyAndValue:
//   * Key - String - key.
//   * Extra - Number - not allowed.
//   * 2Bad - String - invalid ident.
//   * Key - String - duplicate.
Procedure Test(Good, Bad)
EndProcedure"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        expect![[r#"
            DocCommentFieldName @ 7:8..7:13
              message: Недопустимое поле "Extra" для КлючИЗначение (допустимы только Ключ и Значение)
              severity: Information
            DocCommentFieldName @ 8:8..8:12
              message: Некорректное имя поля "2Bad" в документирующем комментарии
              severity: Information
            DocCommentFieldName @ 9:8..9:11
              message: Дублирующееся имя поля "Key" в документирующем комментарии
              severity: Information"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn reports_spaces_unicode_digits_and_nested_key_and_value_owner() {
        let code = r#"// Параметры:
//  Данные - Структура:
//   * Код товара - Строка
//   * Вид учета - таблицазначений
//   * Площадь² - Число
//   * По умолчанию - Выключено
//   * По умолчанию - Выключено.
//   * По умолчанию - Выключено. Описание
//   * По умолчанию - г. Москва
//   * По умолчанию - см. выше
//   * Первый вариант - Быстро
//  Матрица - Массив из Соответствие из КлючИЗначение:
//   * Лишнее - Число
Процедура Тест(Данные, Матрица)
КонецПроцедуры"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        expect![[r#"
            DocCommentFieldName @ 3:8..3:18
              message: Некорректное имя поля "Код товара" в документирующем комментарии
              severity: Information
            DocCommentFieldName @ 4:8..4:17
              message: Некорректное имя поля "Вид учета" в документирующем комментарии
              severity: Information
            DocCommentFieldName @ 5:8..5:16
              message: Некорректное имя поля "Площадь²" в документирующем комментарии
              severity: Information
            DocCommentFieldName @ 13:8..13:14
              message: Недопустимое поле "Лишнее" для КлючИЗначение (допустимы только Ключ и Значение)
              severity: Information"#]]
        .assert_eq(&format_diags(code, &diags));
    }
}
