use crate::define_metadata;
use crate::metadata::*;
use crate::{BodyContext, Diagnostic, DiagnosticCode};
use hir::LocalRange;
use hir::{BinaryOp, Body, BodySourceMap, Expr, ExprId, IdConversion, Literal, UnaryOp};
use rustc_hash::{FxHashMap, FxHasher};
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use stdx::case::CaseExt;
use syntax::{SyntaxKind, SyntaxNode};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::All,
    modules: &[],
    minutes_to_fix: 5,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Suspicious],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
    parameters: &[
        RuleParameter::text("popularDivisors"),
    ],
};

pub fn check_body(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    let code = DiagnosticCode::IdenticalExpressions;

    if ctx.is_disabled_with_metadata(code) {
        return;
    }

    check_body_exprs(ctx.body(), ctx.source_map(), acc, code, ctx);
    check_preprocessor_split_expressions(ctx, acc, code);
}

fn are_exprs_semantically_equal(
    lhs_id: ExprId,
    rhs_id: ExprId,
    body: &Body,
    source_map: &BodySourceMap,
) -> bool {
    if body.is_await_expression(lhs_id.to_idx()) != body.is_await_expression(rhs_id.to_idx()) {
        return false;
    }

    let lhs = body.expr(lhs_id);
    let rhs = body.expr(rhs_id);

    match (lhs, rhs) {
        (
            Expr::BinaryOp { lhs: l_lhs, rhs: l_rhs, op: l_op },
            Expr::BinaryOp { lhs: r_lhs, rhs: r_rhs, op: r_op },
        ) => {
            l_op == r_op
                && are_exprs_semantically_equal(
                    ExprId::from_idx(*l_lhs),
                    ExprId::from_idx(*r_lhs),
                    body,
                    source_map,
                )
                && are_exprs_semantically_equal(
                    ExprId::from_idx(*l_rhs),
                    ExprId::from_idx(*r_rhs),
                    body,
                    source_map,
                )
        }

        (Expr::UnaryOp { expr: l_expr, op: l_op }, Expr::UnaryOp { expr: r_expr, op: r_op }) => {
            l_op == r_op
                && are_exprs_semantically_equal(
                    ExprId::from_idx(*l_expr),
                    ExprId::from_idx(*r_expr),
                    body,
                    source_map,
                )
        }

        (Expr::Literal(l_lit), Expr::Literal(r_lit)) => l_lit == r_lit,

        // BSL names are case-insensitive, so `Справочники` and `сПРАВОЧНИКИ` are the
        // same receiver. Comparing them exactly hid duplicate chains written in
        // different case — and now that a three-level chain lowers to `Field`/`Path`
        // instead of one folded node, it would hide those too.
        (Expr::Path(l_name), Expr::Path(r_name)) => l_name.eq_ignore_case(r_name),

        (
            Expr::Field { base: l_base, field: l_field },
            Expr::Field { base: r_base, field: r_field },
        ) => {
            l_field.eq_ignore_case(r_field)
                && are_exprs_semantically_equal(
                    ExprId::from_idx(*l_base),
                    ExprId::from_idx(*r_base),
                    body,
                    source_map,
                )
        }

        (
            Expr::Index { base: l_base, index: l_index },
            Expr::Index { base: r_base, index: r_index },
        ) => {
            are_exprs_semantically_equal(
                ExprId::from_idx(*l_base),
                ExprId::from_idx(*r_base),
                body,
                source_map,
            ) && are_exprs_semantically_equal(
                ExprId::from_idx(*l_index),
                ExprId::from_idx(*r_index),
                body,
                source_map,
            )
        }

        (
            Expr::Call { callee: l_callee, args: l_args },
            Expr::Call { callee: r_callee, args: r_args },
        ) => {
            are_exprs_semantically_equal(
                ExprId::from_idx(*l_callee),
                ExprId::from_idx(*r_callee),
                body,
                source_map,
            ) && are_args_semantically_equal(l_args, r_args, body, source_map)
        }

        (
            Expr::Ternary { condition: l_cond, then_expr: l_then, else_expr: l_else },
            Expr::Ternary { condition: r_cond, then_expr: r_then, else_expr: r_else },
        ) => {
            are_exprs_semantically_equal(
                ExprId::from_idx(*l_cond),
                ExprId::from_idx(*r_cond),
                body,
                source_map,
            ) && are_exprs_semantically_equal(
                ExprId::from_idx(*l_then),
                ExprId::from_idx(*r_then),
                body,
                source_map,
            ) && are_exprs_semantically_equal(
                ExprId::from_idx(*l_else),
                ExprId::from_idx(*r_else),
                body,
                source_map,
            )
        }

        (
            Expr::New { type_name: l_type, args: l_args },
            Expr::New { type_name: r_type, args: r_args },
        ) => {
            let same_type = match (l_type, r_type) {
                (Some(l_type), Some(r_type)) => l_type.eq_ignore_case(r_type),
                (None, None) => true,
                _ => false,
            };
            same_type && are_args_semantically_equal(l_args, r_args, body, source_map)
        }

        _ => false,
    }
}

// shortcut: omitted positional arguments (`Найти(А, , Б)`) and empty parens `()` both lower
// via rangeless `missing_expr()`, so distinguishing `()` inside an argument slot belongs in
// `hir-def` lowering; ranged recovery nodes and `Ждать` without an operand are excluded here.
fn is_omitted_arg(expr_id: ExprId, body: &Body, source_map: &BodySourceMap) -> bool {
    matches!(body.expr(expr_id), Expr::Missing)
        && !body.is_await_expression(expr_id.to_idx())
        && source_map.expr_range(expr_id).is_none()
}

