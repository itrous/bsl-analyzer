//! Whether a string literal holds a whole query text or only a piece of one.
//!
//! A query is often assembled rather than written: `"ВЫБРАТЬ ... ИЗ " + Имя + " КАК Т"`,
//! a text completed by `Текст = Текст + ...` further down, a template whose `#Таблица` or `%1`
//! is substituted before execution. The platform executes the assembled text, never the
//! literal alone, so the literal's own parse errors say nothing about the query.

use parser_error::ParseError;
use stdx::case::CaseExt;
use syntax::ast_utils::active_children;
use syntax::sdbl_query::{
    extract_concatenated_text, extract_sdbl_literal, extract_string_literal, ConcatPiece,
    LiteralTextMap,
};
use syntax::{SyntaxKind, SyntaxNode};
use text_size::{TextRange, TextSize};

use super::utils::{
    is_query_opener, looks_like_sdbl, mask_swallowed_prefix, skip_sdbl_trivia,
    split_first_significant_word,
};

/// Cached summary of an enclosing `+` concatenation chain, computed once at its outermost `+`
/// so every nested literal reads its role and opening in O(1) without re-walking or re-decoding.
pub(crate) enum ConcatChain {
    /// All operands of the enclosing `+` chain are constant strings or char constants.
    AllConstant { pieces: Vec<ConcatPiece>, first_literal: Option<TextRange> },
    /// At least one operand is dynamic; `opening_text` holds the decoded leading constant operands
    /// before the first dynamic operand, and `opening_offsets` records each leading literal's start
    /// offset in `opening_text` so a literal inside the leading run sees only text strictly before
    /// itself.
    Dynamic {
        opening_text: String,
        opening_offsets: Vec<(TextRange, usize)>,
        opening_is_sdbl: bool,
    },
}

pub(super) fn analyze_concat_chain(root: &SyntaxNode) -> ConcatChain {
    let mut operands = Vec::new();
    collect_operands(root, &mut operands);
    // A `?()` operand is no constant piece: its branch is chosen at run time.
    let pieces: Vec<_> = operands.iter().map_while(constant_piece).collect();
    if pieces.len() < operands.len() {
        let mut opening_text = String::new();
        let mut opening_offsets = Vec::new();
        for piece in &pieces {
            match piece {
                ConcatPiece::Literal(node) => {
                    opening_offsets.push((node.text_range(), opening_text.len()));
                    if let Some(part) = extract_string_literal(node) {
                        opening_text.push_str(&part);
                    }
                }
                ConcatPiece::Char(ch, _) => opening_text.push(*ch),
            }
        }
        let opening_is_sdbl = looks_like_sdbl(&opening_text);
        return ConcatChain::Dynamic { opening_text, opening_offsets, opening_is_sdbl };
    }
    let first_literal = pieces.iter().find_map(|piece| match piece {
        ConcatPiece::Literal(node) => Some(node.text_range()),
        ConcatPiece::Char(..) => None,
    });
    ConcatChain::AllConstant { pieces, first_literal }
}

pub(super) struct ExtractedQuerySource {
    pub(super) text: String,
    pub(super) quote_corrections: Vec<(usize, usize)>,
    pub(super) literal_map: Option<LiteralTextMap>,
    pub(super) dynamic: bool,
}

