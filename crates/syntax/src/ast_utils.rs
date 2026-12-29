use crate::{
    comment_runs, CommentRun, SyntaxElement, SyntaxKind, SyntaxNode, SyntaxToken, TextRange,
    TextSize,
};

/// Whether the element is an extension marker or a block of text the extension
/// removed — part of the source, but not of the module the platform compiles.
///
/// Inside an expression the parser keeps them where they stand: the markers of
/// an insertion as tokens, a removal as an opaque `PRE_DELETE_DIR`. Whatever
/// reads the expression for its meaning has to step over both, or the removed
/// argument comes back as an argument and a marker as an operand.
///
/// A conditional group that tears a construct apart is kept the same way: its
/// directives and the branches not read are opaque `PRE_TORN_IF_PART` nodes.
pub fn is_extension_directive(element: &SyntaxElement) -> bool {
    matches!(
        element.kind(),
        SyntaxKind::PRE_DELETE_DIR
            | SyntaxKind::PRE_TORN_IF_PART
            | SyntaxKind::PRE_INSERT
            | SyntaxKind::PRE_END_INSERT
    )
}

/// Child nodes of `node` that stand in the compiled module: everything but
/// the text an extension removed and the parts of a torn conditional group.
pub fn active_children(node: &SyntaxNode) -> impl Iterator<Item = SyntaxNode> {
    node.children().filter(|child| {
        !matches!(child.kind(), SyntaxKind::PRE_DELETE_DIR | SyntaxKind::PRE_TORN_IF_PART)
    })
}

/// Children of `node`, nodes and tokens, that stand in the compiled module:
/// without the markers of extension blocks and without the text removed.
pub fn active_children_with_tokens(node: &SyntaxNode) -> impl Iterator<Item = SyntaxElement> {
    node.children_with_tokens().filter(|child| !is_extension_directive(child))
}

/// Точка с запятой, стоящая за узлом через одну лишь тривию.
///
/// Тривия принадлежит предку, а не узлу, поэтому между оператором и его `;`
/// стоят пробел, перевод строки или комментарий, а требование
/// непосредственного соседства даёт «точки с запятой нет» на любом
/// отформатированном коде.
///
/// Соседний УЗЕЛ поиск прекращает: за ним стоит уже другой оператор, и его
/// точка с запятой этому узлу не принадлежит.
pub fn trailing_semicolon(node: &SyntaxNode) -> Option<SyntaxToken> {
    let mut next = node.next_sibling_or_token();
    while let Some(element) = next {
        let token = element.as_token()?;
        if token.kind() == SyntaxKind::SEMICOLON {
            return Some(token.clone());
        }
        if !token.kind().is_trivia() {
            return None;
        }
        next = element.next_sibling_or_token();
    }
    None
}

pub fn extract_leading_comments(node: &SyntaxNode, source_text: &str) -> Option<Vec<String>> {
    // Leading comments are trivia of the enclosing nodes, not of `node`, so
    // the runs are taken over the whole tree.
    let root = node.ancestors().last().unwrap_or_else(|| node.clone());
    let runs = comment_runs(&root);
    let node_start: usize = node.text_range().start().into();
    extract_leading_comments_at_offset(node_start, source_text, &runs)
}

/// Documentation block right above `offset`: the comments of `runs` on the
/// lines directly above it, each one alone on its line.
///
/// A blank line or code breaks the block, so an unrelated comment further up
/// (e.g. a change-log marker) is never attached as the method's documentation.
/// `runs` are the comment runs of the tree `source_text` was parsed into.
pub fn extract_leading_comments_at_offset(
    offset: usize,
    source_text: &str,
    runs: &[CommentRun],
) -> Option<Vec<String>> {
    if offset > source_text.len() {
        return None;
    }
    leading_comments_trimmed(source_text, offset, runs, LeadingScope::Method)
}

/// A single preserved leading comment line together with its byte spans in the source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeadingCommentLine {
    /// Line text after `//` and optional single leading space, with trailing whitespace trimmed
    /// (exact same layout as [`extract_leading_comment_lines_at_offset`]).
    pub text: String,
    /// Byte offset in the source file where `text` starts.
    pub content_start: TextSize,
    /// Full byte range of the `//...` comment token in the source file.
    pub comment_range: TextRange,
}

