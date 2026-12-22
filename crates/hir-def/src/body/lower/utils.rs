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
        "DROP" | "УНИЧТОЖИТЬ" => {
            rest.split(';').any(|part| !split_first_significant_word(part).0.is_empty())
        }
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

/// The first word outside comments and the text after it.
fn split_first_significant_word(s: &str) -> (&str, &str) {
    let mut remaining = s;

    loop {
        remaining = remaining.trim_start();

        if remaining.is_empty() {
            return ("", "");
        }

        if remaining.starts_with("//") {
            match remaining.find('\n') {
                Some(pos) => {
                    remaining = &remaining[pos + 1..];
                    continue;
                }
                None => return ("", ""),
            }
        }

        let word_end = remaining
            .find(|c: char| c.is_whitespace() || c == '(' || c == ',' || c == ';')
            .unwrap_or(remaining.len());

        return remaining.split_at(word_end);
    }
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