/// Extracts the SDBL query text and source mapping for a string literal when it holds a
/// query or a dynamic package piece with a query after `;`.
pub(super) fn extract_query_source(
    concat_chain: Option<&ConcatChain>,
    node: &SyntaxNode,
    value: &str,
    torn: Option<(String, LiteralTextMap)>,
) -> Option<ExtractedQuerySource> {
    match concat_chain {
        None => looks_like_sdbl(value).then(|| single_literal_source(node, value, torn, false)),
        Some(ConcatChain::AllConstant { pieces, first_literal }) => {
            if *first_literal != Some(node.text_range()) {
                return None;
            }
            extract_concatenated_text(pieces).filter(|(text, _)| looks_like_sdbl(text)).map(
                |(text, map)| ExtractedQuerySource {
                    text,
                    quote_corrections: Vec::new(),
                    literal_map: Some(map),
                    dynamic: false,
                },
            )
        }
        Some(ConcatChain::Dynamic { opening_text, opening_offsets, opening_is_sdbl }) => {
            if !looks_like_sdbl(value) && !value.contains(';') {
                return None;
            }
            let preceding = preceding_constant_pieces(node);
            let swallowed_len = swallowed_prefix_len(&preceding, value);
            let active = value.get(swallowed_len..).unwrap_or("");
            let (opening_before_node, cached_is_sdbl) =
                opening_before_literal(opening_text, opening_offsets, *opening_is_sdbl, node);
            let extra_mask =
                holds_query(opening_before_node, cached_is_sdbl, active, swallowed_len > 0)?;
            let mask_len = swallowed_len + extra_mask;
            let mut source = single_literal_source(node, value, torn, true);
            if mask_len > 0 {
                // Ensure positions map via byte-indexed `LiteralTextMap` before replacing the
                // commented/quoted prefix or pre-`;` tail with ASCII spaces of the exact same
                // byte length.
                if source.literal_map.is_none() {
                    if let Some((text, map)) =
                        extract_concatenated_text(&[ConcatPiece::Literal(node.clone())])
                    {
                        source.text = text;
                        source.quote_corrections.clear();
                        source.literal_map = Some(map);
                    }
                }
                mask_swallowed_prefix(&mut source.text, mask_len);
            }
            Some(source)
        }
    }
}

fn single_literal_source(
    node: &SyntaxNode,
    value: &str,
    torn: Option<(String, LiteralTextMap)>,
    dynamic: bool,
) -> ExtractedQuerySource {
    match torn {
        Some((text, map)) => ExtractedQuerySource {
            text,
            quote_corrections: Vec::new(),
            literal_map: Some(map),
            dynamic,
        },
        None => match extract_sdbl_literal(node) {
            Some(extracted) => ExtractedQuerySource {
                text: extracted.text,
                quote_corrections: extracted.quote_corrections,
                literal_map: extracted.literal_map,
                dynamic,
            },
            None => ExtractedQuerySource {
                text: value.to_owned(),
                quote_corrections: Vec::new(),
                literal_map: None,
                dynamic,
            },
        },
    }
}

/// Walks immediately preceding operands of `literal` in its enclosing `+` chain(s) (including
/// across `?()` branch edges), stopping as soon as a non-constant operand is hit.
fn preceding_constant_pieces(literal: &SyntaxNode) -> Vec<ConcatPiece> {
    let mut rev_pieces = Vec::new();
    let mut current = literal.clone();
    loop {
        let top = unwrap_up(&current);
        let Some(parent) = top.parent() else { break };
        if is_concatenation(&parent) {
            let mut children = active_children(&parent);
            let (Some(lhs), Some(rhs)) = (children.next(), children.next()) else {
                break;
            };
            if rhs == top && !collect_trailing_constants(&lhs, &mut rev_pieces) {
                break;
            }
            current = parent;
        } else if parent.kind() == SyntaxKind::TERNARY_EXPR && !is_ternary_condition(&parent, &top)
        {
            current = parent;
        } else {
            break;
        }
    }
    rev_pieces.reverse();
    rev_pieces
}

/// Appends trailing constant pieces of `expr` in reverse order; returns `true` when the whole
/// `expr` is constant so the caller may continue walking further left.
fn collect_trailing_constants(expr: &SyntaxNode, rev_out: &mut Vec<ConcatPiece>) -> bool {
    let expr = unwrap_down(expr);
    if is_concatenation(&expr) {
        let mut children = active_children(&expr);
        let (Some(lhs), Some(rhs)) = (children.next(), children.next()) else {
            return false;
        };
        collect_trailing_constants(&rhs, rev_out) && collect_trailing_constants(&lhs, rev_out)
    } else if let Some(piece) = constant_piece(&expr) {
        rev_out.push(piece);
        true
    } else {
        false
    }
}

