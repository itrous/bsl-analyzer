use syntax::{SyntaxKind, SyntaxNode};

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

/// Значимые лексемы узла для сравнения двух кусков кода. Пробелы, переводы
/// строк и комментарии на смысл не влияют, регистр имён и ключевых слов тоже;
/// строковые литералы берутся дословно (включая переводы строк внутри
/// многострочного литерала), потому что `"dd.MM"` и `"DD.mm"` — разные значения.
pub(crate) fn comparable_tokens(node: &SyntaxNode) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut in_multiline_string = false;

    for token in node.descendants_with_tokens().filter_map(|el| el.into_token()) {
        let kind = token.kind();
        if kind == SyntaxKind::NEWLINE
            && in_multiline_string
            && token.parent().is_some_and(|p| p.kind() == SyntaxKind::LITERAL)
        {
            tokens.push("\n".to_string());
            continue;
        }
        if kind.is_trivia() {
            continue;
        }
        if kind.is_string_literal() {
            in_multiline_string =
                matches!(kind, SyntaxKind::STRING_START | SyntaxKind::STRING_PART);
            tokens.push(token.text().to_string());
            continue;
        }
        if !token.parent_ancestors().any(|a| a.kind() == SyntaxKind::LITERAL) {
            in_multiline_string = false;
        }
        let normalized = match kind {
            SyntaxKind::DATE => token.text().chars().filter(|c| !c.is_whitespace()).collect(),
            kind if kind.is_preprocessor() => token
                .text()
                .chars()
                .filter(|c| !c.is_whitespace())
                .map(stdx::case::fold_case)
                .collect(),
            kind if kind.is_keyword() || kind.is_annotation() => {
                token.text().chars().map(stdx::case::fold_case).collect()
            }
            _ => stdx::case::fold_lower_per_char(token.text()),
        };
        tokens.push(normalized);
    }

    tokens
}

pub(crate) fn extract_string_content(node: &SyntaxNode) -> Option<String> {
    let mut result = String::new();
    let mut tokens = node.children_with_tokens().filter_map(|it| it.into_token());

    let first_token = tokens.next()?;

    match first_token.kind() {
        SyntaxKind::STRING => {
            let text = first_token.text();
            if text.len() < 2 {
                return None;
            }
            let inner = &text[1..text.len() - 1];
            result = inner.replace("\"\"", "\"");
        }
        SyntaxKind::STRING_START => {
            let text = first_token.text();
            if text.is_empty() {
                return None;
            }
            result.push_str(&text[1..]);

            for token in tokens {
                match token.kind() {
                    SyntaxKind::NEWLINE => {
                        result.push('\n');
                    }
                    SyntaxKind::STRING_PART => {
                        let text = token.text();
                        if let Some(content) = text.strip_prefix('|') {
                            result.push_str(content);
                        }
                    }
                    SyntaxKind::STRING_TAIL => {
                        let text = token.text();
                        if let Some(content) = text.strip_prefix('|') {
                            if let Some(content) = content.strip_suffix('"') {
                                result.push_str(content);
                            }
                        }
                        break;
                    }
                    _ => {}
                }
            }

            result = result.replace("\"\"", "\"");
        }
        _ => return None,
    }

    Some(result)
}
