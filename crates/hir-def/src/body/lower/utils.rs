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

/// Skips leading whitespace and SDBL `//` line comments.
fn skip_sdbl_trivia(mut remaining: &str) -> &str {
    loop {
        remaining = remaining.trim_start();
        if remaining.starts_with("//") {
            match remaining.find('\n') {
                Some(pos) => remaining = &remaining[pos + 1..],
                None => return "",
            }
        } else {
            return remaining;
        }
    }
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
fn split_first_significant_word(s: &str) -> (&str, &str) {
    let remaining = skip_sdbl_trivia(s);
    if remaining.is_empty() {
        return ("", "");
    }

    let word_end = remaining
        .find(|c: char| c.is_whitespace() || c == '(' || c == ',' || c == ';')
        .unwrap_or(remaining.len());

    remaining.split_at(word_end)
}

fn push_unescaped_bsl_string(out: &mut String, content: &str) {
    let mut chars = content.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '"' && chars.peek() == Some(&'"') {
            chars.next();
        }
        out.push(ch);
    }
}

pub(crate) fn is_adjacent_string_literal(node: &SyntaxNode) -> bool {
    node.children_with_tokens()
        .filter_map(|it| it.into_token())
        .filter(|tok| matches!(tok.kind(), SyntaxKind::STRING | SyntaxKind::STRING_START))
        .nth(1)
        .is_some()
}

pub(crate) fn extract_string_content(node: &SyntaxNode) -> Option<String> {
    let mut result = String::new();
    let mut has_segment = false;
    let mut open_multiline = false;

    for child in node.children_with_tokens() {
        let Some(token) = child.into_token() else {
            continue;
        };
        match token.kind() {
            SyntaxKind::STRING if !open_multiline => {
                let text = token.text();
                if text.len() < 2 {
                    return None;
                }
                push_unescaped_bsl_string(&mut result, &text[1..text.len() - 1]);
                has_segment = true;
            }
            SyntaxKind::STRING if open_multiline => {
                // `string_continuation_tail` accepts `STRING` as closing a multiline literal
                // without `|`; keep the opening quote so `"а\n"б"` stays distinct from `"а"`
                // and `"а\n|б"`.
                let text = token.text();
                let content = text.strip_suffix('"').unwrap_or(text);
                push_unescaped_bsl_string(&mut result, content);
                open_multiline = false;
            }
            SyntaxKind::STRING_START if !open_multiline => {
                let text = token.text();
                if text.is_empty() {
                    return None;
                }
                push_unescaped_bsl_string(&mut result, &text[1..]);
                open_multiline = true;
                has_segment = true;
            }
            SyntaxKind::NEWLINE if open_multiline => {
                result.push('\n');
            }
            SyntaxKind::STRING_PART | SyntaxKind::STRING_TAIL if open_multiline => {
                let text = token.text();
                let content = text.strip_prefix('|').unwrap_or(text);
                let content = if token.kind() == SyntaxKind::STRING_TAIL {
                    content.strip_suffix('"').unwrap_or(content)
                } else {
                    content
                };
                push_unescaped_bsl_string(&mut result, content);
                if token.kind() == SyntaxKind::STRING_TAIL {
                    open_multiline = false;
                }
            }
            kind if kind.is_trivia()
                || matches!(kind, SyntaxKind::PRE_INSERT | SyntaxKind::PRE_END_INSERT) => {}
            _ => break,
        }
    }

    has_segment.then_some(result)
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
    if ctx.torn_exprs.contains(&lhs) || ctx.torn_exprs.contains(&rhs) {
        return false;
    }
    if !ctx.await_exprs.is_empty() {
        let lhs_awaits = ctx.await_exprs.iter().filter(|&&id| id == lhs).count();
        let rhs_awaits = ctx.await_exprs.iter().filter(|&&id| id == rhs).count();
        if lhs_awaits != rhs_awaits {
            return false;
        }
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