fn opening_before_literal<'a>(
    opening_text: &'a str,
    opening_offsets: &[(TextRange, usize)],
    opening_is_sdbl: bool,
    node: &SyntaxNode,
) -> (&'a str, Option<bool>) {
    let range = node.text_range();
    if opening_offsets.last().is_some_and(|(last_range, _)| range.start() <= last_range.start()) {
        if let Ok(idx) = opening_offsets.binary_search_by_key(&range.start(), |(r, _)| r.start()) {
            if opening_offsets[idx].0 == range {
                return (&opening_text[..opening_offsets[idx].1], None);
            }
        }
    }
    (opening_text, Some(opening_is_sdbl))
}

/// Uses the SDBL lexer on `preceding + value` to find how many leading bytes of `value` are
/// absorbed by an unclosed `//` comment, string literal, or split non-whitespace token started
/// in the immediately preceding constant operands.
fn swallowed_prefix_len(preceding: &[ConcatPiece], value: &str) -> usize {
    if preceding.is_empty() {
        return 0;
    }
    let mut combined = String::new();
    for piece in preceding {
        match piece {
            ConcatPiece::Literal(node) => {
                let Some(part) = extract_string_literal(node) else {
                    return 0;
                };
                combined.push_str(&part);
            }
            ConcatPiece::Char(ch, _) => combined.push(*ch),
        }
    }
    let prefix_len = combined.len();
    combined.push_str(value);
    let tokens = lexer::sdbl::tokenize_sdbl(&combined);
    let mut start_idx = tokens.partition_point(|tok| tok.offset < prefix_len);
    if start_idx > 0 {
        let prev = &tokens[start_idx - 1];
        if matches!(
            prev.kind,
            lexer::sdbl::SdblTokenKind::Whitespace | lexer::sdbl::SdblTokenKind::Newline
        ) {
            return 0;
        }
        if prev.kind == lexer::sdbl::SdblTokenKind::String {
            while tokens
                .get(start_idx)
                .is_some_and(|tok| tok.kind == lexer::sdbl::SdblTokenKind::String)
            {
                start_idx += 1;
            }
        }
    }
    let active_offset = tokens.get(start_idx).map_or(combined.len(), |tok| tok.offset);
    active_offset.saturating_sub(prefix_len)
}

/// Returns `Some(extra_mask_len)` when a literal concatenated with a run-time value holds a
/// query, or `None` otherwise; `opening` is what the assembled text is known to open with
/// strictly before this literal.
///
/// The first word of the literal does not settle the question: a piece of a package may open
/// with a separator or with the end of an earlier query. But ordinary text has a `;` followed by
/// a word of the query language too ("не найден; выбрать другой из списка"). So the parts of a
/// piece count only in a text that opens with a query, or, when its beginning is known only at
/// run time, in a piece that opens with a separator itself. When a piece starts with the broken
/// tail of an earlier query before `;`, `extra_mask_len` masks that tail up to the first `;` so
/// fragments such as `ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ ...;` are not misparsed as standalone queries.
// shortcut: syntactic heuristic on top of `looks_like_sdbl` — does not run CFG/dataflow to
// assemble runtime values, does not reject prose starting directly with `; выбрать ... из ...`
// when the opening is unknown, and does not track split tokens across an open right seam;
// upgrade to CFG-backed query-text assembly if corpus false positives warrant it.
fn holds_query(
    opening: &str,
    cached_opening_is_sdbl: Option<bool>,
    piece: &str,
    starts_inside_preceding_token: bool,
) -> Option<usize> {
    if !starts_inside_preceding_token && looks_like_sdbl(piece) {
        return Some(0);
    }
    if !piece.contains(';') {
        return None;
    }
    let semi_offsets: Vec<usize> = lexer::sdbl::tokenize_sdbl(piece)
        .into_iter()
        .filter(|tok| tok.kind == lexer::sdbl::SdblTokenKind::Semicolon)
        .map(|tok| tok.offset)
        .collect();
    let &first_semi = semi_offsets.first()?;
    let before_semi = &piece[..first_semi];
    let starts_with_semi = skip_sdbl_trivia(before_semi).is_empty();
    let in_package = if cached_opening_is_sdbl == Some(true) {
        true
    } else {
        let (first_word, after_first) = split_first_significant_word(opening);
        if !first_word.is_empty() {
            let opening_is_sdbl = if starts_with_semi {
                cached_opening_is_sdbl.unwrap_or_else(|| looks_like_sdbl(opening))
            } else {
                looks_like_sdbl(&format!("{opening}\n{before_semi}"))
            };
            opening_is_sdbl
                || (is_query_opener(first_word)
                    && skip_sdbl_trivia(after_first).is_empty()
                    && starts_with_semi)
        } else {
            starts_with_semi
        }
    };
    if !in_package {
        return None;
    }
    let mut start = first_semi + 1;
    let has_member = semi_offsets[1..].iter().copied().chain([piece.len()]).any(|end| {
        let member = &piece[start..end];
        start = end + 1;
        looks_like_sdbl(member)
    });
    if !has_member {
        return None;
    }
    Some(if starts_with_semi { 0 } else { first_semi })
}