/// Same block as [`extract_leading_comments_at_offset`], but each line keeps
/// its indentation and empty `//` lines stay: documentation tells fields from
/// their type and description continuations by them. Only the one space right
/// after `//` is dropped.
pub fn extract_leading_comment_lines_at_offset(
    offset: usize,
    source_text: &str,
    runs: &[CommentRun],
) -> Option<Vec<String>> {
    extract_leading_comment_lines_with_ranges_at_offset(offset, source_text, runs)
        .map(|lines| lines.into_iter().map(|line| line.text).collect())
}

/// Same block and layout as [`extract_leading_comment_lines_at_offset`], retaining
/// each line's exact source offsets for diagnostics and highlighting.
pub fn extract_leading_comment_lines_with_ranges_at_offset(
    offset: usize,
    source_text: &str,
    runs: &[CommentRun],
) -> Option<Vec<LeadingCommentLine>> {
    if offset > source_text.len() {
        return None;
    }
    leading_comment_lines_with_ranges(source_text, offset, runs, LeadingScope::Method)
}

/// What stands between a declaration and its leading comments.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LeadingScope {
    /// Nothing: only comment lines.
    Method,
    /// Annotation lines as well; the text of a comment the anchor stands in
    /// counts up to the anchor.
    Variable,
}

/// Contents of the comments directly above `anchor`, in text order; `None`
/// when there is nothing but empty `//` markers.
///
/// Comments come only from `runs`; the text is read for what the runs do not
/// say: what precedes a comment on its line and which lines lie between two
/// comments. A run may go on below the anchor or pass through a trailing
/// comment of a code line, so the block is cut out of the runs line by line
/// rather than taken as a whole run.
fn leading_comment_lines_with_ranges(
    text: &str,
    anchor: usize,
    runs: &[CommentRun],
    scope: LeadingScope,
) -> Option<Vec<LeadingCommentLine>> {
    let before_anchor = runs.partition_point(|run| usize::from(run.range().start()) < anchor);
    let mut candidates = runs[..before_anchor]
        .iter()
        .rev()
        .flat_map(|run| run.lines().iter().rev())
        .filter(|line| usize::from(line.range.start()) < anchor)
        .peekable();

    let mut comments = Vec::new();
    let mut push = |raw_after_slashes: &str, slashes_end: usize, comment_range: TextRange| {
        let (content, content_start) = match raw_after_slashes.strip_prefix(' ') {
            Some(stripped) => (stripped.trim_end(), slashes_end + 1),
            None => (raw_after_slashes.trim_end(), slashes_end),
        };
        comments.push(LeadingCommentLine {
            text: content.to_string(),
            content_start: TextSize::from(content_start as u32),
            comment_range,
        });
    };

    let mut line_start = line_start_at(text, anchor);
    let fragment = &text[line_start..anchor];
    let fragment_comment = candidates
        .next_if(|line| usize::from(line.range.start()) >= line_start)
        .map(|line| (usize::from(line.range.start()), line.range))
        .filter(|&(start, _)| text[line_start..start].trim().is_empty() && anchor >= start + 2);
    let fragment_trimmed = fragment.trim();
    let fragment_is_open = fragment_trimmed.is_empty()
        || (scope == LeadingScope::Variable && fragment_trimmed.starts_with('&'));
    if !fragment_is_open {
        let (start, comment_range) = fragment_comment?;
        if scope == LeadingScope::Variable {
            push(&text[start + 2..anchor], start + 2, comment_range);
        }
    }

    let line_prefix = |start: usize, end: usize| {
        let prefix = &text[start..end];
        let prefix = if start == 0 && scope == LeadingScope::Method {
            prefix.strip_prefix('\u{feff}').unwrap_or(prefix)
        } else {
            prefix
        };
        prefix.trim()
    };
    while line_start > 0 {
        let line_end = line_start - 1;
        let prev_start = line_start_at(text, line_end);
        let comment = candidates.next_if(|line| usize::from(line.range.start()) >= prev_start);
        match comment {
            Some(comment) if line_prefix(prev_start, comment.range.start().into()).is_empty() => {
                let raw = text[comment.range].strip_prefix("//").unwrap_or_default();
                let slashes_end = usize::from(comment.range.start()) + 2;
                push(raw, slashes_end, comment.range);
            }
            _ if scope == LeadingScope::Variable
                && text[prev_start..line_end].trim().starts_with('&') => {}
            _ => break,
        }
        line_start = prev_start;
    }

    if comments.iter().all(|line| line.text.trim().is_empty()) {
        return None;
    }
    comments.reverse();
    Some(comments)
}

