use lexer::sdbl::{skip_sdbl_trivia, tokenize_sdbl, SdblToken, SdblTokenKind};
use syntax::{SyntaxKind, SyntaxNode};

use crate::hir::{Expr, ExprIdx, Literal};

use super::LoweringCtx;

pub(crate) fn looks_like_sdbl(s: &str) -> bool {
    if s.len() < 6 {
        return false;
    }

    let (first_word, rest) = split_first_significant_word(s);
    if stdx::case::eq_ignore_case(first_word, "drop")
        || stdx::case::eq_ignore_case(first_word, "уничтожить")
    {
        // Code that edits query texts searches for the bare keyword; alone it is a search
        // string or a piece of a query, not a query.
        has_content_after_drop(rest)
    } else if stdx::case::eq_ignore_case(first_word, "select")
        || stdx::case::eq_ignore_case(first_word, "выбрать")
    {
        has_sdbl_keyword(s)
    } else {
        false
    }
}

pub(super) fn is_query_opener(word: &str) -> bool {
    stdx::case::eq_ignore_case(word, "select")
        || stdx::case::eq_ignore_case(word, "выбрать")
        || stdx::case::eq_ignore_case(word, "drop")
        || stdx::case::eq_ignore_case(word, "уничтожить")
}

/// Whether `word` is an SDBL clause keyword or expression operator that cannot stand as an
/// implicit field alias (unlike function, virtual-table, or type names such as `Сумма` or
/// `Остатки` which are valid implicit aliases in the parser).
pub(super) fn is_sdbl_non_alias_keyword(word: &str) -> bool {
    use SdblTokenKind as K;

    let mut sig = tokenize_sdbl(word)
        .into_iter()
        .filter(|tok| !matches!(tok.kind, K::Whitespace | K::Newline));
    matches!(
        (sig.next(), sig.next()),
        (Some(tok), None)
            if matches!(
                tok.kind,
                K::KwFrom
                    | K::KwInto
                    | K::KwWhere
                    | K::KwGroup
                    | K::KwOrder
                    | K::KwHaving
                    | K::KwTotals
                    | K::KwUnion
                    | K::KwJoin
                    | K::KwInner
                    | K::KwLeft
                    | K::KwRight
                    | K::KwFull
                    | K::KwOuter
                    | K::KwOnOrBy
                    | K::KwAs
                    | K::KwIn
                    | K::KwBetween
                    | K::KwLike
                    | K::KwEscape
                    | K::KwIs
                    | K::KwCase
                    | K::KwWhen
                    | K::KwThen
                    | K::KwElse
                    | K::KwEnd
                    | K::OpAnd
                    | K::OpOr
                    | K::OpNot
                    | K::KwAutoOrder
                    | K::KwFor
                    | K::KwIndex
            )
    )
}

/// Replaces `text[..swallowed_len]` byte-for-byte with ASCII spaces (preserving `\n`) so
/// a prefix absorbed by an unclosed `//` comment or string from a preceding constant operand
/// is never re-parsed as SDBL while every later byte offset stays identical.
pub(super) fn mask_swallowed_prefix(text: &mut String, swallowed_len: usize) {
    let limit = swallowed_len.min(text.len());
    if limit == 0 || !text.is_char_boundary(limit) {
        return;
    }
    let prefix: String =
        text.as_bytes()[..limit].iter().map(|&b| if b == b'\n' { '\n' } else { ' ' }).collect();
    text.replace_range(..limit, &prefix);
}

/// Placeholders a template carries for text substituted before execution — `#Имя`, `%1`,
/// `%Имя%`, `[Имя]` — and the single quote WQL and SQL texts delimit strings with. None of them
/// is part of the query language: outside a string and a comment of the query the platform
/// rejects each, `'20200101'` included (8.3.17 and 8.3.27).
pub(super) fn has_foreign_markers(query_text: &str) -> bool {
    let mut chars = query_text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                // A string of the query: `""` inside it is one quote.
                while let Some(c) = chars.next() {
                    if c == '"' {
                        if chars.peek() == Some(&'"') {
                            chars.next();
                        } else {
                            break;
                        }
                    }
                }
            }
            '/' if chars.peek() == Some(&'/') => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
            }
            '#' | '%' | '[' => {
                if chars.peek().is_some_and(|c| c.is_alphanumeric() || *c == '_') {
                    return true;
                }
            }
            '\'' => return true,
            _ => {}
        }
    }
    false
}

