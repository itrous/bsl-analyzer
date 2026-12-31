//! Predicates the query language accepts and the platform fails to execute: a positive `В (...)`
//! in the left operand of another predicate.
//!
//! `СхемаЗапроса` takes such a text, and `Запрос.Выполнить()` ends with «Ошибка SDBL», with or
//! without parentheses around the inner predicate (measured on the client-server platform 8.3).
//! The check follows the measured boundaries and stays silent beyond them. It reads the
//! syntax, because the lowered tree no longer tells `В ИЕРАРХИИ` from `В`.

use syntax::{SyntaxKind, SyntaxNode};
use text_size::TextRange;

use super::expr::has_direct_token;

/// Ranges of every first failing chained-`IN` predicate anywhere inside `root`.
///
/// Walks the entire syntax subtree (including nested queries inside unlowered `JOIN` clauses and
/// tail clauses outside `SDBL_QUERY`) so both lowering and `ide-db` span tracking share one
/// definition of the reported ranges.
pub fn chained_in_predicate_ranges(root: &SyntaxNode) -> Vec<TextRange> {
    let mut ranges = Vec::new();
    for node in root.descendants() {
        // Of a chain only the first failing pair is reported: the rest rests on it.
        if chained_in(&node).is_some_and(|inner| chained_in(&inner).is_none()) {
            ranges.push(syntax::ast_utils::tight_text_range(&node));
        }
    }
    ranges
}

/// The positive `В (...)` that makes `predicate` fail when the query runs.
fn chained_in(predicate: &SyntaxNode) -> Option<SyntaxNode> {
    if !is_complete_predicate(predicate) {
        return None;
    }
    let through_true_equality = match predicate.kind() {
        SyntaxKind::SDBL_IN_EXPR | SyntaxKind::SDBL_IN_HIERARCHY_EXPR => true,
        SyntaxKind::SDBL_BETWEEN_EXPR => false,
        _ => return None,
    };
    let mut operand = predicate.first_child()?;
    loop {
        let next = match operand.kind() {
            SyntaxKind::SDBL_IN_EXPR => {
                return (is_complete_predicate(&operand)
                    && !has_direct_token(&operand, SyntaxKind::KW_NOT))
                .then_some(operand);
            }
            // `(...).Поле` is a value read from the parentheses, not the condition in them.
            SyntaxKind::SDBL_PAREN_EXPR => {
                (!has_direct_token(&operand, SyntaxKind::DOT)).then(|| operand.first_child())?
            }
            // On 1C 8.3, `= ИСТИНА` folds back to its other operand (`IN (...)`), whereas `= ЛОЖЬ`
            // folds to `NOT IN` and non-literal comparisons stay as comparisons and execute.
            SyntaxKind::SDBL_COMPARISON_EXPR
                if through_true_equality && has_direct_token(&operand, SyntaxKind::EQ) =>
            {
                let mut children = operand.children();
                let lhs = children.next()?;
                let rhs = children.next()?;
                if children.next().is_some() {
                    return None;
                }
                if is_true_literal(&rhs) {
                    Some(lhs)
                } else if is_true_literal(&lhs) {
                    Some(rhs)
                } else {
                    None
                }
            }
            // Every expression is wrapped in one node per precedence level.
            SyntaxKind::SDBL_LOGICAL_OR_EXPR
            | SyntaxKind::SDBL_LOGICAL_AND_EXPR
            | SyntaxKind::SDBL_ADDITIVE_EXPR
            | SyntaxKind::SDBL_MULTIPLICATIVE_EXPR
                if operand.children().nth(1).is_none() =>
            {
                operand.first_child()
            }
            _ => None,
        };
        operand = next?;
    }
}

/// Recovery nodes emitted by the SDBL parser without their mandatory right-hand side already
/// fail to parse and must not be reported as runtime-only SDBL errors.
fn is_complete_predicate(node: &SyntaxNode) -> bool {
    if node.descendants().any(|c| matches!(c.kind(), SyntaxKind::ERROR | SyntaxKind::SDBL_ERROR)) {
        return false;
    }
    match node.kind() {
        SyntaxKind::SDBL_IN_EXPR | SyntaxKind::SDBL_IN_HIERARCHY_EXPR => {
            has_direct_token(node, SyntaxKind::L_PAREN)
                && has_direct_token(node, SyntaxKind::R_PAREN)
                && node.children().nth(1).is_some_and(|rhs| !rhs.text_range().is_empty())
        }
        SyntaxKind::SDBL_BETWEEN_EXPR => {
            has_direct_token(node, SyntaxKind::KW_AND)
                && node.children().nth(2).is_some_and(|rhs| !rhs.text_range().is_empty())
        }
        _ => false,
    }
}

fn is_true_literal(node: &SyntaxNode) -> bool {
    let mut current = node.clone();
    loop {
        match current.kind() {
            SyntaxKind::SDBL_LITERAL => {
                let mut tokens = syntax::ast_utils::significant_tokens(&current);
                let Some(tok) = tokens.next() else {
                    return false;
                };
                return tokens.next().is_none()
                    && (tok.kind() == SyntaxKind::KW_TRUE
                        || tok.text().eq_ignore_ascii_case("true")
                        || stdx::case::eq_ignore_case(tok.text(), "истина"));
            }
            SyntaxKind::SDBL_PAREN_EXPR if !has_direct_token(&current, SyntaxKind::DOT) => {
                let Some(child) = current.first_child() else { return false };
                current = child;
            }
            SyntaxKind::SDBL_LOGICAL_OR_EXPR
            | SyntaxKind::SDBL_LOGICAL_AND_EXPR
            | SyntaxKind::SDBL_ADDITIVE_EXPR
            | SyntaxKind::SDBL_MULTIPLICATIVE_EXPR
                if current.children().nth(1).is_none() =>
            {
                let Some(child) = current.first_child() else { return false };
                current = child;
            }
            _ => return false,
        }
    }
}
