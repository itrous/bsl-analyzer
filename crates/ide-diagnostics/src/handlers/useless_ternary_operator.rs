use crate::define_metadata;
use crate::metadata::*;
use crate::BodyContext;
use crate::{Diagnostic, DiagnosticCode, Fix, TextEdit};
use hir::LocalRange;
use rustc_hash::FxHashSet;
use syntax::{SyntaxKind, SyntaxNode, TextRange};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Info,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 1,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Badpractice, MetadataTag::Suspicious],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub fn check_node(
    node: &SyntaxNode,
    dirty_exprs: &FxHashSet<TextRange>,
    acc: &mut Vec<Diagnostic<LocalRange>>,
    ctx: &BodyContext,
) {
    let code = DiagnosticCode::UselessTernaryOperator;

    if ctx.is_disabled_with_metadata(code) {
        return;
    }

    if node.kind() == SyntaxKind::TERNARY_EXPR {
        if let Some(diag) = check_ternary(node, dirty_exprs, ctx) {
            acc.push(diag);
        }
    }
}

fn check_ternary(
    node: &SyntaxNode,
    dirty_exprs: &FxHashSet<TextRange>,
    ctx: &BodyContext,
) -> Option<Diagnostic<LocalRange>> {
    let code = DiagnosticCode::UselessTernaryOperator;

    let exprs: Vec<_> = node.children().filter(|n| n.kind() == SyntaxKind::EXPR).collect();

    if exprs.len() < 3 {
        return None;
    }

    let condition = &exprs[0];
    let true_branch = &exprs[1];
    let false_branch = &exprs[2];

    let condition_bool = get_boolean_literal(condition);
    let true_bool = get_boolean_literal(true_branch);
    let false_bool = get_boolean_literal(false_branch);

    let is_useless = condition_bool.is_some() || (true_bool.is_some() && false_bool.is_some());

    if is_useless {
        return Some(Diagnostic {
            code,
            message: "Бесполезный тернарный оператор".to_string(),
            severity: ctx.severity(code),
            range: LocalRange::of_detached_node(node.text_range()),
            tags: ctx.tags(code),
            fixes: canonical_fix(
                node,
                condition,
                dirty_exprs,
                condition_bool,
                true_bool,
                false_bool,
                ctx,
            ),
        });
    }

    None
}

/// Offer a fix only for the unambiguous canonical form `?(условие, Истина, Ложь)`,
/// where the condition is a real expression (not a boolean literal) and the branches
/// are exactly `Истина`/`Ложь`. The whole ternary is replaced with the verbatim source
/// of the condition. The inverted form (`Ложь`/`Истина`) and boolean-literal conditions
/// need negation or branch selection and are left as report-only.
fn canonical_fix(
    node: &SyntaxNode,
    condition: &SyntaxNode,
    dirty_exprs: &FxHashSet<TextRange>,
    condition_bool: Option<BooleanValue>,
    true_bool: Option<BooleanValue>,
    false_bool: Option<BooleanValue>,
    ctx: &BodyContext,
) -> Vec<Fix<LocalRange>> {
    if condition_bool.is_some()
        || true_bool != Some(BooleanValue::True)
        || false_bool != Some(BooleanValue::False)
        || !is_safe_fix_condition(condition, dirty_exprs)
    {
        return vec![];
    }

    let cond_src = ctx.text_of(LocalRange::of_detached_node(condition.text_range()));

    // A compound condition (`Б = 1`, `НЕ Х`) substituted verbatim would change
    // precedence in an operand slot (`Х + ?(Б=1,…)` → `Х + Б = 1` reparses as
    // `(Х + Б) = 1`), so parenthesise it. The parentheses are also clearer for the
    // common `А = (Б = 1)` case where the second `=` is a comparison, and are always
    // valid, so they are added unconditionally for compound conditions.
    let new_text =
        if is_compound_condition(condition) { format!("({})", cond_src) } else { cond_src };

    vec![Fix::safe(
        "Заменить на условие",
        vec![TextEdit { range: LocalRange::of_detached_node(node.text_range()), new_text }],
    )]
}