fn are_args_semantically_equal(
    lhs: &[hir::ExprIdx],
    rhs: &[hir::ExprIdx],
    body: &Body,
    source_map: &BodySourceMap,
) -> bool {
    lhs.len() == rhs.len()
        && lhs.iter().zip(rhs).all(|(l, r)| {
            let l_id = ExprId::from_idx(*l);
            let r_id = ExprId::from_idx(*r);
            (is_omitted_arg(l_id, body, source_map) && is_omitted_arg(r_id, body, source_map))
                || are_exprs_semantically_equal(l_id, r_id, body, source_map)
        })
}

fn is_call_free(expr_id: ExprId, body: &Body) -> bool {
    if body.is_await_expression(expr_id.to_idx()) {
        return false;
    }
    match body.expr(expr_id) {
        Expr::Missing | Expr::Literal(_) | Expr::Path(_) => true,
        Expr::Field { base, .. } | Expr::UnaryOp { expr: base, .. } => {
            is_call_free(ExprId::from_idx(*base), body)
        }
        Expr::Index { base, index } => {
            is_call_free(ExprId::from_idx(*base), body)
                && is_call_free(ExprId::from_idx(*index), body)
        }
        Expr::BinaryOp { lhs, rhs, .. } => {
            is_call_free(ExprId::from_idx(*lhs), body) && is_call_free(ExprId::from_idx(*rhs), body)
        }
        Expr::Ternary { condition, then_expr, else_expr } => {
            is_call_free(ExprId::from_idx(*condition), body)
                && is_call_free(ExprId::from_idx(*then_expr), body)
                && is_call_free(ExprId::from_idx(*else_expr), body)
        }
        Expr::Call { .. }
        | Expr::MethodCall { .. }
        | Expr::New { .. }
        | Expr::Array(_)
        | Expr::Await { .. } => false,
    }
}

/// Swapping `=` / `<>` operands preserves semantics only when reordering cannot
/// observe side effects (either one side is a plain literal, or neither side
/// invokes calls/constructors/await).
fn can_swap_comparison_sides(lhs: ExprId, rhs: ExprId, body: &Body) -> bool {
    let is_plain_literal = |id: ExprId| {
        !body.is_await_expression(id.to_idx()) && matches!(body.expr(id), Expr::Literal(_))
    };
    is_plain_literal(lhs)
        || is_plain_literal(rhs)
        || (is_call_free(lhs, body) && is_call_free(rhs, body))
}

fn chain_operands_equal(
    lhs_id: ExprId,
    rhs_id: ExprId,
    body: &Body,
    source_map: &BodySourceMap,
    allow_swap: bool,
) -> bool {
    if are_exprs_semantically_equal(lhs_id, rhs_id, body, source_map) {
        return true;
    }
    if !allow_swap
        || body.is_await_expression(lhs_id.to_idx()) != body.is_await_expression(rhs_id.to_idx())
    {
        return false;
    }
    match (body.expr(lhs_id), body.expr(rhs_id)) {
        (
            Expr::BinaryOp { lhs: l_lhs, rhs: l_rhs, op: l_op },
            Expr::BinaryOp { lhs: r_lhs, rhs: r_rhs, op: r_op },
        ) if l_op == r_op && matches!(l_op, BinaryOp::Eq | BinaryOp::Neq) => {
            let (l_lhs, l_rhs) = (ExprId::from_idx(*l_lhs), ExprId::from_idx(*l_rhs));
            let (r_lhs, r_rhs) = (ExprId::from_idx(*r_lhs), ExprId::from_idx(*r_rhs));
            can_swap_comparison_sides(l_lhs, l_rhs, body)
                && are_exprs_semantically_equal(l_lhs, r_rhs, body, source_map)
                && are_exprs_semantically_equal(l_rhs, r_lhs, body, source_map)
        }
        _ => false,
    }
}

fn hash_expr(expr_id: ExprId, body: &Body, source_map: &BodySourceMap) -> Option<u64> {
    let mut hasher = FxHasher::default();
    hash_expr_into(expr_id, body, source_map, &mut hasher).then(|| hasher.finish())
}

fn hash_args_into(
    args: &[hir::ExprIdx],
    body: &Body,
    source_map: &BodySourceMap,
    hasher: &mut FxHasher,
) -> bool {
    args.len().hash(hasher);
    for arg in args.iter() {
        let arg_id = ExprId::from_idx(*arg);
        if is_omitted_arg(arg_id, body, source_map) {
            9u8.hash(hasher);
        } else if !hash_expr_into(arg_id, body, source_map, hasher) {
            return false;
        }
    }
    true
}

