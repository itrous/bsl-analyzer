//! What an expression says about a query text: the holder it lives in (`Текст`, `Запрос.Текст`),
//! the argument of `Новый Запрос(...)` and the pieces whose value the source fixes.
//!
//! Shared by the detection of texts assembled at run time ([`crate::dynamic_query`]) and by the
//! joining of appended texts ([`crate::query_append`]), so that both read a body the same way.

use intern::NormName;
use stdx::case::CaseExt;

use crate::{
    body::Body,
    hir::{Expr, ExprIdx, Literal},
    name::Name,
};

/// The folded path of a variable or a property, outermost owner first.
pub(crate) type PathKey = Vec<NormName>;

pub(crate) fn expr_path_key(body: &Body, idx: ExprIdx) -> Option<PathKey> {
    let mut parts = Vec::new();
    let mut cur = idx;
    loop {
        match body.expr_idx(cur) {
            Expr::Path(name) => {
                parts.push(NormName::intern(name.as_str()));
                parts.reverse();
                return Some(parts);
            }
            Expr::Field { base, field } => {
                parts.push(NormName::intern(field.as_str()));
                cur = *base;
            }
            _ => return None,
        }
    }
}

fn is_query_type_name(name: &str) -> bool {
    matches!(name.fold_lower().as_str(), "запрос" | "query")
}

pub(crate) fn is_text_property(name: &Name) -> bool {
    matches!(name.as_str().fold_lower().as_str(), "текст" | "text")
}

pub(crate) fn is_query_new(body: &Body, type_name: Option<&Name>, args: &[ExprIdx]) -> bool {
    match type_name {
        Some(name) => is_query_type_name(name.as_str()),
        None => args.first().is_some_and(|&first| {
            matches!(body.expr_idx(first), Expr::Literal(Literal::String(s)) if is_query_type_name(s))
        }),
    }
}

pub(crate) fn query_constructor_text_arg(
    body: &Body,
    type_name: Option<&Name>,
    args: &[ExprIdx],
) -> Option<ExprIdx> {
    if !is_query_new(body, type_name, args) {
        return None;
    }
    if type_name.is_some() {
        args.first().copied()
    } else {
        args.get(1).copied()
    }
}

/// The text of a string literal or of a line-break or tab constant of `Символы`.
pub(crate) fn static_text(body: &Body, idx: ExprIdx) -> Option<&str> {
    match body.expr_idx(idx) {
        Expr::Literal(Literal::String(text)) => Some(text.as_str()),
        Expr::Field { base, field } => {
            let Expr::Path(owner) = body.expr_idx(*base) else { return None };
            if !matches!(owner.as_str().fold_lower().as_str(), "символы" | "chars") {
                return None;
            }
            match field.as_str().fold_lower().as_str() {
                "пс" | "lf" => Some("\n"),
                "вк" | "cr" => Some("\r"),
                "таб" | "tab" => Some("\t"),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Whether `idx` is a static string literal or `+`-chain of static string literals and
/// `Символы` whitespace constants.
pub(crate) fn is_static_string_expr(body: &Body, idx: ExprIdx) -> bool {
    match body.expr_idx(idx) {
        crate::hir::Expr::BinaryOp { lhs, rhs, op: crate::hir::BinaryOp::Add } => {
            is_static_string_expr(body, *lhs) && is_static_string_expr(body, *rhs)
        }
        _ => static_text(body, idx).is_some(),
    }
}

/// Incremental SDBL lexical tail state tracking whether a query prefix currently ends inside
/// an unclosed `//` comment, unclosed string literal, or unclosed `{...}` query-extension
/// block (including a trailing `/` that would start `//` if followed by `/`).
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct LexTailState {
    open_comment: bool,
    in_string: bool,
    pending_slash: bool,
    brace_depth: u16,
}

impl LexTailState {
    pub(crate) fn of(text: &str) -> Self {
        let mut state = Self::default();
        state.advance(text);
        state
    }

    pub(crate) fn advance(&mut self, piece: &str) {
        for byte in piece.bytes() {
            if self.open_comment {
                if byte == b'\n' {
                    self.open_comment = false;
                }
                continue;
            }
            if self.in_string {
                if byte == b'"' {
                    self.in_string = false;
                }
                continue;
            }
            if byte == b'/' {
                if self.pending_slash {
                    self.open_comment = true;
                    self.pending_slash = false;
                } else {
                    self.pending_slash = true;
                }
                continue;
            }
            self.pending_slash = false;
            match byte {
                b'"' => self.in_string = true,
                b'{' => self.brace_depth = self.brace_depth.saturating_add(1),
                b'}' => self.brace_depth = self.brace_depth.saturating_sub(1),
                _ => {}
            }
        }
    }

    pub(crate) fn is_open(self) -> bool {
        self.open_comment || self.in_string || self.brace_depth > 0
    }
}
