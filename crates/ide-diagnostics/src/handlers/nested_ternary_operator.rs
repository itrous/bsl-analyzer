use crate::define_metadata;
use crate::metadata::*;
use crate::{BodyContext, Diagnostic, DiagnosticCode};
use hir::LocalRange;
use syntax::{SyntaxKind, SyntaxNode};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::All,
    modules: &[],
    minutes_to_fix: 5,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Brainoverload],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub fn check_node(node: &SyntaxNode, acc: &mut Vec<Diagnostic<LocalRange>>, ctx: &BodyContext) {
    if node.kind() != SyntaxKind::TERNARY_EXPR {
        return;
    }

    let code = DiagnosticCode::NestedTernaryOperator;

    if ctx.is_disabled_with_metadata(code) {
        return;
    }

    if is_nested_ternary(node) {
        acc.push(make_diagnostic(node, code, ctx));
    }
}

fn is_nested_ternary(node: &SyntaxNode) -> bool {
    let mut prev = node.clone();
    for ancestor in node.ancestors().skip(1) {
        match ancestor.kind() {
            SyntaxKind::TERNARY_EXPR => return true,
            SyntaxKind::IF_STMT | SyntaxKind::ELSIF_CLAUSE
                if ancestor.children().find(|n| n.kind() == SyntaxKind::EXPR).as_ref()
                    == Some(&prev) =>
            {
                return true;
            }
            _ => {}
        }
        prev = ancestor;
    }
    false
}

fn make_diagnostic(
    node: &SyntaxNode,
    code: DiagnosticCode,
    ctx: &BodyContext,
) -> Diagnostic<LocalRange> {
    Diagnostic {
        code,
        message: "Не рекомендуется использовать вложенный тернарный оператор".to_string(),
        severity: ctx.severity(code),
        range: LocalRange::of_detached_node(node.text_range()),
        tags: ctx.tags(code),
        fixes: vec![],
    }
}

#[cfg(test)]
mod tests {
    use crate::test_utils::{
        check_diagnostics_for, check_diagnostics_for_with_config, format_diags,
    };
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use expect_test::expect;
    #[test]
    fn test_comprehensive() {
        let code = r#"ПериодПо = ?(Шапка.ЭтоУвольнение
           , Шапка.Дата
           , ?(Шапка.ЭтоАванс
             , Дата( Год(Шапка.ПериодРегистрации)
                   , Месяц(Шапка.ПериодРегистрации)
                   , 15
                   )
             , КонецМесяца(Шапка.ПериодРегистрации)
             )
            );

Статус = ?(ПолучитьСкидку() > 10, "Особый клиент", "Обычный клиент");

Если ?(Стр.Emp_emptype = Null, 0, Стр.Emp_emptype) = 0 ИЛИ Условие() ИЛИ ?(Стр.Тест = Null, 1, Стр.Тест) = 2 Тогда

      Статус = ?(ПолучитьСкидку() > 10, "Особый клиент", "Обычный клиент");

ИначеЕсли Стр.Emp_emptype > 3 Тогда

      Статус = ?(
            ПолучитьСкидку() = 0,
            "---",
            ?(ПолучитьСкидку() > 30, "Особый клиент", "Обычный клиент")
      );

КонецЕсли;"#;
        let diagnostics = check_diagnostics_for(code, DiagnosticCode::NestedTernaryOperator);

        expect![[r#"
            NestedTernaryOperator @ 3:14..9:15
              message: Не рекомендуется использовать вложенный тернарный оператор
              severity: Warning
            NestedTernaryOperator @ 14:6..14:51
              message: Не рекомендуется использовать вложенный тернарный оператор
              severity: Warning
            NestedTernaryOperator @ 14:74..14:105
              message: Не рекомендуется использовать вложенный тернарный оператор
              severity: Warning
            NestedTernaryOperator @ 23:13..23:72
              message: Не рекомендуется использовать вложенный тернарный оператор
              severity: Warning"#]]
        .assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_no_diagnostic_for_simple_ternary() {
        let code = r#"
Результат = ?(Условие, Истина, Ложь);
"#;
        let diagnostics = check_diagnostics_for(code, DiagnosticCode::NestedTernaryOperator);
        expect![[r#""#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_nested_ternary_in_assignment() {
        let code = r#"
Результат = ?(Условие1, ?(Условие2, 1, 2), 3);
"#;
        let diagnostics = check_diagnostics_for(code, DiagnosticCode::NestedTernaryOperator);
        expect![[r#"
            NestedTernaryOperator @ 2:25..2:42
              message: Не рекомендуется использовать вложенный тернарный оператор
              severity: Warning"#]]
        .assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_ternary_in_if_condition() {
        let code = r#"
Если ?(А, Б, В) = 1 Тогда
    Х = 1;
КонецЕсли;
"#;
        let diagnostics = check_diagnostics_for(code, DiagnosticCode::NestedTernaryOperator);
        expect![[r#"
            NestedTernaryOperator @ 2:6..2:16
              message: Не рекомендуется использовать вложенный тернарный оператор
              severity: Warning"#]]
        .assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_ternary_in_elsif_condition() {
        let code = r#"
Если Условие Тогда
    Х = 1;
ИначеЕсли ?(А, Б, В) = 1 Тогда
    Х = 2;
КонецЕсли;
"#;
        let diagnostics = check_diagnostics_for(code, DiagnosticCode::NestedTernaryOperator);
        expect![[r#"
            NestedTernaryOperator @ 4:11..4:21
              message: Не рекомендуется использовать вложенный тернарный оператор
              severity: Warning"#]]
        .assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_disabled() {
        let code = r#"
Результат = ?(Условие1, ?(Условие2, 1, 2), 3);
"#;
        let mut config = DiagnosticsConfig::default();
        config.disabled.push(DiagnosticCode::NestedTernaryOperator);

        let diagnostics =
            check_diagnostics_for_with_config(code, config, DiagnosticCode::NestedTernaryOperator);
        expect![[r#""#]].assert_eq(&format_diags(code, &diagnostics));
    }
}