/// Whether `condition` can be substituted by `Fix::safe` without altering value type
/// or operator precedence across preprocessor/extension directives.
///
/// Rejects expressions that are syntactically guaranteed to produce a non-boolean value
/// (non-boolean literals, constructors, unary numeric signs, arithmetic binary expressions)
/// and expressions with inline directives or parse errors.
// shortcut: single-pass CST check has no type inference, so identifiers/calls/fields/
// indices/await/ternary keep the existing fix; upgrade if this rule moves to HIR typing.
fn is_safe_fix_condition(condition: &SyntaxNode, dirty_exprs: &FxHashSet<TextRange>) -> bool {
    if dirty_exprs.contains(&condition.text_range()) {
        return false;
    }

    let mut current = condition.clone();
    loop {
        match current.kind() {
            SyntaxKind::EXPR => {
                if current
                    .children_with_tokens()
                    .any(|el| matches!(el.kind(), SyntaxKind::PLUS | SyntaxKind::MINUS))
                {
                    return false;
                }
            }
            SyntaxKind::PAREN_EXPR => {}
            SyntaxKind::LITERAL | SyntaxKind::NEW_EXPR => return false,
            SyntaxKind::BINARY_EXPR => {
                return current.children_with_tokens().any(|el| {
                    matches!(
                        el.kind(),
                        SyntaxKind::KW_OR
                            | SyntaxKind::KW_AND
                            | SyntaxKind::EQ
                            | SyntaxKind::NEQ
                            | SyntaxKind::LT
                            | SyntaxKind::LE
                            | SyntaxKind::GT
                            | SyntaxKind::GE
                    )
                });
            }
            _ => return true,
        }
        match current.children().next() {
            Some(child) => current = child,
            None => return false,
        }
    }
}

/// Whether the condition is a binary/unary/await expression (whose bare substitution could
/// bind differently against surrounding operators). The grammar wraps operands in nested
/// `EXPR` nodes, so peel them first to reach the real operator node.
fn is_compound_condition(condition: &SyntaxNode) -> bool {
    matches!(
        peel_expr(condition).kind(),
        SyntaxKind::BINARY_EXPR | SyntaxKind::UNARY_EXPR | SyntaxKind::AWAIT_EXPR
    )
}