/// Whether the literal is not the text a query executes: it carries template placeholders or
/// the quotes of another SQL dialect, is an argument of a substitution, or is stored in a
/// variable (or `Запрос.Текст`) that the same body later concatenates or passes to a
/// substitution.
pub(super) fn is_completed_elsewhere(literal: &SyntaxNode, query_text: &str) -> bool {
    has_foreign_markers(query_text) || is_substitution_source(literal)
}

/// Whether the text fails only at markers the module substitutes before execution: a
/// parameter `&Имя` where the query language takes none (after `ПОМЕСТИТЬ`, `УНИЧТОЖИТЬ`,
/// `КАК`, in a table name, in a type length, as a subquery) or a brace placeholder `{Имя}` /
/// `{0}`. Every error stands at such a marker or is the leftover the parser skipped after one;
/// any other error is a fault no substitution repairs and keeps the literal checked. A
/// parameter where one is allowed parses, and the language's own `{ГДЕ ...}` blocks never
/// close right after one word, so neither is taken for a marker.
pub(super) fn fails_only_at_markers(
    sdbl_root: &SyntaxNode,
    query_text: &str,
    errors: &[(TextRange, ParseError)],
) -> bool {
    let at_marker = |range: &TextRange| {
        let start = usize::from(range.start());
        let Some(rest) = query_text.get(start..) else {
            return false;
        };
        let trimmed = rest.trim_start();
        if !starts_with_marker(trimmed) {
            return false;
        }
        // A `&Name` the parser accepted as `SDBL_PARAMETER` is a real query operand, not an
        // unsubstituted template marker (e.g. a missing `ТОГДА` reported right before `&Сумма`).
        if trimmed.starts_with('&') {
            let offset = TextSize::try_from(start + (rest.len() - trimmed.len())).ok();
            if offset.is_some_and(|at| is_parsed_parameter_at(sdbl_root, at)) {
                return false;
            }
        }
        true
    };
    let Some(first_at_marker) =
        errors.iter().filter(|(range, _)| at_marker(range)).map(|(range, _)| range.start()).min()
    else {
        return false;
    };
    errors.iter().all(|(range, err)| {
        at_marker(range) || (is_leftover(err) && range.start() >= first_at_marker)
    })
}

fn is_parsed_parameter_at(root: &SyntaxNode, offset: TextSize) -> bool {
    root.token_at_offset(offset)
        .right_biased()
        .is_some_and(|token| token.parent().is_some_and(|p| p.kind() == SyntaxKind::SDBL_PARAMETER))
}

