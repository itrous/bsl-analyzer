use hir::{BinaryOp, Expr, ExprId, IdConversion, Literal, LocalRange, TextFact};

use crate::define_metadata;
use crate::metadata::*;
use crate::{BodyContext, Diagnostic, DiagnosticCode};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 5,
    activated_by_default: false,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Badpractice],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

const MESSAGE: &str = "Сравнение с текстом имени типа: текст зависит от языка интерфейса, сравнивать типы следует через Тип()";

// A type name always originates in a call in this body. Numeric search
// comparisons are handled by the call scan, not by walking their operands.
pub(super) fn comparison_operands(body: &hir::Body) -> Option<Vec<ExprId>> {
    if !body.exprs_iter().any(|(_, expr)| matches!(expr, Expr::Call { .. })) {
        return None;
    }
    let mut operands = Vec::new();
    let text_operand = |id| {
        matches!(
            body.expr_idx(id),
            Expr::Path(_) | Expr::Call { .. } | Expr::Literal(Literal::String(_))
        )
    };
    for (_, expr) in body.exprs_iter() {
        if let Expr::BinaryOp { lhs, rhs, op: BinaryOp::Eq | BinaryOp::Neq } = expr {
            if text_operand(*lhs) && text_operand(*rhs) {
                operands.extend([ExprId::from_idx(*lhs), ExprId::from_idx(*rhs)]);
            }
        }
    }
    Some(operands)
}

/// Comparing the text of a type name with a literal can silently stop matching after
/// an interface language change. Both origins must be proven on every reaching path.
/// A predicate already compares its arguments. A numeric search needs a separate
/// comparison with a number, so only its parent can report it.
pub fn check_body(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    let code = DiagnosticCode::TypeNameComparedAsText;
    if ctx.is_disabled_with_metadata(code) {
        return;
    }
    let body = ctx.body();
    let Some(operands) = comparison_operands(body) else { return };
    let facts = ctx.text_comparison_facts(&operands);
    for (expr_id, expr) in body.exprs_iter() {
        use BinaryOp::{Eq, Ge, Gt, Le, Lt, Neq};
        let anchor = match expr {
            Expr::Call { .. } if facts.get(&expr_id) == Some(&TextFact::PredicateSearch) => expr_id,
            Expr::BinaryOp { lhs, rhs, op } if matches!(op, Eq | Neq | Lt | Le | Gt | Ge) => {
                let (lhs, rhs) = (ExprId::from_idx(*lhs), ExprId::from_idx(*rhs));
                let equality = matches!(op, Eq | Neq);
                let anchor = |subject, other| match facts.get(&subject)? {
                    TextFact::TypeNameText | TextFact::Prefix
                        if equality && facts.get(&other) == Some(&TextFact::LiteralText) =>
                    {
                        let direct = matches!(body.expr(subject), Expr::Call { .. });
                        Some(if direct { subject } else { expr_id })
                    }
                    TextFact::NumericSearch
                        if matches!(body.expr(other), Expr::Literal(Literal::Number(_))) =>
                    {
                        Some(subject)
                    }
                    _ => None,
                };
                let Some(id) = anchor(lhs, rhs).or_else(|| anchor(rhs, lhs)) else { continue };
                id
            }
            _ => continue,
        };
        let Some(range) = ctx.source_map().expr_range(anchor) else { continue };
        acc.push(Diagnostic {
            code,
            message: MESSAGE.to_string(),
            severity: ctx.severity(code),
            range,
            tags: ctx.tags(code),
            fixes: vec![],
        });
    }
}
