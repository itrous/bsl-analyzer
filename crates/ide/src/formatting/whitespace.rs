use syntax::SyntaxKind;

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

/// Determines whether `+`/`-` is unary using the CST parent when the parser built an expression
/// node, and falling back to the preceding non-trivia token only inside opaque extension/error
/// directives (`#Вставка`/`#Удаление`/`PRE_TORN_IF_PART`/`ERROR`).
pub(super) fn is_unary_sign(
    kind: SyntaxKind,
    parent_kind: SyntaxKind,
    prev_sig: Option<SyntaxKind>,
    prev_prev_sig: Option<SyntaxKind>,
) -> bool {
    if !matches!(kind, SyntaxKind::PLUS | SyntaxKind::MINUS) {
        return false;
    }
    match parent_kind {
        // Binary `+`/`-` in parsed expressions always sit directly under `BINARY_EXPR`.
        SyntaxKind::BINARY_EXPR => false,
        // Signed literals in annotations (`&Аннотация(-1)`) sit directly under `ANNOTATION_PARAM`.
        SyntaxKind::ANNOTATION_PARAM => true,
        // Unary `+`/`-` in parsed expressions sit directly under `EXPR` (the parser builds
        // `UNARY_EXPR` only for `Не`/`Not`). A torn expression tail after `#КонецВставки`
        // (`Части[0] + Суффикс;`, `Вызов() + Суффикс;`) can also start a recovery `EXPR`
        // directly after `]` or `)`, where the sign is binary.
        SyntaxKind::EXPR => !matches!(prev_sig, Some(SyntaxKind::R_PAREN | SyntaxKind::R_BRACKET)),
        // Opaque directives (`PRE_INSERT_DIR`, `PRE_DELETE_DIR`, `PRE_TORN_IF_PART`) and
        // syntax-error recovery do not wrap expressions in `EXPR`/`BINARY_EXPR`.
        _ => is_likely_unary_token(prev_sig, prev_prev_sig),
    }
}

fn is_likely_unary_token(prev_sig: Option<SyntaxKind>, prev_prev_sig: Option<SyntaxKind>) -> bool {
    match prev_sig {
        None => true,
        Some(prev) => {
            if prev.is_keyword() && prev_prev_sig == Some(SyntaxKind::DOT) {
                return false;
            }
            matches!(
                prev,
                SyntaxKind::L_PAREN
                    | SyntaxKind::L_BRACKET
                    | SyntaxKind::COMMA
                    | SyntaxKind::SEMICOLON
                    | SyntaxKind::COLON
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
                    | SyntaxKind::KW_RETURN
                    | SyntaxKind::KW_AND
                    | SyntaxKind::KW_OR
                    | SyntaxKind::KW_NOT
                    | SyntaxKind::KW_IF
                    | SyntaxKind::KW_ELSIF
                    | SyntaxKind::KW_WHILE
                    | SyntaxKind::KW_TO
                    | SyntaxKind::KW_IN
                    | SyntaxKind::KW_RAISE
                    | SyntaxKind::KW_AWAIT
                    | SyntaxKind::KW_EXECUTE
                    | SyntaxKind::KW_THEN
                    | SyntaxKind::KW_ELSE
                    | SyntaxKind::KW_DO
            )
        }
    }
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