fn is_leftover(err: &ParseError) -> bool {
    matches!(err, ParseError::Custom { message, .. } if *message == parser::grammar::sdbl::LEFTOVER_MESSAGE)
}

fn starts_with_marker(text: &str) -> bool {
    let mut chars = text.chars();
    match chars.next() {
        Some('&') => chars.next().is_some_and(|c| c.is_alphabetic() || c == '_'),
        Some('{') => {
            let name: String =
                chars.by_ref().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
            !name.is_empty() && text[1 + name.len()..].starts_with('}')
        }
        _ => false,
    }
}

/// Drops the error of an unclosed string from a text that ends inside the string because the
/// module puts a value there: `Начало = "... = """;` and then `Начало + Имя + """"`.
///
/// A quote left open is how such a piece is written, not a fault of it, so here any later
/// continuation that can close the string counts, wherever its result goes. The other errors
/// stay: an unrelated concatenation says nothing about them.
pub(super) fn forget_string_closed_elsewhere(
    literal: &SyntaxNode,
    errors: &mut Vec<(TextRange, ParseError)>,
) -> bool {
    let is_unclosed = |err: &ParseError| matches!(err, ParseError::Custom { message, .. } if *message == parser::grammar::sdbl::UNCLOSED_STRING_MESSAGE);
    if errors.iter().any(|(_, err)| is_unclosed(err)) && is_continued_later(literal) {
        errors.retain(|(_, err)| !is_unclosed(err));
        return true;
    }
    false
}

fn is_substitution_source(literal: &SyntaxNode) -> bool {
    match stored_text(literal) {
        StoredText::Substituted => true,
        StoredText::In(holders) => {
            after_assignment(literal, |node, after| completion_after(node, after, &holders))
        }
        StoredText::Nowhere => false,
    }
}

fn is_continued_later(literal: &SyntaxNode) -> bool {
    match stored_text(literal) {
        StoredText::In(holders) => after_assignment(literal, |node, after| {
            is_continued_after(node, after, &holders).then_some(true)
        }),
        StoredText::Substituted | StoredText::Nowhere => false,
    }
}

/// Where the text of a literal goes.
enum StoredText {
    /// An argument of a substitution.
    Substituted,
    /// A variable or `Запрос.Текст`, by every name it is read under.
    In(Vec<String>),
    Nowhere,
}

fn stored_text(literal: &SyntaxNode) -> StoredText {
    let mut top = unwrap_up(literal);
    while let Some(parent) = top.parent() {
        if is_concatenation(&parent)
            || (parent.kind() == SyntaxKind::TERNARY_EXPR && !is_ternary_condition(&parent, &top))
        {
            top = unwrap_up(&parent);
        } else {
            break;
        }
    }
    let Some(parent) = top.parent() else { return StoredText::Nowhere };
    let holder = match parent.kind() {
        SyntaxKind::ARG_LIST => {
            let Some(call) = parent.parent() else { return StoredText::Nowhere };
            if is_substitution_call(&call) {
                return StoredText::Substituted;
            }
            // `Запрос = Новый Запрос("...")`: the text lives on in `Запрос.Текст`.
            if call.kind() != SyntaxKind::NEW_EXPR || !is_query_constructor(&call) {
                return StoredText::Nowhere;
            }
            match assignment_target(&unwrap_up(&call)) {
                Some(target) => format!("{}.текст", normalized(&target)),
                None => return StoredText::Nowhere,
            }
        }
        SyntaxKind::ASSIGN_STMT => match assignment_target(&top) {
            Some(target) => normalized(&target),
            None => return StoredText::Nowhere,
        },
        _ => return StoredText::Nowhere,
    };
    StoredText::In(equivalent_holders(&holder))
}