/// Whether any `;`-separated member of `text` is an SDBL query.
///
/// The lexer tells a real `;` separator from one inside a string literal or `//` comment.
/// Every `SELECT` member must carry at least one clause keyword (`AS`, `FROM`, `WHERE`, `JOIN`,
/// `UNION`, `GROUP`, `ORDER`, `HAVING`, or `INTO`). When `known_query_opening` is true, that
/// suffices for `SELECT`, and `DROP` accepts any non-empty tail. When `known_query_opening` is
/// false, `SELECT` must also carry a non-prose SDBL marker (an adjacent metadata-root qualifier
/// `MdoRoot.Name`, `*`, `&param`, a structural query clause/modifier, or a literal immediately
/// followed by `AS`/`КАК`), and `DROP` must name a single table target (accepted only when
/// `allow_drop` is true).
pub(super) fn has_sdbl_package_member(
    text: &str,
    known_query_opening: bool,
    allow_drop: bool,
) -> bool {
    has_sdbl_package_member_tokens(&tokenize_sdbl(text), known_query_opening, allow_drop)
}

/// Token-slice variant of [`has_sdbl_package_member`] so callers that already tokenized a
/// wider SDBL prefix can inspect the remaining tokens without re-lexing.
pub(super) fn has_sdbl_package_member_tokens(
    tokens: &[SdblToken],
    known_query_opening: bool,
    allow_drop: bool,
) -> bool {
    tokens
        .split(|tok| tok.kind == SdblTokenKind::Semicolon)
        .any(|member| is_sdbl_package_member(member, known_query_opening, allow_drop))
}

fn is_sdbl_package_member(
    tokens: &[SdblToken],
    known_query_opening: bool,
    allow_drop: bool,
) -> bool {
    let sig: Vec<&SdblToken> = tokens
        .iter()
        .filter(|t| {
            !matches!(
                t.kind,
                SdblTokenKind::Whitespace | SdblTokenKind::Newline | SdblTokenKind::Comment
            )
        })
        .collect();
    let Some(first) = sig.first() else {
        return false;
    };
    let rest = &sig[1..];
    match first.kind {
        SdblTokenKind::KwDrop => {
            if known_query_opening {
                !rest.is_empty()
            } else {
                allow_drop && is_drop_table_target(rest)
            }
        }
        SdblTokenKind::KwSelect => {
            let has_clause_kw = rest.iter().any(|t| {
                matches!(
                    t.kind,
                    SdblTokenKind::KwAs
                        | SdblTokenKind::KwFrom
                        | SdblTokenKind::KwWhere
                        | SdblTokenKind::KwJoin
                        | SdblTokenKind::KwUnion
                        | SdblTokenKind::KwGroup
                        | SdblTokenKind::KwOrder
                        | SdblTokenKind::KwHaving
                        | SdblTokenKind::KwInto
                )
            });
            if !has_clause_kw {
                return false;
            }
            if known_query_opening {
                return true;
            }
            for (idx, tok) in rest.iter().enumerate() {
                match tok.kind {
                    SdblTokenKind::KwAs
                        if idx > 0
                            && matches!(
                                rest[idx - 1].kind,
                                SdblTokenKind::Decimal
                                    | SdblTokenKind::Float
                                    | SdblTokenKind::String
                                    | SdblTokenKind::LitTrue
                                    | SdblTokenKind::LitFalse
                                    | SdblTokenKind::LitNull
                                    | SdblTokenKind::LitUndefined
                            ) =>
                    {
                        return true;
                    }
                    SdblTokenKind::Dot
                        if idx > 0
                            && rest[idx - 1].kind.is_mdo_root()
                            && rest[idx - 1].offset + rest[idx - 1].text.len() == tok.offset
                            && rest.get(idx + 1).is_some_and(|next| {
                                tok.offset + tok.text.len() == next.offset && is_word_or_param(next)
                            }) =>
                    {
                        return true;
                    }
                    SdblTokenKind::Star
                    | SdblTokenKind::Parameter
                    | SdblTokenKind::KwInto
                    | SdblTokenKind::KwJoin
                    | SdblTokenKind::KwGroup
                    | SdblTokenKind::KwOrder
                    | SdblTokenKind::KwHaving
                    | SdblTokenKind::KwUnion
                    | SdblTokenKind::KwTotals
                    | SdblTokenKind::KwDistinct
                    | SdblTokenKind::KwTop
                    | SdblTokenKind::KwAllowed
                    | SdblTokenKind::KwIndex => return true,
                    _ => {}
                }
            }
            false
        }
        _ => false,
    }
}

fn is_word_or_param(tok: &SdblToken) -> bool {
    tok.kind == SdblTokenKind::Parameter
        || tok.text.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_')
}

