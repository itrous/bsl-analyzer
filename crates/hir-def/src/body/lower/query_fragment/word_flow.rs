use lexer::sdbl::is_sdbl_non_alias_keyword;
use syntax::ast_utils::active_children;
use syntax::sdbl_query::{extract_string_literal, ConcatPiece};
use syntax::{SyntaxKind, SyntaxNode};

use super::{collect_operands, constant_piece, is_concatenation, unwrap_down};

// shortcut: caps static suffix tracking at 8 distinct branches and 64 UTF-8 bytes (exceeding the
// longest SDBL keyword); overflow conservatively keeps `right_boundary_open = true`.
const MAX_FLOW_SUFFIXES: usize = 8;
const MAX_FLOW_SUFFIX_BYTES: usize = 64;

/// Static summary of how expressions right of a literal can continue a trailing identifier.
#[derive(Default)]
pub(super) struct WordFlow {
    closed: Vec<String>,
    open: Vec<String>,
    has_delim: bool,
    has_dynamic: bool,
}

impl WordFlow {
    pub(super) fn identity() -> Self {
        Self { open: vec![String::new()], ..Self::default() }
    }

    pub(super) fn has_open(&self) -> bool {
        !self.open.is_empty()
    }

    pub(super) fn is_open_boundary(&self) -> bool {
        self.has_dynamic || !self.closed.is_empty() || self.open.iter().any(|s| !s.is_empty())
    }

    fn push_suffix(dst: &mut Vec<String>, value: String, overflow: &mut bool) {
        if value.len() > MAX_FLOW_SUFFIX_BYTES {
            *overflow = true;
        } else if !dst.contains(&value) {
            if dst.len() < MAX_FLOW_SUFFIXES {
                dst.push(value);
            } else {
                *overflow = true;
            }
        }
    }

    pub(super) fn compose(self, next: WordFlow) -> WordFlow {
        if self.open.is_empty() {
            return self;
        }
        let (mut closed, mut open) = (self.closed, Vec::new());
        let (mut has_delim, mut has_dynamic) =
            (self.has_delim, self.has_dynamic || next.has_dynamic);
        for prefix in &self.open {
            if next.has_delim || next.has_dynamic {
                if prefix.is_empty() {
                    has_delim |= next.has_delim;
                } else {
                    Self::push_suffix(&mut closed, prefix.clone(), &mut has_dynamic);
                }
            }
            for suffix in &next.closed {
                Self::push_suffix(&mut closed, format!("{prefix}{suffix}"), &mut has_dynamic);
            }
            for suffix in &next.open {
                Self::push_suffix(&mut open, format!("{prefix}{suffix}"), &mut has_dynamic);
            }
        }
        WordFlow { closed, open, has_delim, has_dynamic }
    }

    fn union(mut self, other: WordFlow) -> WordFlow {
        self.has_delim |= other.has_delim;
        self.has_dynamic |= other.has_dynamic;
        for suffix in other.closed {
            Self::push_suffix(&mut self.closed, suffix, &mut self.has_dynamic);
        }
        for suffix in other.open {
            Self::push_suffix(&mut self.open, suffix, &mut self.has_dynamic);
        }
        self
    }

    pub(super) fn trailing_word_splits_keyword(&self, value: &str) -> bool {
        let last_word_start = value
            .rfind(|c: char| !(c.is_alphanumeric() || c == '_'))
            .map_or(0, |idx| idx + value[idx..].chars().next().map_or(1, char::len_utf8));
        let last_word = &value[last_word_start..];
        !last_word.is_empty()
            && self
                .closed
                .iter()
                .chain(self.open.iter().filter(|s| !s.is_empty()))
                .any(|suffix| is_sdbl_non_alias_keyword(&format!("{last_word}{suffix}")))
    }
}

pub(super) fn tail_word_flow(operands: &[SyntaxNode]) -> WordFlow {
    let mut flow = WordFlow::identity();
    for operand in operands {
        if !flow.has_open() {
            break;
        }
        flow = flow.compose(expr_word_flow(operand));
    }
    flow
}

fn expr_word_flow(expr: &SyntaxNode) -> WordFlow {
    let expr = unwrap_down(expr);
    if is_concatenation(&expr) {
        let mut inner = Vec::new();
        collect_operands(&expr, &mut inner);
        return tail_word_flow(&inner);
    }
    if expr.kind() == SyntaxKind::TERNARY_EXPR {
        let mut branches = active_children(&expr).skip(1);
        return match (branches.next(), branches.next()) {
            (Some(then_br), Some(else_br)) => {
                expr_word_flow(&then_br).union(expr_word_flow(&else_br))
            }
            _ => WordFlow { has_dynamic: true, ..WordFlow::default() },
        };
    }
    match constant_piece(&expr) {
        Some(ConcatPiece::Char(..)) => WordFlow { has_delim: true, ..WordFlow::default() },
        Some(ConcatPiece::Literal(lit)) => {
            let Some(text) = extract_string_literal(&lit) else {
                return WordFlow { has_dynamic: true, ..WordFlow::default() };
            };
            if text.is_empty() {
                return WordFlow::identity();
            }
            let ident_len: usize = text
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .map(char::len_utf8)
                .sum();
            let mut flow = WordFlow::default();
            if ident_len == 0 {
                flow.has_delim = true;
            } else if ident_len == text.len() {
                WordFlow::push_suffix(&mut flow.open, text, &mut flow.has_dynamic);
            } else {
                WordFlow::push_suffix(
                    &mut flow.closed,
                    text[..ident_len].to_owned(),
                    &mut flow.has_dynamic,
                );
            }
            flow
        }
        None => WordFlow { has_dynamic: true, ..WordFlow::default() },
    }
}