/// Asks `question` of what follows the assignment that stores the literal, until it answers.
fn after_assignment(
    literal: &SyntaxNode,
    question: impl Fn(&SyntaxNode, TextSize) -> Option<bool>,
) -> bool {
    let Some(assignment) = literal.ancestors().find(|n| n.kind() == SyntaxKind::ASSIGN_STMT) else {
        return false;
    };
    let Some(body) = literal.ancestors().last() else { return false };
    active_children(&body)
        .find_map(|node| question(&node, assignment.text_range().end()))
        .unwrap_or(false)
}

fn branch_containing(if_stmt: &SyntaxNode, offset: TextSize) -> Option<SyntaxNode> {
    active_children(if_stmt)
        .find(|child| child.text_range().start() < offset && child.text_range().end() >= offset)
}

/// Only a write back to the holder completes its text. Stop at an overwrite or a
/// use that can consume the old value: a later edit cannot change an earlier query.
fn completion_after(
    node: &SyntaxNode,
    after: text_size::TextSize,
    holders: &[String],
) -> Option<bool> {
    if node.text_range().end() <= after
        || matches!(node.kind(), SyntaxKind::FUNCTION_DEF | SyntaxKind::PROCEDURE_DEF)
    {
        return None;
    }
    if node.kind() == SyntaxKind::IF_STMT && node.text_range().start() < after {
        // A literal inside one branch cannot be completed by an alternative branch.
        return branch_containing(node, after)
            .and_then(|branch| completion_after(&branch, after, holders));
    }
    if node.text_range().start() >= after {
        if node.kind() == SyntaxKind::ASSIGN_STMT {
            let mut children = active_children(node);
            if let Some(target) = children.next() {
                let target = normalized(&target);
                if holders.contains(&target) {
                    return Some(
                        children.next().is_some_and(|rhs| completes_holder(&rhs, holders)),
                    );
                }
                if holders.iter().any(|holder| {
                    holder.strip_suffix(".текст").or_else(|| holder.strip_suffix(".text"))
                        == Some(target.as_str())
                }) {
                    return Some(false);
                }
                if children
                    .next()
                    .is_some_and(|rhs| is_holder_or_owner(&unwrap_down(&rhs), holders))
                {
                    // An alias retains this value even if the original holder changes later.
                    return Some(false);
                }
            }
        }
        if (matches!(node.kind(), SyntaxKind::RETURN_STMT | SyntaxKind::CALL_EXPR)
            || (node.kind() == SyntaxKind::NEW_EXPR && is_query_constructor(node)))
            && reads_holder(node, holders)
        {
            return Some(false);
        }
    }
    active_children(node).find_map(|child| completion_after(&child, after, holders))
}

/// Whether the text is continued on the right with another expression after `after`,
/// whatever becomes of the result.
///
/// An overwrite does not end the search: it may stand in a branch that did not run. The price
/// is a string left open for no reason that stays unreported when another text is put together
/// under the same name.
// shortcut: syntactic scan without CFG — does not track aliases (`Копия = Начало`,
// `Запрос = Новый Запрос(Начало)`) or evaluate the content of appended operands;
// upgrade to HIR dataflow if real modules need alias-aware fragment tracking.
fn is_continued_after(node: &SyntaxNode, after: TextSize, holders: &[String]) -> bool {
    if node.text_range().end() <= after
        || matches!(node.kind(), SyntaxKind::FUNCTION_DEF | SyntaxKind::PROCEDURE_DEF)
    {
        return false;
    }
    if node.kind() == SyntaxKind::IF_STMT && node.text_range().start() < after && !inside_loop(node)
    {
        return branch_containing(node, after)
            .is_some_and(|branch| is_continued_after(&branch, after, holders));
    }
    let is_held = |operand: &SyntaxNode| carries_holder(operand, holders);
    if node.text_range().start() >= after {
        if is_concatenation(node) {
            let mut operands = Vec::new();
            collect_operands(node, &mut operands);
            // An unclosed string runs to the end of its text, so only a concatenation
            // that appends something after the holder can close it.
            if operands.split_last().is_some_and(|(_, before_last)| before_last.iter().any(is_held))
            {
                return true;
            }
            return operands.iter().any(|op| is_continued_after(op, after, holders));
        }
        if is_substitution_call(node) {
            if let Some(args_node) =
                active_children(node).find(|child| child.kind() == SyntaxKind::ARG_LIST)
            {
                let args: Vec<_> =
                    active_children(&args_node).map(|arg| unwrap_down(&arg)).collect();
                if args.iter().any(is_held) {
                    return true;
                }
                return args.iter().any(|arg| is_continued_after(arg, after, holders));
            }
        }
    }
    active_children(node).any(|child| is_continued_after(&child, after, holders))
}