/// Descend through the nested `EXPR` wrapper nodes the grammar emits to the first
/// meaningful expression node.
fn peel_expr(node: &SyntaxNode) -> SyntaxNode {
    let mut current = node.clone();
    while current.kind() == SyntaxKind::EXPR {
        match current.children().next() {
            Some(child) => current = child,
            None => break,
        }
    }
    current
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BooleanValue {
    True,
    False,
}

/// The boolean constant `expr` evaluates to, if it is nothing but that literal inside
/// `EXPR` wrappers and parentheses. A literal nested in any other construct, such as an
/// argument of `Новый`, is not the value of the expression. The grammar builds no node
/// for a unary sign and leaves extension markers beside the operand, so a wrapper that
/// holds anything besides its operand is not a constant either.
fn get_boolean_literal(expr: &SyntaxNode) -> Option<BooleanValue> {
    let mut current = expr.clone();
    loop {
        let is_literal = match current.kind() {
            SyntaxKind::EXPR | SyntaxKind::PAREN_EXPR => false,
            SyntaxKind::LITERAL => true,
            _ => return None,
        };

        let mut parts = current.children_with_tokens().filter(|part| {
            let kind = part.kind();
            !kind.is_trivia() && !matches!(kind, SyntaxKind::L_PAREN | SyntaxKind::R_PAREN)
        });
        let part = parts.next()?;
        if parts.next().is_some() {
            return None;
        }

        if is_literal {
            return match part.kind() {
                SyntaxKind::KW_TRUE => Some(BooleanValue::True),
                SyntaxKind::KW_FALSE => Some(BooleanValue::False),
                _ => None,
            };
        }
        current = part.into_node()?;
    }
}

#[cfg(test)]
mod tests {
    use crate::test_utils::{check_diagnostics_snapshot_for, check_fix_snapshot_for};
    use crate::DiagnosticCode;
    use expect_test::expect;

    #[test]
    fn test_fix_canonical_only() {
        // Canonical `?(cond, Истина, Ложь)` gets a fix; the inverted form and a
        // boolean-literal condition are report-only (no fix offered).
        let code = r#"А = ?(Б = 1, Истина, Ложь);
В = ?(Б = 0, False, True);
Г = ?(истина, 1, 0);"#;
        check_fix_snapshot_for(
            code,
            DiagnosticCode::UselessTernaryOperator,
            expect![[r#"
                UselessTernaryOperator @ 1:5..1:27 — Заменить на условие [fix_all=true]
                А = (Б = 1);
                В = ?(Б = 0, False, True);
                Г = ?(истина, 1, 0);"#]],
        );
    }

    #[test]
    fn test_fix_wraps_compound_condition() {
        // A compound condition is parenthesised so it binds correctly in any operand
        // slot (`Х + (Б = 1)`) and reads unambiguously as an assignment RHS.
        let code = r#"А = ?(Б = 1, Истина, Ложь);
В = Х + ?(Б = 1, Истина, Ложь);
Г = ?(НЕ Флаг, Истина, Ложь);"#;
        check_fix_snapshot_for(
            code,
            DiagnosticCode::UselessTernaryOperator,
            expect![[r#"
                UselessTernaryOperator @ 1:5..1:27 — Заменить на условие [fix_all=true]
                А = (Б = 1);
                В = Х + ?(Б = 1, Истина, Ложь);
                Г = ?(НЕ Флаг, Истина, Ложь);

                UselessTernaryOperator @ 2:9..2:31 — Заменить на условие [fix_all=true]
                А = ?(Б = 1, Истина, Ложь);
                В = Х + (Б = 1);
                Г = ?(НЕ Флаг, Истина, Ложь);

                UselessTernaryOperator @ 3:5..3:29 — Заменить на условие [fix_all=true]
                А = ?(Б = 1, Истина, Ложь);
                В = Х + ?(Б = 1, Истина, Ложь);
                Г = (НЕ Флаг);"#]],
        );
    }

    #[test]
    fn test_direct_ternary() {
        let code = "А = ?(Б = 1, Истина, Ложь);";
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UselessTernaryOperator,
            expect![[r#"
            UselessTernaryOperator @ 1:5..1:27
              message: Бесполезный тернарный оператор
              severity: Hint"#]],
        );
    }

    #[test]
    fn test_inverted_ternary() {
        let code = "А = ?(Б = 0, False, True);";
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UselessTernaryOperator,
            expect![[r#"
            UselessTernaryOperator @ 1:5..1:26
              message: Бесполезный тернарный оператор
              severity: Hint"#]],
        );
    }

    #[test]
    fn test_condition_is_boolean() {
        let code = "А = ?(истина, 1, 0);";
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UselessTernaryOperator,
            expect![[r#"
            UselessTernaryOperator @ 1:5..1:20
              message: Бесполезный тернарный оператор
              severity: Hint"#]],
        );
    }

    #[test]
    fn test_valid_ternary() {
        let code = r#"ОбластьМакета.Параметры.ДебетСубСчета = ОбластьМакета.Параметры.ДебетСубСчета
					+ ?(ПустаяСтрока(ОбластьМакета.Параметры.ДебетСубСчета), "", ", ")
					+ СчетДт;"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UselessTernaryOperator,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_single_boolean_branch_is_not_useless() {
        let code = r#"А = ?(СтрокаПредмета.Предмет = Неопределено, Ложь, СтрокаПредмета.Предмет.ПометкаУдаления);"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UselessTernaryOperator,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_mixed_boolean_nonboolean_not_useless() {
        let code = "А = ?(Б = 1, True, 1);";
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UselessTernaryOperator,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_boolean_inside_constructor_is_not_useless() {
        let code = r#"А = ?(У, Новый Структура("П", Истина), Новый Структура("П", Ложь));
А = ?(У, Новый Структура("П", Истина), Ложь);
А = ?(У, Новый Структура("П", Ложь), Новый Структура("П,Р", Ложь, 5));
А = ?(У, (Новый Структура("П", Истина)), (Новый Структура("П", Ложь)));
А = ?(Новый Структура("П", Истина), 1, 2);"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UselessTernaryOperator,
            expect![[r#""#]],
        );
        check_fix_snapshot_for(code, DiagnosticCode::UselessTernaryOperator, expect![[r#""#]]);
    }

    #[test]
    fn test_signed_boolean_is_not_a_literal() {
        let code = "А = ?(Б = 1, -Истина, -Ложь);";
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UselessTernaryOperator,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_parenthesized_literals_are_still_useless() {
        let code = "А = ?(Б = 1, (Истина), ((Ложь)));";
        check_fix_snapshot_for(
            code,
            DiagnosticCode::UselessTernaryOperator,
            expect![[r#"
                UselessTernaryOperator @ 1:5..1:33 — Заменить на условие [fix_all=true]
                А = (Б = 1);"#]],
        );
    }

    #[test]
    fn test_fix_skipped_for_unsafe_conditions() {
        let code = r#"А = Ложь И
?(
#Если Клиент Тогда
Истина
#Иначе
Ложь Или Истина
#КонецЕсли
, Истина, Ложь)
;
Б = ?(-Истина, Истина, Ложь);
В = ?((-Истина), Истина, Ложь);
Г = ?(+Флаг, Истина, Ложь);
Д = ?(Новый Структура("П", Истина), Истина, Ложь);
Е = ?(0, Истина, Ложь);
Ж = ?(1, Истина, Ложь);
З = ?("1", Истина, Ложь);
И = ?(Неопределено, Истина, Ложь);
К = ?(А + Б, Истина, Ложь);
Л = ?((А - Б), Истина, Ложь);"#;
        check_fix_snapshot_for(code, DiagnosticCode::UselessTernaryOperator, expect![[r#""#]]);
    }

    #[test]
    fn test_fix_keeps_comparison_with_arithmetic_operand() {
        let code = "А = ?(Б + В = 0, Истина, Ложь);";
        check_fix_snapshot_for(
            code,
            DiagnosticCode::UselessTernaryOperator,
            expect![[r#"
                UselessTernaryOperator @ 1:5..1:31 — Заменить на условие [fix_all=true]
                А = (Б + В = 0);"#]],
        );
    }

    #[test]
    fn test_fix_wraps_await_condition() {
        let code = "А = ?(Ждать Проверить(), Истина, Ложь) И Б;";
        check_fix_snapshot_for(
            code,
            DiagnosticCode::UselessTernaryOperator,
            expect![[r#"
                UselessTernaryOperator @ 1:5..1:39 — Заменить на условие [fix_all=true]
                А = (Ждать Проверить()) И Б;"#]],
        );
    }

    #[test]
    fn test_comprehensive() {
        let code = r#"// Бессмысленные тернарники
А = ?(Б = 1, Истина, Ложь);// прямой, фиксится в А = Б = 1;
А = ?(Б = 0, False, True);// обратный, фиксится в А = НЕ (Б = 0);
А = ?(Б = 1, True, Истина);
А = ?(Б = 0, Ложь, False);
А = ?(истина, 1, 0);
А = ?(false, 0, 1);

// валидные: одна ветка-литерал — не бесполезный тернарник (null-guard и т.п.)
А = ?(Б = 1, True, 1);
А = ?(Б = 0, 0, False);
СтрокаПредмета.Картинка = МультипредметностьКлиентСервер.ИндексКартинкиРолиПредмета(
            СтрокаПредмета.РольПредмета, ?(СтрокаПредмета.Предмет = Неопределено, Ложь, СтрокаПредмета.Предмет.ПометкаУдаления));

// валидный: обе ветки — не булевы литералы
ОбластьМакета.Параметры.ДебетСубСчета = ОбластьМакета.Параметры.ДебетСубСчета
						+ ?(ПустаяСтрока(ОбластьМакета.Параметры.ДебетСубСчета), "", ", ")
						+ СчетДт;
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UselessTernaryOperator,
            expect![[r#"
            UselessTernaryOperator @ 2:5..2:27
              message: Бесполезный тернарный оператор
              severity: Hint
            UselessTernaryOperator @ 3:5..3:26
              message: Бесполезный тернарный оператор
              severity: Hint
            UselessTernaryOperator @ 4:5..4:27
              message: Бесполезный тернарный оператор
              severity: Hint
            UselessTernaryOperator @ 5:5..5:26
              message: Бесполезный тернарный оператор
              severity: Hint
            UselessTernaryOperator @ 6:5..6:20
              message: Бесполезный тернарный оператор
              severity: Hint
            UselessTernaryOperator @ 7:5..7:19
              message: Бесполезный тернарный оператор
              severity: Hint"#]],
        );
    }

    #[test]
    fn no_fix_when_error_is_nested_inside_call_arg_condition() {
        check_fix_snapshot_for(
            "Р = ?(Проверить(*), Истина, Ложь);",
            DiagnosticCode::UselessTernaryOperator,
            expect![[r#""#]],
        );
    }
}