fn hash_expr_into(
    expr_id: ExprId,
    body: &Body,
    source_map: &BodySourceMap,
    hasher: &mut FxHasher,
) -> bool {
    body.is_await_expression(expr_id.to_idx()).hash(hasher);
    match body.expr(expr_id) {
        Expr::Literal(lit) => {
            0u8.hash(hasher);
            lit.hash(hasher);
            true
        }
        Expr::Path(name) => {
            1u8.hash(hasher);
            stdx::case::fold_lower_per_char(name.as_str()).hash(hasher);
            true
        }
        Expr::Field { base, field } => {
            2u8.hash(hasher);
            stdx::case::fold_lower_per_char(field.as_str()).hash(hasher);
            hash_expr_into(ExprId::from_idx(*base), body, source_map, hasher)
        }
        Expr::Index { base, index } => {
            3u8.hash(hasher);
            hash_expr_into(ExprId::from_idx(*base), body, source_map, hasher)
                && hash_expr_into(ExprId::from_idx(*index), body, source_map, hasher)
        }
        Expr::BinaryOp { lhs, rhs, op } => {
            4u8.hash(hasher);
            op.hash(hasher);
            hash_expr_into(ExprId::from_idx(*lhs), body, source_map, hasher)
                && hash_expr_into(ExprId::from_idx(*rhs), body, source_map, hasher)
        }
        Expr::UnaryOp { expr, op } => {
            5u8.hash(hasher);
            op.hash(hasher);
            hash_expr_into(ExprId::from_idx(*expr), body, source_map, hasher)
        }
        Expr::Call { callee, args } => {
            6u8.hash(hasher);
            hash_expr_into(ExprId::from_idx(*callee), body, source_map, hasher)
                && hash_args_into(args, body, source_map, hasher)
        }
        Expr::Ternary { condition, then_expr, else_expr } => {
            7u8.hash(hasher);
            hash_expr_into(ExprId::from_idx(*condition), body, source_map, hasher)
                && hash_expr_into(ExprId::from_idx(*then_expr), body, source_map, hasher)
                && hash_expr_into(ExprId::from_idx(*else_expr), body, source_map, hasher)
        }
        Expr::New { type_name, args } => {
            8u8.hash(hasher);
            type_name.as_ref().map(|n| stdx::case::fold_lower_per_char(n.as_str())).hash(hasher);
            hash_args_into(args, body, source_map, hasher)
        }
        _ => false,
    }
}

fn hash_chain_operand(
    expr_id: ExprId,
    body: &Body,
    source_map: &BodySourceMap,
    allow_swap: bool,
) -> Option<u64> {
    let mut hasher = FxHasher::default();
    if allow_swap {
        if let Expr::BinaryOp { lhs, rhs, op } = body.expr(expr_id) {
            if matches!(op, BinaryOp::Eq | BinaryOp::Neq) {
                let (lhs, rhs) = (ExprId::from_idx(*lhs), ExprId::from_idx(*rhs));
                if can_swap_comparison_sides(lhs, rhs, body) {
                    let h_lhs = hash_expr(lhs, body, source_map)?;
                    let h_rhs = hash_expr(rhs, body, source_map)?;
                    10u8.hash(&mut hasher);
                    body.is_await_expression(expr_id.to_idx()).hash(&mut hasher);
                    op.hash(&mut hasher);
                    h_lhs.min(h_rhs).hash(&mut hasher);
                    h_lhs.max(h_rhs).hash(&mut hasher);
                    return Some(hasher.finish());
                }
            }
        }
    }
    11u8.hash(&mut hasher);
    hash_expr_into(expr_id, body, source_map, &mut hasher).then(|| hasher.finish())
}

/// A DISPLAY rendering of an expression for diagnostic messages, keeping the case
/// the author wrote. Structural identity is decided by `are_exprs_semantically_equal`.
fn expr_to_string(expr_id: ExprId, body: &Body) -> String {
    let expr = body.expr(expr_id);
    match expr {
        Expr::BinaryOp { lhs, rhs, op } => {
            let lhs_str = expr_to_string(ExprId::from_idx(*lhs), body);
            let rhs_str = expr_to_string(ExprId::from_idx(*rhs), body);
            let op_str = match op {
                BinaryOp::Add => "+",
                BinaryOp::Sub => "-",
                BinaryOp::Mul => "*",
                BinaryOp::Div => "/",
                BinaryOp::Mod => "%",
                BinaryOp::Eq => "=",
                BinaryOp::Neq => "<>",
                BinaryOp::Lt => "<",
                BinaryOp::Le => "<=",
                BinaryOp::Gt => ">",
                BinaryOp::Ge => ">=",
                BinaryOp::And => "and",
                BinaryOp::Or => "or",
            };
            format!("{} {} {}", lhs_str, op_str, rhs_str)
        }
        Expr::UnaryOp { expr, op } => {
            let expr_str = expr_to_string(ExprId::from_idx(*expr), body);
            let op_str = match op {
                UnaryOp::Not => "НЕ",
                UnaryOp::Neg => "-",
                UnaryOp::Plus => "+",
            };
            format!("{} {}", op_str, expr_str)
        }
        Expr::Literal(lit) => match lit {
            Literal::Bool(b) => b.to_string(),
            Literal::Number(n) => n.to_string(),
            Literal::String(s) => format!("\"{}\"", s),
            Literal::Date(d) => format!("'{}'", d),
            Literal::Undefined => "undefined".to_string(),
            Literal::Null => "null".to_string(),
        },
        Expr::Path(name) => name.as_str().to_string(),
        Expr::Field { base, field } => {
            format!("{}.{}", expr_to_string(ExprId::from_idx(*base), body), field.as_str())
        }
        Expr::Index { base, index } => {
            format!(
                "{}[{}]",
                expr_to_string(ExprId::from_idx(*base), body),
                expr_to_string(ExprId::from_idx(*index), body)
            )
        }
        Expr::Call { callee, args } => {
            let callee_str = expr_to_string(ExprId::from_idx(*callee), body);
            let args_str = args
                .iter()
                .map(|arg| expr_to_string(ExprId::from_idx(*arg), body))
                .collect::<Vec<_>>()
                .join(",");
            format!("{}({})", callee_str, args_str)
        }
        Expr::Ternary { condition, then_expr, else_expr } => {
            format!(
                "?({},{},{})",
                expr_to_string(ExprId::from_idx(*condition), body),
                expr_to_string(ExprId::from_idx(*then_expr), body),
                expr_to_string(ExprId::from_idx(*else_expr), body)
            )
        }
        Expr::New { type_name, args } => {
            let type_str = type_name.as_ref().map(|t| t.as_str()).unwrap_or("?");
            let args_str = args
                .iter()
                .map(|arg| expr_to_string(ExprId::from_idx(*arg), body))
                .collect::<Vec<_>>()
                .join(",");
            format!("new({}({}))", type_str.fold_lower(), args_str)
        }
        Expr::MethodCall { receiver, method, args } => {
            let receiver_str = expr_to_string(ExprId::from_idx(*receiver), body);
            let args_str = args
                .iter()
                .map(|arg| expr_to_string(ExprId::from_idx(*arg), body))
                .collect::<Vec<_>>()
                .join(",");
            format!("{}.{}({})", receiver_str, method.as_str().fold_lower(), args_str)
        }
        Expr::Array(elements) => {
            let elements_str = elements
                .iter()
                .map(|elem| expr_to_string(ExprId::from_idx(*elem), body))
                .collect::<Vec<_>>()
                .join(",");
            format!("[{}]", elements_str)
        }
        Expr::Await { expr } => {
            format!("await({})", expr_to_string(ExprId::from_idx(*expr), body))
        }
        Expr::Missing => "<missing>".to_string(),
    }
}