fn leading_comments_trimmed(
    text: &str,
    anchor: usize,
    runs: &[CommentRun],
    scope: LeadingScope,
) -> Option<Vec<String>> {
    let lines = leading_comment_lines_with_ranges(text, anchor, runs, scope)?;
    let comments: Vec<String> = lines
        .into_iter()
        .filter_map(|line| {
            let trimmed = line.text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        })
        .collect();
    (!comments.is_empty()).then_some(comments)
}

/// Начало строки, в которой стоит `pos`, по модели переводов строки платформы:
/// `\n` и `\r\n` — один перевод, `\r\r\n` — тоже один, поэтому каждый `\r`
/// перед этой парой — ещё один перевод строки; прогон `\r` без `\n` после него
/// даёт перевод на каждый `\r`. Тот же счёт ведут
/// `comment_run::line_breaks_of` (`crates/syntax/src/comment_run.rs:129`) и
/// `LineIndex::platform_line` (`crates/line-index/src/lib.rs:103`).
fn line_start_at(text: &str, pos: usize) -> usize {
    let bytes = text.as_bytes();
    (0..pos)
        .rev()
        .find(|&index| is_platform_line_end(bytes, index))
        .map_or(0, |terminator| terminator + 1)
}

/// Заканчивает ли байт `index` строку для платформы: `\n` или тот `\r`, который
/// не вошёл в терминатор `\r\n`/`\r\r\n`. Из прогона `\r` перед `\n` два
/// последних образуют один перевод вместе с `\n`, а каждый более ранний — свой.
fn is_platform_line_end(bytes: &[u8], index: usize) -> bool {
    match bytes[index] {
        b'\n' => true,
        b'\r' => {
            let carriage_returns = bytes[index..].iter().take_while(|&&byte| byte == b'\r').count();
            bytes.get(index + carriage_returns) != Some(&b'\n') || carriage_returns > 2
        }
        _ => false,
    }
}

pub fn has_trailing_comment(node: &SyntaxNode, source_text: &str) -> bool {
    let node_range = node.text_range();
    let node_end: usize = node_range.end().into();

    if node_end >= source_text.len() {
        return false;
    }

    let text_after = &source_text[node_end..];
    let mut chars = text_after.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '\n' | '\r' => return false,
            '/' => {
                if chars.peek() == Some(&'/') {
                    return true;
                }
                return false;
            }
            ' ' | '\t' => continue,
            _ => return false,
        }
    }
    false
}

pub fn has_variable_leading_description(
    var_keyword_offset: usize,
    source_text: &str,
    first_annotation_offset: Option<usize>,
) -> bool {
    let check_from = first_annotation_offset.unwrap_or(var_keyword_offset);

    if check_from == 0 || check_from > source_text.len() {
        return false;
    }

    let text_before = &source_text[..check_from];

    // Backwards scan from the anchor: the loop exits on the first decisive
    // line, so the cost is bounded by the annotation/comment block, not by
    // the length of the preceding text.
    let mut rev_lines = std::iter::successors(
        Some((line_start_at(text_before, check_from), check_from)),
        |&(start, _)| (start > 0).then(|| (line_start_at(text_before, start - 1), start - 1)),
    )
    .map(|(start, end)| &text_before[start..end]);
    let last_line = rev_lines.next().unwrap_or("");
    let trimmed_last = last_line.trim();
    let skip_last = trimmed_last.is_empty() || trimmed_last.starts_with('&');

    for line in (!skip_last).then_some(last_line).into_iter().chain(rev_lines) {
        let line = line.trim();

        if line.starts_with("//") {
            return true;
        }

        if line.is_empty() {
            return false;
        }

        if line.starts_with('&') {
            continue;
        }

        return false;
    }

    false
}