fn carries_holder(expr: &SyntaxNode, holders: &[String]) -> bool {
    let expr = unwrap_down(expr);
    if expr.kind() == SyntaxKind::TERNARY_EXPR {
        return active_children(&expr).skip(1).any(|branch| carries_holder(&branch, holders));
    }
    holders.contains(&normalized(&expr))
}

fn inside_loop(node: &SyntaxNode) -> bool {
    node.ancestors().any(|ancestor| {
        matches!(
            ancestor.kind(),
            SyntaxKind::FOR_STMT | SyntaxKind::FOR_EACH_STMT | SyntaxKind::WHILE_STMT
        )
    })
}

fn is_holder_or_owner(node: &SyntaxNode, holders: &[String]) -> bool {
    let name = normalized(node);
    holders.contains(&name)
        || holders.iter().any(|holder| {
            holder.strip_suffix(".текст").or_else(|| holder.strip_suffix(".text"))
                == Some(name.as_str())
        })
}

fn reads_holder(node: &SyntaxNode, holders: &[String]) -> bool {
    let can_be_holder =
        matches!(node.kind(), SyntaxKind::IDENT | SyntaxKind::FIELD_EXPR | SyntaxKind::INDEX_EXPR)
            || (node.kind() == SyntaxKind::CALL_EXPR && holders.iter().any(|h| h.contains('(')))
            || (node.kind() == SyntaxKind::EXPR && active_children(node).next().is_none());
    (can_be_holder && is_holder_or_owner(node, holders))
        || active_children(node).any(|child| reads_holder(&child, holders))
}

fn completes_holder(value: &SyntaxNode, holders: &[String]) -> bool {
    let value = unwrap_down(value);
    if is_concatenation(&value) {
        let mut operands = Vec::new();
        collect_operands(&value, &mut operands);
        operands.iter().any(|operand| holders.contains(&normalized(operand)))
    } else {
        is_substitution_call(&value)
            && first_argument(&value).is_some_and(|arg| holders.contains(&normalized(&arg)))
    }
}

/// `Запрос.Текст` and `Запрос.Text` name the same property.
fn equivalent_holders(holder: &str) -> Vec<String> {
    let mut holders = vec![holder.to_string()];
    for (from, to) in [(".текст", ".text"), (".text", ".текст")] {
        if let Some(stem) = holder.strip_suffix(from) {
            holders.push(format!("{stem}{to}"));
        }
    }
    holders
}

/// The target of the assignment whose right-hand side is `value`.
fn assignment_target(value: &SyntaxNode) -> Option<SyntaxNode> {
    let stmt = value.parent().filter(|p| p.kind() == SyntaxKind::ASSIGN_STMT)?;
    let mut children = active_children(&stmt);
    let target = children.next()?;
    (children.next().as_ref() == Some(value)).then_some(target)
}

fn is_concatenation(node: &SyntaxNode) -> bool {
    node.kind() == SyntaxKind::BINARY_EXPR
        && node
            .children_with_tokens()
            .filter_map(|el| el.into_token())
            .any(|tok| tok.kind() == SyntaxKind::PLUS)
}

/// The outermost wrapper (`EXPR`, parentheses) whose only content is `node`.
fn unwrap_up(node: &SyntaxNode) -> SyntaxNode {
    let mut current = node.clone();
    while let Some(parent) = current.parent() {
        if matches!(parent.kind(), SyntaxKind::EXPR | SyntaxKind::PAREN_EXPR) {
            current = parent;
        } else {
            break;
        }
    }
    current
}