fn is_drop_table_target(tokens: &[&SdblToken]) -> bool {
    match tokens {
        [single] => is_word_or_param(single),
        [lp, inner, rp] if lp.kind == SdblTokenKind::LParen && rp.kind == SdblTokenKind::RParen => {
            is_word_or_param(inner)
        }
        [first, ..] if first.kind == SdblTokenKind::String => {
            tokens.iter().all(|t| t.kind == SdblTokenKind::String)
        }
        _ => false,
    }
}

fn has_sdbl_keyword(s: &str) -> bool {
    let lower = stdx::case::fold_lower_per_char(s);

    const KEYWORDS: &[&str] = &[
        "as",
        "как",
        "from",
        "из",
        "where",
        "где",
        "join",
        "соединение",
        "union",
        "объединить",
        "group",
        "сгруппировать",
        "order",
        "упорядочить",
        "having",
        "имеющие",
        "into",
        "поместить",
    ];

    // A name may hold a keyword (`ИЗ` in `Организация`), so one match inside a word
    // does not settle the question for the matches after it.
    KEYWORDS.iter().any(|kw| {
        lower.match_indices(kw).any(|(pos, _)| {
            let bytes = lower.as_bytes();
            let after_pos = pos + kw.len();
            (pos == 0 || is_word_boundary(bytes[pos - 1]))
                && (after_pos == bytes.len() || is_word_boundary(bytes[after_pos]))
        })
    })
}

fn is_word_boundary(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b',' | b';' | b'(' | b')' | b'.')
}

/// Whether anything besides whitespace, `//` comments and `;` batch separators follows
/// `DROP` / `УНИЧТОЖИТЬ`.
fn has_content_after_drop(mut remaining: &str) -> bool {
    loop {
        remaining = skip_sdbl_trivia(remaining);
        match remaining.strip_prefix(';') {
            Some(after) => remaining = after,
            None => return !remaining.is_empty(),
        }
    }
}

/// The first word outside comments and the text after it.
pub(super) fn split_first_significant_word(s: &str) -> (&str, &str) {
    let remaining = skip_sdbl_trivia(s);
    if remaining.is_empty() {
        return ("", "");
    }

    let word_end = remaining
        .find(|c: char| c.is_whitespace() || c == '(' || c == ',' || c == ';')
        .unwrap_or(remaining.len());

    remaining.split_at(word_end)
}

/// Значимые лексемы узла для сравнения двух кусков кода. Пробелы, переводы
/// строк и комментарии на смысл не влияют, регистр имён и ключевых слов тоже;
/// строковые литералы берутся дословно, потому что `"dd.MM"` и `"DD.mm"` —
/// разные значения.
pub(crate) fn comparable_tokens(node: &SyntaxNode) -> Vec<String> {
    node.descendants_with_tokens()
        .filter_map(|el| el.into_token())
        .filter(|token| !token.kind().is_trivia())
        .map(|token| {
            let kind = token.kind();
            if kind.is_string_literal() {
                token.text().to_string()
            } else if kind == SyntaxKind::DATE {
                token.text().chars().filter(|c| !c.is_whitespace()).collect()
            } else if kind.is_preprocessor() {
                token
                    .text()
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .map(stdx::case::fold_case)
                    .collect()
            } else if (kind.is_keyword()
                && !token.parent().is_some_and(|p| p.kind() == SyntaxKind::FIELD_EXPR))
                || kind.is_annotation()
            {
                token.text().chars().map(stdx::case::fold_case).collect()
            } else {
                stdx::case::fold_lower_per_char(token.text())
            }
        })
        .collect()
}

/// Canonical decimal string for numeric literals that `f64` may round or
/// overflow (non-integers and integers with more than 15 significant digits).
/// Returns `None` for exact small integers (<= 15 digits after trimming zeros),
/// which fit losslessly in `f64` and are disjoint from every `Some` value.
pub(crate) fn canonical_exact_decimal(text: &str, negative: bool) -> Option<String> {
    let (raw_int, raw_frac) = match text.split_once('.') {
        Some((i, f)) => (i, f),
        None => (text, ""),
    };
    let int_part = raw_int.trim_start_matches('0');
    let frac_part = raw_frac.trim_end_matches('0');

    if int_part.is_empty() && frac_part.is_empty() {
        return None;
    }
    if frac_part.is_empty() && int_part.len() <= 15 {
        return None;
    }

    let mut out = String::with_capacity(
        usize::from(negative)
            + int_part.len().max(1)
            + usize::from(!frac_part.is_empty())
            + frac_part.len(),
    );
    if negative {
        out.push('-');
    }
    if int_part.is_empty() {
        out.push('0');
    } else {
        out.push_str(int_part);
    }
    if !frac_part.is_empty() {
        out.push('.');
        out.push_str(frac_part);
    }
    Some(out)
}

