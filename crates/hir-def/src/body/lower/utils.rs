use syntax::{SyntaxKind, SyntaxNode};

pub(crate) fn looks_like_sdbl(s: &str) -> bool {
    if s.len() < 6 {
        return false;
    }

    let (first_word, rest) = split_first_significant_word(s);
    let upper_first = first_word.to_uppercase();

    match upper_first.as_str() {
        // Code that edits query texts searches for the bare keyword; alone it is a search
        // string or a piece of a query, not a query.
        "DROP" | "УНИЧТОЖИТЬ" => has_content_after_drop(rest),
        "SELECT" | "ВЫБРАТЬ" => has_sdbl_keyword(s),
        _ => false,
    }
}

fn has_sdbl_keyword(s: &str) -> bool {
    let upper = s.to_uppercase();

    const KEYWORDS: &[&str] = &[
        "AS",
        "КАК",
        "FROM",
        "ИЗ",
        "WHERE",
        "ГДЕ",
        "JOIN",
        "СОЕДИНЕНИЕ",
        "UNION",
        "ОБЪЕДИНИТЬ",
        "GROUP",
        "СГРУППИРОВАТЬ",
        "ORDER",
        "УПОРЯДОЧИТЬ",
        "HAVING",
        "ИМЕЮЩИЕ",
        "INTO",
        "ПОМЕСТИТЬ",
    ];

    // A name may hold a keyword (`ИЗ` in `Организация`), so one match inside a word
    // does not settle the question for the matches after it.
    KEYWORDS.iter().any(|kw| {
        upper.match_indices(kw).any(|(pos, _)| {
            let bytes = upper.as_bytes();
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

fn push_unescaped_bsl_string(out: &mut String, raw: &str) {
    let mut parts = raw.split("\"\"");
    if let Some(first) = parts.next() {
        out.push_str(first);
        for part in parts {
            out.push('"');
            out.push_str(part);
        }
    }
}

pub(crate) fn extract_string_content(node: &SyntaxNode) -> Option<String> {
    let mut result = String::new();
    let mut saw_string = false;
    let mut in_multiline = false;

    for token in node.children_with_tokens().filter_map(|it| it.into_token()) {
        match token.kind() {
            SyntaxKind::STRING => {
                let text = token.text();
                if text.len() < 2 {
                    return None;
                }
                push_unescaped_bsl_string(&mut result, &text[1..text.len() - 1]);
                saw_string = true;
                in_multiline = false;
            }
            SyntaxKind::STRING_START => {
                let text = token.text();
                if text.is_empty() {
                    return None;
                }
                push_unescaped_bsl_string(&mut result, &text[1..]);
                saw_string = true;
                in_multiline = true;
            }
            SyntaxKind::NEWLINE if in_multiline => {
                result.push('\n');
            }
            SyntaxKind::STRING_PART if in_multiline => {
                if let Some(content) = token.text().strip_prefix('|') {
                    push_unescaped_bsl_string(&mut result, content);
                }
            }
            SyntaxKind::STRING_TAIL if in_multiline => {
                if let Some(content) = token.text().strip_prefix('|') {
                    let content = content.strip_suffix('"').unwrap_or(content);
                    push_unescaped_bsl_string(&mut result, content);
                }
                in_multiline = false;
            }
            _ => {}
        }
    }

    saw_string.then_some(result)
}

#[cfg(test)]
mod tests {
    use super::extract_string_content;
    use syntax::SyntaxKind;

    fn lowered_literal(code: &str) -> Option<String> {
        let parse = parser::parse(code);
        let literal =
            parse.syntax_node().descendants().find(|n| n.kind() == SyntaxKind::LITERAL)?;
        extract_string_content(&literal)
    }

    #[test]
    fn adjacent_and_multiline_string_literals_extract_all_segments() {
        assert_eq!(
            lowered_literal(r#"Процедура Т() Х = "АвтоТест" "Архив"; КонецПроцедуры"#).as_deref(),
            Some("АвтоТестАрхив"),
        );
        assert_eq!(
            lowered_literal(
                "Процедура Т()\nХ = \"АвтоТест\"\n// коммент\n\"Копия\";\nКонецПроцедуры"
            )
            .as_deref(),
            Some("АвтоТестКопия"),
        );
        assert_eq!(
            lowered_literal("Процедура Т()\nХ = \"Строка1\n|Строка2\";\nКонецПроцедуры").as_deref(),
            Some("Строка1\nСтрока2"),
        );
        assert_eq!(
            lowered_literal(r#"Процедура Т() Х = "А""" """Б"; КонецПроцедуры"#).as_deref(),
            Some(r#"А""Б"#),
        );
    }
}
