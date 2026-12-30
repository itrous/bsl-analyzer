use syntax::{SyntaxKind, SyntaxNode, TextSize};

use super::FormattingConfig;

pub fn needs_space_before(kind: SyntaxKind, config: &FormattingConfig) -> bool {
    match kind {
        SyntaxKind::PLUS
        | SyntaxKind::MINUS
        | SyntaxKind::STAR
        | SyntaxKind::SLASH
        | SyntaxKind::PERCENT
        | SyntaxKind::LT
        | SyntaxKind::LE
        | SyntaxKind::GT
        | SyntaxKind::GE
        | SyntaxKind::NEQ => config.space_around_binary_ops,

        SyntaxKind::EQ => config.space_around_assignment,

        SyntaxKind::KW_AND | SyntaxKind::KW_OR => true,

        _ => false,
    }
}

pub fn needs_space_after(kind: SyntaxKind, config: &FormattingConfig) -> bool {
    match kind {
        SyntaxKind::COMMA => config.space_after_comma,

        SyntaxKind::PLUS
        | SyntaxKind::MINUS
        | SyntaxKind::STAR
        | SyntaxKind::SLASH
        | SyntaxKind::PERCENT
        | SyntaxKind::LT
        | SyntaxKind::LE
        | SyntaxKind::GT
        | SyntaxKind::GE
        | SyntaxKind::NEQ => config.space_around_binary_ops,

        SyntaxKind::EQ => config.space_around_assignment,

        SyntaxKind::KW_AND | SyntaxKind::KW_OR => true,

        SyntaxKind::KW_IF
        | SyntaxKind::KW_ELSIF
        | SyntaxKind::KW_WHILE
        | SyntaxKind::KW_FOR
        | SyntaxKind::KW_RETURN
        | SyntaxKind::KW_VAR
        | SyntaxKind::KW_NEW
        | SyntaxKind::KW_NOT
        | SyntaxKind::KW_IN
        | SyntaxKind::KW_TO
        | SyntaxKind::KW_EACH => true,

        _ => false,
    }
}

pub fn forbids_space_before(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::COMMA
            | SyntaxKind::SEMICOLON
            | SyntaxKind::R_PAREN
            | SyntaxKind::R_BRACKET
            | SyntaxKind::DOT
            | SyntaxKind::L_BRACKET
    )
}

pub fn forbids_space_after(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::L_PAREN | SyntaxKind::L_BRACKET | SyntaxKind::DOT | SyntaxKind::TILDE
    )
}

pub(super) fn forbids_space_before_paren(prev_kind: SyntaxKind) -> bool {
    matches!(
        prev_kind,
        SyntaxKind::IDENT
            | SyntaxKind::KW_NEW
            | SyntaxKind::R_PAREN
            | SyntaxKind::R_BRACKET
            | SyntaxKind::KW_EXECUTE
    )
}

/// Tokens whose trailing space is governed by a boolean `FormattingConfig` option
/// (`space_after_comma`, `space_around_assignment`, `space_around_binary_ops`).
pub(super) fn is_configurable_space_after(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::COMMA
            | SyntaxKind::EQ
            | SyntaxKind::PLUS
            | SyntaxKind::MINUS
            | SyntaxKind::STAR
            | SyntaxKind::SLASH
            | SyntaxKind::PERCENT
            | SyntaxKind::LT
            | SyntaxKind::LE
            | SyntaxKind::GT
            | SyntaxKind::GE
            | SyntaxKind::NEQ
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SignRole {
    Binary,
    Unary,
    /// shortcut: opaque extension/preprocessor blocks (`#Вставка`/`#Удаление`/`PRE_TORN_IF_PART`),
    /// syntax-error recovery (`ERROR`), and torn expression tails parsed as `CALL_STMT` starting
    /// at `+`/`-` lack a complete expression tree; preserve existing spacing around the sign
    /// instead of guessing from flat tokens.
    Ambiguous,
}

/// Classifies `+`/`-` purely from the CST parent built by the parser.
pub(super) fn classify_sign(
    kind: SyntaxKind,
    parent: &SyntaxNode,
    sign_start: TextSize,
) -> Option<SignRole> {
    if !matches!(kind, SyntaxKind::PLUS | SyntaxKind::MINUS) {
        return None;
    }
    Some(match parent.kind() {
        // Binary `+`/`-` in parsed expressions always sit directly under `BINARY_EXPR`.
        SyntaxKind::BINARY_EXPR => SignRole::Binary,
        // Signed literals in annotations (`&Аннотация(-1)`) sit directly under `ANNOTATION_PARAM`.
        SyntaxKind::ANNOTATION_PARAM => SignRole::Unary,
        // Unary `+`/`-` in parsed expressions sit directly under `EXPR` (the parser builds
        // `UNARY_EXPR` only for `Не`/`Not`). A valid `CALL_STMT` never starts with `+`/`-`, so
        // a sign at the start of an enclosing `CALL_STMT` is a torn expression continuation tail
        // whose binary/unary role is ambiguous.
        SyntaxKind::EXPR => {
            let at_torn_call_stmt_start = parent.ancestors().skip(1).any(|anc| {
                anc.kind() == SyntaxKind::CALL_STMT && anc.text_range().start() == sign_start
            });
            if at_torn_call_stmt_start {
                SignRole::Ambiguous
            } else {
                SignRole::Unary
            }
        }
        _ => SignRole::Ambiguous,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_needs_space() {
        let config = FormattingConfig::default();
        assert!(needs_space_before(SyntaxKind::PLUS, &config));
        assert!(needs_space_after(SyntaxKind::COMMA, &config));
        assert!(!needs_space_before(SyntaxKind::COMMA, &config));
    }

    #[test]
    fn test_forbids_space() {
        assert!(forbids_space_before(SyntaxKind::COMMA));
        assert!(forbids_space_before(SyntaxKind::R_PAREN));
        assert!(forbids_space_after(SyntaxKind::L_PAREN));
        assert!(forbids_space_after(SyntaxKind::DOT));
    }
}
