//! Predicates the query language accepts and the platform fails to execute: a positive `В (...)`
//! in the left operand of another predicate.
//!
//! `СхемаЗапроса` takes such a text, and `Запрос.Выполнить()` ends with «Ошибка SDBL», with or
//! without parentheses around the inner predicate (measured on the client-server platform 8.3).
//! The check follows the measured boundaries and stays silent beyond them. It reads the
//! syntax, because the lowered tree no longer tells `В ИЕРАРХИИ` from `В`.

use syntax::ast::{AstNode, SdblQuery};
use syntax::{SyntaxKind, SyntaxNode, WalkEvent};

use super::context::LoweringContext;
use crate::diagnostics::SdblDiagnostic;

impl LoweringContext<'_> {
    /// Nested queries are skipped: each of them is lowered, and checked, on its own.
    pub(super) fn check_chained_in_predicates(&mut self, query: &SdblQuery) {
        let mut events = query.syntax().preorder();
        while let Some(event) = events.next() {
            let WalkEvent::Enter(node) = event else { continue };
            if node.kind() == SyntaxKind::SDBL_QUERY && node != *query.syntax() {
                events.skip_subtree();
                continue;
            }
            // Of a chain only the first failing pair is reported: the rest rests on it.
            if chained_in(&node).is_some_and(|inner| chained_in(&inner).is_none()) {
                self.diagnostics
                    .push(SdblDiagnostic::ChainedInPredicate { range: node.text_range() });
            }
        }
    }
}

/// The positive `В (...)` that makes `predicate` fail when the query runs.
fn chained_in(predicate: &SyntaxNode) -> Option<SyntaxNode> {
    let through_not_and_equality = match predicate.kind() {
        SyntaxKind::SDBL_IN_EXPR | SyntaxKind::SDBL_IN_HIERARCHY_EXPR => true,
        SyntaxKind::SDBL_BETWEEN_EXPR => false,
        _ => return None,
    };
    let mut operand = predicate.first_child()?;
    loop {
        let steps_into = match operand.kind() {
            SyntaxKind::SDBL_IN_EXPR => {
                return (!has_token(&operand, SyntaxKind::KW_NOT)).then_some(operand);
            }
            // `(...).Поле` is a value read from the parentheses, not the condition in them.
            SyntaxKind::SDBL_PAREN_EXPR => !has_token(&operand, SyntaxKind::DOT),
            SyntaxKind::SDBL_NOT_EXPR => through_not_and_equality,
            SyntaxKind::SDBL_COMPARISON_EXPR => {
                through_not_and_equality && has_token(&operand, SyntaxKind::EQ)
            }
            // Every expression is wrapped in one node per precedence level.
            SyntaxKind::SDBL_LOGICAL_OR_EXPR
            | SyntaxKind::SDBL_LOGICAL_AND_EXPR
            | SyntaxKind::SDBL_ADDITIVE_EXPR
            | SyntaxKind::SDBL_MULTIPLICATIVE_EXPR => operand.children().nth(1).is_none(),
            _ => false,
        };
        if !steps_into {
            return None;
        }
        operand = operand.first_child()?;
    }
}

fn has_token(node: &SyntaxNode, kind: SyntaxKind) -> bool {
    node.children_with_tokens().any(|element| element.kind() == kind)
}