pub fn has_variable_description(
    node: &SyntaxNode,
    var_keyword_offset: usize,
    source_text: &str,
    first_annotation_offset: Option<usize>,
) -> bool {
    if has_trailing_comment(node, source_text) {
        return true;
    }

    if first_annotation_offset.is_some()
        && has_annotation_comments(var_keyword_offset, source_text, first_annotation_offset)
    {
        return true;
    }

    has_variable_leading_description(var_keyword_offset, source_text, first_annotation_offset)
}

pub fn extract_variable_comments_at_offset(
    file_text: &str,
    var_keyword_offset: usize,
    var_end_offset: usize,
    first_annotation_offset: Option<usize>,
    runs: &[CommentRun],
) -> Option<Vec<String>> {
    debug_assert!(
        var_keyword_offset == 0 || file_text.is_char_boundary(var_keyword_offset),
        "var_keyword_offset {var_keyword_offset} not on a char boundary"
    );
    debug_assert!(
        var_end_offset == 0 || file_text.is_char_boundary(var_end_offset),
        "var_end_offset {var_end_offset} not on a char boundary"
    );
    debug_assert!(
        first_annotation_offset.is_none_or(|o| o == 0 || file_text.is_char_boundary(o)),
        "first_annotation_offset {first_annotation_offset:?} not on a char boundary"
    );

    let mut comments: Vec<String> = Vec::new();

    let leading_anchor = first_annotation_offset.unwrap_or(var_keyword_offset);
    if let Some(leading) = collect_variable_leading_comments(file_text, leading_anchor, runs) {
        comments.extend(leading);
    }

    if let Some(first_ann) = first_annotation_offset {
        if first_ann < var_keyword_offset && var_keyword_offset <= file_text.len() {
            let block = &file_text[first_ann..var_keyword_offset];
            for line in annotation_block_lines(block) {
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix("//") {
                    let comment_text = rest.trim();
                    if !comment_text.is_empty() {
                        comments.push(comment_text.to_string());
                    }
                }
            }
        }
    }

    if let Some(trailing) = trailing_comment(file_text, var_end_offset) {
        comments.push(trailing);
    }

    if comments.is_empty() {
        None
    } else {
        Some(comments)
    }
}

fn collect_variable_leading_comments(
    file_text: &str,
    anchor: usize,
    runs: &[CommentRun],
) -> Option<Vec<String>> {
    if anchor == 0 || anchor > file_text.len() {
        return None;
    }
    leading_comments_trimmed(file_text, anchor, runs, LeadingScope::Variable)
}

/// The text of the comment that follows `end_offset` on the same line, with nothing but blanks
/// between them.
pub fn trailing_comment(file_text: &str, end_offset: usize) -> Option<String> {
    if end_offset >= file_text.len() {
        return None;
    }
    let text_after = &file_text[end_offset..];
    for (i, ch) in text_after.char_indices() {
        match ch {
            '\n' | '\r' => return None,
            ' ' | '\t' | '\u{00A0}' => continue,
            '/' => {
                let after_first = &text_after[i + ch.len_utf8()..];
                if !after_first.starts_with('/') {
                    return None;
                }
                let after_slashes = &after_first['/'.len_utf8()..];
                // BSL lexer ends a line comment on lone `\r` as well as `\n`.
                let line = after_slashes.split(['\n', '\r']).next().unwrap_or("").trim();
                if line.is_empty() {
                    return None;
                }
                return Some(line.to_string());
            }
            _ => return None,
        }
    }
    None
}

/// Lines between a variable's first annotation and its keyword. A lone `\r`
/// ends a line as `\n` does; the empty pieces CRLF leaves hold no comment.
fn annotation_block_lines(block: &str) -> impl Iterator<Item = &str> {
    block.split(['\n', '\r'])
}

fn has_annotation_comments(
    var_keyword_offset: usize,
    source_text: &str,
    first_annotation_offset: Option<usize>,
) -> bool {
    let first_ann = match first_annotation_offset {
        Some(off) => off,
        None => return false,
    };

    if first_ann >= var_keyword_offset {
        return false;
    }

    let annotation_block = &source_text[first_ann..var_keyword_offset];

    for line in annotation_block_lines(annotation_block) {
        let trimmed = line.trim();
        if trimmed.starts_with("//") {
            return true;
        }
    }

    false
}