/// The node an `EXPR` or parentheses wrapper stands for.
fn unwrap_down(node: &SyntaxNode) -> SyntaxNode {
    let mut current = node.clone();
    while matches!(current.kind(), SyntaxKind::EXPR | SyntaxKind::PAREN_EXPR) {
        match active_children(&current).next() {
            Some(child) => current = child,
            None => break,
        }
    }
    current
}

/// The operands of a chain of `+`, left to right, each unwrapped.
fn collect_operands(concatenation: &SyntaxNode, out: &mut Vec<SyntaxNode>) {
    for child in active_children(concatenation) {
        let operand = unwrap_down(&child);
        if is_concatenation(&operand) {
            collect_operands(&operand, out);
        } else {
            out.push(operand);
        }
    }
}

fn constant_piece(operand: &SyntaxNode) -> Option<ConcatPiece> {
    match operand.kind() {
        SyntaxKind::LITERAL => operand
            .children_with_tokens()
            .filter_map(|el| el.into_token())
            .any(|tok| matches!(tok.kind(), SyntaxKind::STRING | SyntaxKind::STRING_START))
            .then(|| ConcatPiece::Literal(operand.clone())),
        SyntaxKind::FIELD_EXPR => {
            let ch = match normalized(operand).as_str() {
                "символы.пс" | "chars.lf" => '\n',
                "символы.вк" | "chars.cr" => '\r',
                "символы.таб" | "chars.tab" => '\t',
                _ => return None,
            };
            Some(ConcatPiece::Char(ch, operand.text_range()))
        }
        _ => None,
    }
}

fn is_ternary_condition(ternary: &SyntaxNode, child: &SyntaxNode) -> bool {
    active_children(ternary).next().as_ref() == Some(child)
}

fn first_argument(call: &SyntaxNode) -> Option<SyntaxNode> {
    let args = active_children(call).find(|n| n.kind() == SyntaxKind::ARG_LIST)?;
    active_children(&args).next().map(|arg| unwrap_down(&arg))
}

/// `СтрЗаменить`, `СтрШаблон` and the library's `ПодставитьПараметрыВСтроку`, called by
/// name or through a module.
fn is_substitution_call(call: &SyntaxNode) -> bool {
    if call.kind() != SyntaxKind::CALL_EXPR {
        return false;
    }
    let Some(callee) = active_children(call).next() else { return false };
    let callee = normalized(&unwrap_down(&callee));
    let name = callee.rsplit('.').next().unwrap_or(&callee);
    matches!(
        name,
        "стрзаменить"
            | "strreplace"
            | "стршаблон"
            | "strtemplate"
            | "подставитьпараметрывстроку"
            | "insertparametersintostring"
    )
}

fn is_query_constructor(new_expr: &SyntaxNode) -> bool {
    new_expr
        .children_with_tokens()
        .filter_map(|el| el.into_token())
        .find(|tok| tok.kind() == SyntaxKind::IDENT)
        .is_some_and(|tok| matches!(tok.text().fold_lower().as_str(), "запрос" | "query"))
}

/// The node's text without whitespace and comments, case-folded: `Запрос .Текст` and
/// `запрос.текст` are the same operand.
fn normalized(node: &SyntaxNode) -> String {
    let mut text = String::new();
    for token in node.descendants_with_tokens().filter_map(|el| el.into_token()) {
        if !token.kind().is_trivia() {
            text.push_str(token.text());
        }
    }
    text.fold_lower()
}

/// Placeholders a template carries for text substituted before execution — `#Имя`, `%1`,
/// `%Имя%`, `[Имя]` — and the single quote WQL and SQL texts delimit strings with. None of them
/// is part of the query language: outside a string and a comment of the query the platform
/// rejects each, `'20200101'` included (8.3.17 and 8.3.27).
fn has_foreign_markers(query_text: &str) -> bool {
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
