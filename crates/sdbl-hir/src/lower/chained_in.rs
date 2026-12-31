//! Predicates the query language accepts and the platform fails to execute: a positive `В (...)`
//! in the left operand of another predicate.
//!
//! `СхемаЗапроса` takes such a text, and `Запрос.Выполнить()` ends with «Ошибка SDBL», with or
//! without parentheses around the inner predicate (measured on the client-server platform 8.3).
//! The check follows the measured boundaries and stays silent beyond them. It reads the
//! syntax, because the lowered tree no longer tells `В ИЕРАРХИИ` from `В`.

use syntax::{Parse, SyntaxKind, SyntaxNode};
use text_size::{TextRange, TextSize};

use super::expr::has_direct_token;
use super::from_clause::unwrap_operand;

/// Indexed parse-error spans for O(log M) overlap checks per candidate predicate.
pub(super) struct ParseErrorIndex {
    merged_non_empty: Vec<TextRange>,
    empty_offsets: Vec<TextSize>,
}

impl ParseErrorIndex {
    pub(super) fn from_ranges(ranges: impl IntoIterator<Item = TextRange>) -> Self {
        let mut non_empty = Vec::new();
        let mut empty_offsets = Vec::new();
        for range in ranges {
            if range.is_empty() {
                empty_offsets.push(range.start());
            } else {
                non_empty.push(range);
            }
        }
        non_empty.sort_unstable_by_key(|r| (r.start(), r.end()));
        let mut merged_non_empty: Vec<TextRange> = Vec::with_capacity(non_empty.len());
        for range in non_empty {
            match merged_non_empty.last_mut() {
                Some(last) if range.start() <= last.end() => {
                    *last = TextRange::new(last.start(), last.end().max(range.end()));
                }
                _ => merged_non_empty.push(range),
            }
        }
        empty_offsets.sort_unstable();
        empty_offsets.dedup();
        Self { merged_non_empty, empty_offsets }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.merged_non_empty.is_empty() && self.empty_offsets.is_empty()
    }

    fn overlaps(&self, range: TextRange) -> bool {
        let idx = self.merged_non_empty.partition_point(|iv| iv.end() <= range.start());
        if self.merged_non_empty.get(idx).is_some_and(|iv| iv.start() < range.end()) {
            return true;
        }
        let eidx = self.empty_offsets.partition_point(|&pos| pos <= range.start());
        self.empty_offsets.get(eidx).is_some_and(|&pos| pos < range.end())
    }
}

/// Ranges of every first failing chained-`IN` predicate anywhere inside `sdbl_ast`.
///
/// Walks the entire syntax tree (including nested queries inside unlowered `JOIN` clauses and
/// tail clauses outside `SDBL_QUERY`) so both lowering and `ide-db` span tracking share one
/// definition of the reported ranges.
pub fn chained_in_predicate_ranges(sdbl_ast: &Parse<SyntaxNode>) -> Vec<TextRange> {
    let root = sdbl_ast.syntax_node();
    let candidates = collect_candidate_ranges(&root);
    if candidates.is_empty() {
        return candidates;
    }
    let error_index = ParseErrorIndex::from_ranges(
        syntax::sdbl_query::collect_query_parse_errors(sdbl_ast)
            .into_iter()
            .map(|(range, _)| range),
    );
    filter_syntax_clean(candidates, &error_index)
}

/// Same as [`chained_in_predicate_ranges`], reusing parse error ranges already indexed for the
/// enclosing package.
pub(super) fn chained_in_predicate_ranges_in_node(
    root: &SyntaxNode,
    parse_errors: &ParseErrorIndex,
) -> Vec<TextRange> {
    let candidates = collect_candidate_ranges(root);
    filter_syntax_clean(candidates, parse_errors)
}

fn collect_candidate_ranges(root: &SyntaxNode) -> Vec<TextRange> {
    let mut ranges = Vec::new();
    for node in root.descendants() {
        // Of a chain only the first failing pair is reported: the rest rests on it.
        if chained_in(&node).is_some_and(|inner| chained_in(&inner).is_none()) {
            ranges.push(syntax::ast_utils::tight_text_range(&node));
        }
    }
    ranges
}

fn filter_syntax_clean(
    candidates: Vec<TextRange>,
    parse_errors: &ParseErrorIndex,
) -> Vec<TextRange> {
    if parse_errors.is_empty() {
        return candidates;
    }
    candidates.into_iter().filter(|&range| !parse_errors.overlaps(range)).collect()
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
    let mut operand = unwrap_operand(&predicate.first_child()?);
    loop {
        match operand.kind() {
            SyntaxKind::SDBL_IN_EXPR => {
                return (has_complete_shape(&operand)
                    && !has_direct_token(&operand, SyntaxKind::KW_NOT))
                .then_some(operand);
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
                operand = if is_true_literal(&rhs) {
                    unwrap_operand(&lhs)
                } else if is_true_literal(&lhs) {
                    unwrap_operand(&rhs)
                } else {
                    return None;
                };
            }
            _ => return None,
        }
    }
}

/// Recovery nodes emitted by the SDBL parser without their mandatory right-hand side already
/// fail to parse and must not be reported as runtime-only SDBL errors.
fn is_complete_predicate(node: &SyntaxNode) -> bool {
    has_complete_shape(node)
        && !node
            .descendants()
            .any(|c| matches!(c.kind(), SyntaxKind::ERROR | SyntaxKind::SDBL_ERROR))
}

fn has_complete_shape(node: &SyntaxNode) -> bool {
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
    let inner = unwrap_operand(node);
    if inner.kind() != SyntaxKind::SDBL_LITERAL {
        return false;
    }
    let mut tokens = syntax::ast_utils::significant_tokens(&inner);
    let Some(tok) = tokens.next() else {
        return false;
    };
    tokens.next().is_none()
        && (tok.kind() == SyntaxKind::KW_TRUE
            || tok.text().eq_ignore_ascii_case("true")
            || stdx::case::eq_ignore_case(tok.text(), "истина"))
}