/// Токены-имена, лежащие непосредственно в узле, в порядке текста.
///
/// Составное имя собирается отсюда, а не из `node.text()`: тривия узла —
/// пробелы, переводы строк и комментарии — лежит внутри него и ушла бы в имя.
pub fn direct_name_tokens(node: &SyntaxNode) -> impl Iterator<Item = SyntaxToken> + '_ {
    node.children_with_tokens()
        .filter_map(|el| el.into_token())
        .filter(|token| token.kind().is_name_token())
}

/// Значимые токены узла на любой глубине: всё, кроме тривии.
pub fn significant_tokens(node: &SyntaxNode) -> impl Iterator<Item = SyntaxToken> + '_ {
    node.descendants_with_tokens()
        .filter_map(|el| el.into_token())
        .filter(|token| !token.kind().is_trivia())
}

/// Диапазон узла от первого до последнего значимого (не тривиального) токена.
pub fn tight_text_range(node: &SyntaxNode) -> crate::TextRange {
    let mut tokens = significant_tokens(node);
    let Some(first) = tokens.next() else {
        return node.text_range();
    };
    let start = first.text_range().start();
    let end = tokens.last().map_or_else(|| first.text_range().end(), |t| t.text_range().end());
    crate::TextRange::new(start, end)
}

/// Два узла состоят из одних и тех же значимых токенов, то есть различаются
/// только тривией.
pub fn same_significant_tokens(left: &SyntaxNode, right: &SyntaxNode) -> bool {
    let mut left = significant_tokens(left);
    let mut right = significant_tokens(right);

    loop {
        match (left.next(), right.next()) {
            (None, None) => return true,
            (Some(l), Some(r)) if l.kind() == r.kind() && l.text() == r.text() => continue,
            _ => return false,
        }
    }
}

pub fn field_tail_name_token(field_expr: &SyntaxNode) -> Option<SyntaxToken> {
    if field_expr.kind() != SyntaxKind::FIELD_EXPR {
        return None;
    }
    let mut saw_dot = false;
    field_expr.children_with_tokens().filter_map(|el| el.into_token()).find(|tok| {
        if !saw_dot {
            saw_dot = tok.kind() == SyntaxKind::DOT;
            return false;
        }
        tok.kind().is_name_token()
    })
}

pub fn new_expr_type_name_token(new_expr: &SyntaxNode) -> Option<SyntaxToken> {
    if new_expr.kind() != SyntaxKind::NEW_EXPR {
        return None;
    }
    let mut saw_new = false;
    new_expr.children_with_tokens().filter_map(|el| el.into_token()).find(|tok| {
        if !saw_new {
            saw_new = tok.kind() == SyntaxKind::KW_NEW;
            return false;
        }
        tok.kind().is_name_token()
    })
}

#[cfg(test)]
mod tests {
    use super::line_start_at;

    /// Строки текста по границам `line_start_at`, сверху вниз; конец строки
    /// снят с содержимого.
    fn platform_lines(text: &str) -> Vec<&str> {
        let mut lines = Vec::new();
        let mut end = text.len();
        loop {
            let start = line_start_at(text, end);
            lines.push(text[start..end].trim_end_matches(['\n', '\r']));
            if start == 0 {
                break;
            }
            end = start - 1;
        }
        lines.reverse();
        lines
    }

    #[test]
    fn line_start_at_follows_the_platform_definition_of_a_line_break() {
        // `\n`, `\r\n` и `\r\r\n` — один перевод строки.
        for text in ["// а\n// б", "// а\r\n// б", "// а\r\r\n// б"] {
            assert_eq!(platform_lines(text), ["// а", "// б"], "{text:?}");
        }
        // Прогон `\r` без `\n` — перевод на каждый `\r`.
        assert_eq!(platform_lines("// а\r// б"), ["// а", "// б"]);
        assert_eq!(platform_lines("// а\r\r// б"), ["// а", "", "// б"]);
        // Каждый `\r` перед парой — ещё один перевод строки: `\r\r\r\n` даёт
        // два перевода, `\r\r\r\r\n` — три.
        assert_eq!(platform_lines("// а\r\r\r\n// б"), ["// а", "", "// б"]);
        assert_eq!(platform_lines("// а\r\r\r\r\n// б"), ["// а", "", "", "// б"]);
    }
}