fn is_statement_expr(expr_id: ExprId, body: &Body, _source_map: &BodySourceMap) -> bool {
    for stmt_id in body.body_stmts() {
        let stmt = body.stmt(stmt_id);
        match stmt {
            hir::Stmt::Expr(expr) if ExprId::from_idx(*expr) == expr_id => {
                return true;
            }
            hir::Stmt::Assign { value, .. } if ExprId::from_idx(*value) == expr_id => {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn check_body_exprs(
    body: &Body,
    source_map: &BodySourceMap,
    diagnostics: &mut Vec<Diagnostic<LocalRange>>,
    code: DiagnosticCode,
    ctx: &BodyContext,
) {
    for (expr_id, expr) in body.exprs_iter() {
        if let Expr::BinaryOp { lhs, rhs, op } = expr {
            check_binary_expr_hir(
                expr_id,
                ExprId::from_idx(*lhs),
                ExprId::from_idx(*rhs),
                *op,
                body,
                source_map,
                diagnostics,
                code,
                ctx,
            );
        }
    }
}

#[allow(clippy::too_many_arguments, reason = "HIR binary-expression check needs all inputs")]
fn check_binary_expr_hir(
    expr_id: ExprId,
    lhs: ExprId,
    rhs: ExprId,
    op: BinaryOp,
    body: &Body,
    source_map: &BodySourceMap,
    diagnostics: &mut Vec<Diagnostic<LocalRange>>,
    code: DiagnosticCode,
    ctx: &BodyContext,
) {
    if op == BinaryOp::Eq && is_statement_expr(expr_id, body, source_map) {
        return;
    }

    if matches!(op, BinaryOp::Add | BinaryOp::Mul) {
        return;
    }

    if matches!(op, BinaryOp::And | BinaryOp::Or) {
        if !is_nested_in_logical_chain(expr_id, op, body) {
            check_logical_chain_hir(expr_id, op, body, source_map, diagnostics, code, ctx);
        }
        return;
    }

    if are_exprs_semantically_equal(lhs, rhs, body, source_map) {
        if op == BinaryOp::Div && is_popular_division_hir(lhs, body, ctx) {
            return;
        }

        let Some(range) = source_map.expr_range(expr_id) else {
            return;
        };

        let op_text = match op {
            BinaryOp::Eq => "=",
            BinaryOp::Neq => "<>",
            BinaryOp::Lt => "<",
            BinaryOp::Le => "<=",
            BinaryOp::Gt => ">",
            BinaryOp::Ge => ">=",
            BinaryOp::Sub => "-",
            BinaryOp::Div => "/",
            BinaryOp::Mod => "%",
            _ => "?",
        };

        let lhs_text = expr_to_string(lhs, body);

        diagnostics.push(Diagnostic {
            code,
            message: format!(
                "Одинаковые выражения '{}' с обеих сторон оператора '{}'",
                lhs_text, op_text
            ),
            severity: ctx.severity(code),
            range,
            tags: ctx.tags(code),
            fixes: vec![],
        });
    }
}

fn is_popular_division_hir(expr_id: ExprId, body: &Body, ctx: &BodyContext) -> bool {
    let popular_divisors = ctx
        .config
        .get_string_param(DiagnosticCode::IdenticalExpressions, "popularDivisors")
        .unwrap_or_else(|| "60, 1024".to_string());

    if popular_divisors.trim().is_empty() {
        return false;
    }

    let divisors: HashSet<String> =
        popular_divisors.split(',').map(|s| s.trim().to_string()).collect();

    let expr = body.expr(expr_id);
    if let Expr::Literal(Literal::Number(n)) = expr {
        let text = n.to_string();
        if divisors.contains(&text) {
            return true;
        }
    }

    false
}

fn is_nested_in_logical_chain(expr_id: ExprId, op: BinaryOp, body: &Body) -> bool {
    // An awaited `И`/`ИЛИ` starts its own boundary and is not flattened into an outer chain.
    if body.is_await_expression(expr_id.to_idx()) {
        return false;
    }
    for (_parent_id, parent_expr) in body.exprs_iter() {
        if let Expr::BinaryOp { lhs, rhs, op: parent_op } = parent_expr {
            if parent_op == &op
                && (ExprId::from_idx(*lhs) == expr_id || ExprId::from_idx(*rhs) == expr_id)
            {
                return true;
            }
        }
    }
    false
}

fn check_logical_chain_hir(
    root_expr_id: ExprId,
    chain_op: BinaryOp,
    body: &Body,
    source_map: &BodySourceMap,
    diagnostics: &mut Vec<Diagnostic<LocalRange>>,
    code: DiagnosticCode,
    ctx: &BodyContext,
) {
    let mut operands = Vec::new();
    collect_logical_chain_hir(root_expr_id, chain_op, body, true, &mut operands);

    let allow_swap = !body.is_torn_expression(root_expr_id);
    let mut seen: FxHashMap<u64, Vec<ExprId>> = FxHashMap::default();
    let mut duplicate = None;

    for &operand in &operands {
        let Some(hash) = hash_chain_operand(operand, body, source_map, allow_swap) else {
            continue;
        };
        let bucket = seen.entry(hash).or_default();
        if bucket
            .iter()
            .any(|&earlier| chain_operands_equal(earlier, operand, body, source_map, allow_swap))
        {
            duplicate = Some(operand);
            break;
        }
        bucket.push(operand);
    }

    if let Some(duplicate) = duplicate {
        let dup_text = expr_to_string(duplicate, body);
        if let Some(range) = source_map.expr_range(root_expr_id) {
            let op_text = match chain_op {
                BinaryOp::And => "И",
                BinaryOp::Or => "ИЛИ",
                _ => "?",
            };

            diagnostics.push(Diagnostic {
                code,
                message: format!(
                    "Повторяющееся выражение '{}' в цепочке оператора '{}'",
                    dup_text, op_text
                ),
                severity: ctx.severity(code),
                range,
                tags: ctx.tags(code),
                fixes: vec![],
            });
        }
    }
}

fn collect_logical_chain_hir(
    expr_id: ExprId,
    chain_op: BinaryOp,
    body: &Body,
    is_root: bool,
    operands: &mut Vec<ExprId>,
) {
    if !is_root && body.is_await_expression(expr_id.to_idx()) {
        operands.push(expr_id);
        return;
    }

    let expr = body.expr(expr_id);

    if let Expr::BinaryOp { lhs, rhs, op } = expr {
        if op == &chain_op {
            collect_logical_chain_hir(ExprId::from_idx(*lhs), chain_op, body, false, operands);
            collect_logical_chain_hir(ExprId::from_idx(*rhs), chain_op, body, false, operands);
            return;
        }
    }

    operands.push(expr_id);
}

fn normalize_text(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .trim_matches(|c| c == '(' || c == ')')
        .to_string()
}

fn check_preprocessor_split_expressions(
    ctx: &BodyContext,
    diagnostics: &mut Vec<Diagnostic<LocalRange>>,
    code: DiagnosticCode,
) {
    for node in ctx.nodes() {
        if node.kind() != SyntaxKind::ASSIGN_STMT {
            continue;
        }

        let Some(next_sibling) = node.next_sibling() else {
            continue;
        };

        if !matches!(next_sibling.kind(), SyntaxKind::PRE_REGION_DIR | SyntaxKind::PRE_IF_DIR) {
            continue;
        }

        if !has_split_logical_operator(&next_sibling) {
            let mut found_split = false;
            let mut current_sibling = next_sibling.next_sibling();
            while let Some(sibling) = current_sibling {
                if sibling.kind() == SyntaxKind::CALL_STMT {
                    if has_split_logical_operator(&sibling) {
                        found_split = true;
                        break;
                    }
                    current_sibling = sibling.next_sibling();
                } else {
                    break;
                }
            }
            if !found_split {
                continue;
            }
        }

        let Some(assign_rhs) = extract_assign_rhs(&node) else {
            continue;
        };

        let mut all_operands = vec![normalize_text(&assign_rhs)];
        all_operands.extend(extract_preprocessor_operands(&next_sibling));

        let mut current_sibling = next_sibling.next_sibling();
        while let Some(sibling) = current_sibling {
            if sibling.kind() == SyntaxKind::CALL_STMT {
                all_operands.extend(extract_preprocessor_operands(&sibling));
                current_sibling = sibling.next_sibling();
            } else {
                break;
            }
        }

        if all_operands.len() < 2 {
            continue;
        }

        let mut seen = HashSet::new();
        for operand in &all_operands {
            if !seen.insert(operand.clone()) {
                diagnostics.push(Diagnostic {
                    code,
                    message: format!(
                        "Повторяющееся выражение '{}' в выражении, разбитом препроцессорной директивой",
                        operand
                    ),
                    severity: ctx.severity(code),
                    range: ctx.range_of(&node),
                    tags: ctx.tags(code),
                    fixes: vec![],
                });
                break;
            }
        }
    }
}

fn has_split_logical_operator(node: &SyntaxNode) -> bool {
    for descendant in node.descendants() {
        if descendant.kind() == SyntaxKind::ERROR {
            for token in descendant.children_with_tokens() {
                if let Some(token) = token.as_token() {
                    if matches!(token.kind(), SyntaxKind::KW_OR | SyntaxKind::KW_AND) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn extract_assign_rhs(assign_stmt: &SyntaxNode) -> Option<String> {
    for child in assign_stmt.children() {
        if child.kind() == SyntaxKind::EXPR {
            return Some(child.text().to_string());
        }
    }
    None
}

fn extract_preprocessor_operands(prep_dir: &SyntaxNode) -> Vec<String> {
    let mut operands = Vec::new();

    fn collect_all_operands(node: &SyntaxNode, operands: &mut Vec<String>) {
        if node.kind() == SyntaxKind::CALL_STMT {
            let expr_text: String = node
                .descendants()
                .filter(|n| n.kind() != SyntaxKind::ERROR)
                .filter(|n| matches!(n.kind(), SyntaxKind::LITERAL | SyntaxKind::IDENT))
                .map(|n| n.text().to_string())
                .collect::<Vec<_>>()
                .join("");

            if !expr_text.is_empty() {
                operands.push(normalize_text(&expr_text));
            }
        }

        if matches!(node.kind(), SyntaxKind::LITERAL | SyntaxKind::IDENT) {
            operands.push(normalize_text(&node.text().to_string()));
        }

        for child in node.children() {
            collect_all_operands(&child, operands);
        }
    }

    collect_all_operands(prep_dir, &mut operands);

    let mut seen = HashSet::new();
    operands.into_iter().filter(|op| seen.insert(op.clone())).collect()
}

#[cfg(test)]
mod tests {
    use super::check_body;
    use crate::test_utils::check_body_diagnostic;
    #[test]
    fn test_identical_comparison() {
        let code = r#"
Функция Тест()
    Если x = x Тогда
        Возврат Истина;
    КонецЕсли;
    Возврат Ложь;
КонецФункции
"#;

        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 1, "Expected 1 diagnostic, found {}", diagnostics.len());
        assert!(diagnostics[0].message.contains("x"));
    }

    #[test]
    fn test_different_expressions() {
        let code = r#"
Функция Тест()
    Если x = y Тогда
        Возврат Истина;
    КонецЕсли;
    Возврат Ложь;
КонецФункции
"#;

        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 0);
    }

    #[test]
    fn test_identical_arithmetic() {
        let code = r#"
Процедура Тест()
    Результат = a - a;
КонецПроцедуры
"#;

        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].message.contains("-"));
    }

    #[test]
    fn test_addition_multiplication_allowed() {
        let code = r#"
Процедура Тест()
    Результат = x + x;  // OK
    Результат = x * x;  // OK
КонецПроцедуры
"#;

        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 0);
    }

    /// Регистр в BSL не значим, поэтому две записи одного имени — одно выражение.
    /// Цепочка проверяется отдельно от голого имени: её сравнение идёт по звеньям
    /// (`Field` над `Path`), и свёртка регистра нужна на каждом звене.
    #[test]
    fn a_chain_written_in_another_case_is_the_same_expression() {
        let code = "Функция Тест()\n    \
                    Возврат Справочники.Товары.Найти() = сПРАВОЧНИКИ.тОВАРЫ.нАЙТИ();\n\
                    КонецФункции\n";
        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 1, "same expression on both sides: {diagnostics:#?}");

        // Контроль: РАЗНЫЕ имена по-прежнему разные, иначе проверка выше зелена сама
        // по себе.
        let distinct = "Функция Тест()\n    \
                        Возврат Справочники.Товары.Найти() = Справочники.Услуги.Найти();\n\
                        КонецФункции\n";
        assert!(check_body_diagnostic(distinct, check_body).is_empty());
    }

    #[test]
    fn test_logical_chain() {
        let code = r#"
Функция Тест()
    Возврат А И Б И Б;
КонецФункции
"#;

        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(
            diagnostics.len(),
            1,
            "Expected 1 diagnostic for duplicate Б, found {}",
            diagnostics.len()
        );
        assert!(
            diagnostics[0].message.contains("Б"),
            "Message should contain 'Б' (original case from expr_to_string)"
        );
    }

    #[test]
    fn test_fixture_self_assignment_skipped() {
        let code = r#"Функция Проверка()
    Перем1 = Перем1;
    Возврат Истина;
КонецФункции
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 0, "Self-assignment should not be flagged");
    }

    #[test]
    fn test_fixture_identical_neq_triggers() {
        let code = r#"Функция Проверка()
    Если Перем2 <> Перем2 Тогда
        Возврат Истина;
    КонецЕсли;
    Возврат Ложь;
КонецФункции
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 1, "Identical <> should trigger");
        assert!(diagnostics[0].message.contains("<>"));
    }

    #[test]
    fn test_fixture_identical_gt_in_return_triggers() {
        let code = r#"Функция Проверка()
    Возврат Перем3 > Перем3;
КонецФункции
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 1, "Identical > should trigger");
    }

    #[test]
    fn test_fixture_division_triggers_multiplication_skipped() {
        let code = r#"Процедура Проверка()
    Перем4 = Перем5 + Перем5;
    Перем6 = Перем7 / Перем7;
КонецПроцедуры
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 1, "/ triggers, + does not");
        assert!(diagnostics[0].message.contains("/"));
    }

    #[test]
    fn test_fixture_identical_complex_expr_eq_triggers() {
        let code = r#"Функция Проверка()
    Если (Перем8 + Перем9 + Перем10) = (Перем8 + Перем9 + Перем10) Тогда
        Возврат Истина;
    КонецЕсли;
    Возврат Ложь;
КонецФункции
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 1, "Identical complex expressions should trigger");
    }

    #[test]
    fn test_fixture_identical_neq_in_return_triggers() {
        let code = r#"Функция Проверка()
    Возврат Перем11 <> Перем11;
КонецФункции
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 1, "Identical <> in return should trigger");
    }

    #[test]
    fn test_fixture_duplicate_in_or_chain_triggers() {
        let code = r#"Функция Проверка()
    Если УсловиеВыполняется() ИЛИ УсловиеВыполняется() ИЛИ УсловиеВтороеВыполняется() Тогда
        Возврат Истина;
    КонецЕсли;
    Возврат Ложь;
КонецФункции
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 1, "Duplicate in OR chain should trigger");
    }

    #[test]
    fn test_fixture_identical_lt_in_return_triggers() {
        let code = r#"Функция Проверка()
    Возврат Перем12 < Перем12;
КонецФункции
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 1, "Identical < should trigger");
    }

    #[test]
    fn test_fixture_duplicate_in_and_chain_triggers() {
        let code = r#"Функция Проверка()
    Если (Перем13 = 0) И (Перем13 = 0) Тогда
        Возврат Истина;
    КонецЕсли;
    Возврат Ложь;
КонецФункции
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 1, "Duplicate in AND chain should trigger");
    }

    #[test]
    fn test_fixture_duplicate_and_in_return_triggers() {
        let code = r#"Функция Проверка()
    Возврат Перем14 И Перем15 И Перем15;
КонецФункции
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 1, "Duplicate И in return chain should trigger");
    }

    #[test]
    fn test_fixture_subtraction_triggers_multiplication_skipped() {
        let code = r#"Процедура Проверка()
    Результат = Перем16 - Перем16;
    Результат = Результат * Результат;
КонецПроцедуры
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 1, "- triggers, * does not");
        assert!(diagnostics[0].message.contains("-"));
    }

    #[test]
    fn test_fixture_mixed_and_or_no_duplicates() {
        let code = r#"Функция Проверка()
    Возврат Перем18 И Перем19 ИЛИ Перем18 И Перем20;
КонецФункции
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 0, "No duplicates in mixed И/ИЛИ chain");
    }

    #[test]
    fn test_fixture_module_level_complex_and_in_or() {
        let code = r#"
Б = 0;
С = (А = 1) И (Б = 1) ИЛИ (А = 1) И (Б = 1);
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 1, "Duplicate AND in OR chain at module level");
    }

    #[test]
    fn test_fixture_module_level_or_duplicate() {
        let code = r#"
Если А = 1 ИЛИ А = 1 Тогда
    Б = 1;
КонецЕсли;
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 1, "Duplicate А = 1 in module-level OR");
    }

    #[test]
    fn test_fixture_module_level_transitive_or() {
        let code = r#"
ИначеЕсли 1 = А ИЛИ А = 1 Тогда
    Б = 11;
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 1, "Transitive 1=А vs А=1 in OR chain");
    }

    #[test]
    fn test_fixture_chained_assignment_duplicate() {
        let code = r#"
Б = А = 12 ИЛИ А = 13 ИЛИ А = 12;
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 1, "Duplicate А = 12 in chained OR");
    }

    #[test]
    fn test_fixture_preprocessor_region_duplicate() {
        let code = r#"
Результат = Истина
#Область ЕщеОднаОбласть
 ИЛИ Истина;
#КонецОбласти
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 1, "Duplicate across #Область should trigger");
    }

    #[test]
    fn test_fixture_preprocessor_if_duplicate() {
        let code = r#"
Результат = Истина
#Если ВебКлиент Тогда
 ИЛИ Ложь
#Иначе
 ИЛИ ЗначениеВыражения()
#КонецЕсли
 ИЛИ Истина;
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 1, "Истина repeated across #Если should trigger");
    }

    #[test]
    fn test_fixture_preprocessor_no_duplicate() {
        let code = r#"
Результат = ЗначениеВыражения()
#Если ВебКлиент Тогда
 ИЛИ Ложь
#Иначе
 ИЛИ Отказ
#КонецЕсли
 ИЛИ Истина;
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 0, "No duplicates across #Если");
    }

    #[test]
    fn test_simple_or_chain() {
        let code = r#"
Функция Тест()
    Если А = 1 ИЛИ А = 1 Тогда
        Возврат Истина;
    КонецЕсли;
КонецФункции
"#;

        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(
            diagnostics.len(),
            1,
            "Should find duplicate А = 1 in OR chain, found {}",
            diagnostics.len()
        );
    }

    #[test]
    fn test_transitive_comparison() {
        let code = r#"
Функция Тест()
    Если 1 = А ИЛИ А = 1 Тогда
        Возврат Истина;
    КонецЕсли;
КонецФункции
"#;

        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(
            diagnostics.len(),
            1,
            "Should find transitive duplicate (1 = А vs А = 1), found {}",
            diagnostics.len()
        );
    }

    #[test]
    fn test_complex_and_in_or() {
        let code = r#"
С = (А = 1) И (Б = 1) ИЛИ (А = 1) И (Б = 1);
"#;

        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 1, "Should find duplicate AND sub-expression in OR chain");
    }

    #[test]
    fn test_chained_assignment_with_or() {
        let code = r#"
Б = А = 12 ИЛИ А = 13 ИЛИ А = 12;
"#;

        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(
            diagnostics.len(),
            1,
            "Should find duplicate А = 12 in chained assignment with OR"
        );
    }

    #[test]
    fn test_preprocessor_region() {
        let code = r#"
Результат = Истина
#Область Тест
 ИЛИ Истина;
#КонецОбласти
"#;

        let _diagnostics = check_body_diagnostic(code, check_body);
    }

    #[test]
    fn test_preprocessor_if() {
        let code = r#"
Результат = Истина
#Если ВебКлиент Тогда
 ИЛИ Ложь
#Иначе
 ИЛИ ЗначениеВыражения()
#КонецЕсли
 ИЛИ Истина;
"#;

        let _diagnostics = check_body_diagnostic(code, check_body);
    }

    #[test]
    fn a_negative_number_literal_is_not_the_positive_one() {
        let different = "Функция Тест(Х)\n    Возврат Х = 1 ИЛИ Х = -1;\nКонецФункции\n";
        let diagnostics = check_body_diagnostic(different, check_body);
        assert!(diagnostics.is_empty(), "1 and -1 are different literals: {diagnostics:#?}");

        // Контроль: одинаковые отрицательные литералы по-прежнему одинаковы, иначе
        // проверка выше зелена сама по себе.
        let same = "Функция Тест(Х)\n    Возврат Х = -1 ИЛИ Х = -1;\nКонецФункции\n";
        assert_eq!(check_body_diagnostic(same, check_body).len(), 1);
    }

    fn reported(expression: &str) -> usize {
        let code = format!("Функция Тест(А, Б)\n    Возврат {expression};\nКонецФункции\n");
        check_body_diagnostic(&code, check_body).len()
    }

    #[test]
    fn a_chain_of_conditions_that_only_look_alike_is_silent() {
        for expression in [
            r#"А = "" ИЛИ А = " ""#,
            r#"А = "y" ИЛИ А = "Y""#,
            "(А + Б) * 2 > 5 ИЛИ А + Б * 2 > 5",
            "НЕ (А = 1 И Б = 1) ИЛИ (НЕ А = 1) И Б = 1",
        ] {
            assert_eq!(reported(expression), 0, "{expression}");
        }
    }

    #[test]
    fn a_repeated_condition_is_found_in_any_spelling() {
        for expression in [
            r#"А = "" ИЛИ а  =  """#,
            r#"А = "y" ИЛИ "y" = А"#,
            "А <> Б И Б <> А",
            "А.Готов(1, , Б) ИЛИ А.ГОТОВ(1,,Б)",
            "ТипЗнч(А) = Тип(\"Число\") ИЛИ Б ИЛИ ТипЗнч(А) = Тип(\"Число\")",
            "(А + Б) * 2 > 5 ИЛИ (А + Б) * 2 > 5",
            "Шаг(А) = 1 ИЛИ 1 = Шаг(А)",
        ] {
            assert_eq!(reported(expression), 1, "{expression}");
        }
    }

    #[test]
    fn await_flag_is_distinguished_from_plain_expression() {
        for expression in [
            "((Ждать Р) = 1) <> (1 = Р)",
            "Р ИЛИ Ждать Р",
            "Р = Неопределено ИЛИ (Ждать Р) = Неопределено",
            "Р = Неопределено ИЛИ Ждать Р = Неопределено ИЛИ Б",
            "Ф(Р, Ждать) ИЛИ Ф(Р, )",
        ] {
            let code =
                format!("Асинх Функция Тест(Р, Б)\n    Возврат {expression};\nКонецФункции\n");
            assert_eq!(check_body_diagnostic(&code, check_body).len(), 0, "{expression}");
        }
        for same in ["(Ждать Р) ИЛИ (Ждать Р)", "Ждать (Р ИЛИ Р)"] {
            let code = format!("Асинх Функция Тест(Р)\n    Возврат {same};\nКонецФункции\n");
            assert_eq!(check_body_diagnostic(&code, check_body).len(), 1, "{same}");
        }
    }

    #[test]
    fn swapped_comparison_respects_call_order_and_nesting() {
        let code = r#"
Функция Тест(Н, Флаг)
    Возврат (Сейчас(Н) = Шаг(Н) И Флаг) ИЛИ (Шаг(Н) = Сейчас(Н) И Флаг);
КонецФункции
"#;
        assert_eq!(check_body_diagnostic(code, check_body).len(), 0);
        for expression in [
            "Сейчас(А) = Шаг(А) ИЛИ Шаг(А) = Сейчас(А)",
            "А = Шаг(А) ИЛИ Шаг(А) = А",
            "(А = \"Код\"\n \"1\" И Б) ИЛИ (\"Код\"\n \"2\" = А И Б)",
            "(А = 9007199254740992 И Б) ИЛИ (9007199254740993 = А И Б)",
        ] {
            assert_eq!(reported(expression), 0, "{expression}");
        }
    }

    #[test]
    fn missing_recovery_nodes_outside_arg_lists_are_not_identical() {
        for expression in ["А[] <> А[]", "() = ()", "А = 1 ИЛИ () ИЛИ ()"] {
            assert_eq!(reported(expression), 0, "{expression}");
        }
    }

    #[test]
    fn torn_preprocessor_comparisons_are_not_reported_as_duplicates() {
        for op in ["<>", "ИЛИ"] {
            let code = format!(
                "Функция Тест(А, Б, В, Г)\n    Возврат (\n#Если ВебКлиент Тогда\n        А\n#Иначе\n        Б\n#КонецЕсли\n        = Г) {op} (Г =\n#Если ТонкийКлиент Тогда\n        А\n#Иначе\n        В\n#КонецЕсли\n        );\nКонецФункции\n"
            );
            assert_eq!(check_body_diagnostic(&code, check_body).len(), 0, "{op}");
        }
    }

    #[test]
    fn long_distinct_logical_chain_stays_silent() {
        let chain =
            (0..500).map(|i| format!("А.Данные.Код = {i}")).collect::<Vec<_>>().join(" ИЛИ ");
        assert_eq!(reported(&chain), 0);
        let broken = vec!["А[]"; 200].join(" ИЛИ ");
        assert_eq!(reported(&broken), 0);
    }
}