fn canonical_date_digits(raw: &str) -> Option<[u8; 14]> {
    let mut digits = [b'0'; 14];
    let mut len = 0usize;
    for b in raw.bytes().filter(u8::is_ascii_digit) {
        if len == 14 {
            return None;
        }
        digits[len] = b;
        len += 1;
    }
    matches!(len, 8 | 12 | 14).then_some(digits)
}

/// BSL date literals ignore non-digit separators and default omitted time to 00:00:00.
fn date_literals_equal(a: &str, b: &str) -> bool {
    match (canonical_date_digits(a), canonical_date_digits(b)) {
        (Some(da), Some(db)) => da == db,
        (None, None) => a == b,
        _ => false,
    }
}

/// Одно ли и то же место или значение записано двумя выражениями. Вызовы с
/// разными аргументами возвращают разное: `Элементы.Найти("А")` — не
/// `Элементы.Найти("Б")`.
pub(crate) fn exprs_are_equal(ctx: &LoweringCtx, lhs: ExprIdx, rhs: ExprIdx) -> bool {
    // shortcut: a body with a torn `#Если` (`PRE_TORN_IF_PART`) has syntax fragments
    // spliced from one preprocessor branch that can prefix or split arbitrary statements;
    // skip structural equality across the body rather than chasing each CST shape
    // (normal `#Если` uses `PRE_IF_DIR` and is unaffected).
    if ctx.has_torn_conditionals {
        return false;
    }
    if !ctx.await_counts.is_empty() && ctx.await_counts.get(&lhs) != ctx.await_counts.get(&rhs) {
        return false;
    }

    let args_are_equal = |lhs: &[ExprIdx], rhs: &[ExprIdx]| {
        lhs.len() == rhs.len() && lhs.iter().zip(rhs).all(|(l, r)| exprs_are_equal(ctx, *l, *r))
    };

    match (ctx.body.expr_idx(lhs), ctx.body.expr_idx(rhs)) {
        (Expr::Missing, Expr::Missing) => true,
        (Expr::Path(name1), Expr::Path(name2)) => name1.eq_ignore_case(name2),
        (Expr::Field { base: b1, field: f1 }, Expr::Field { base: b2, field: f2 }) => {
            f1.eq_ignore_case(f2) && exprs_are_equal(ctx, *b1, *b2)
        }
        (Expr::Index { base: b1, index: i1 }, Expr::Index { base: b2, index: i2 }) => {
            exprs_are_equal(ctx, *b1, *b2) && exprs_are_equal(ctx, *i1, *i2)
        }
        (
            Expr::MethodCall { receiver: r1, method: m1, args: a1 },
            Expr::MethodCall { receiver: r2, method: m2, args: a2 },
        ) => m1.eq_ignore_case(m2) && exprs_are_equal(ctx, *r1, *r2) && args_are_equal(a1, a2),
        (Expr::Call { callee: c1, args: a1 }, Expr::Call { callee: c2, args: a2 }) => {
            exprs_are_equal(ctx, *c1, *c2) && args_are_equal(a1, a2)
        }
        (Expr::Literal(Literal::Number(n1)), Expr::Literal(Literal::Number(n2))) => {
            match (ctx.exact_number_literals.get(&lhs), ctx.exact_number_literals.get(&rhs)) {
                (Some(s1), Some(s2)) => s1 == s2,
                (None, None) => n1 == n2,
                _ => false,
            }
        }
        (Expr::Literal(Literal::Date(d1)), Expr::Literal(Literal::Date(d2))) => {
            date_literals_equal(d1, d2)
        }
        // Строки сравниваются как записаны: ключ `"а"` и ключ `"А"` — разные.
        (Expr::Literal(l1), Expr::Literal(l2)) => l1 == l2,
        (
            Expr::BinaryOp { lhs: l1, rhs: r1, op: op1 },
            Expr::BinaryOp { lhs: l2, rhs: r2, op: op2 },
        ) => op1 == op2 && exprs_are_equal(ctx, *l1, *l2) && exprs_are_equal(ctx, *r1, *r2),
        (Expr::UnaryOp { expr: e1, op: op1 }, Expr::UnaryOp { expr: e2, op: op2 }) => {
            op1 == op2 && exprs_are_equal(ctx, *e1, *e2)
        }
        (
            Expr::Ternary { condition: c1, then_expr: t1, else_expr: e1 },
            Expr::Ternary { condition: c2, then_expr: t2, else_expr: e2 },
        ) => {
            exprs_are_equal(ctx, *c1, *c2)
                && exprs_are_equal(ctx, *t1, *t2)
                && exprs_are_equal(ctx, *e1, *e2)
        }
        _ => false,
    }
}
