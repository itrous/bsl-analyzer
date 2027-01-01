//! Whether a string literal holds a whole query text or only a piece of one.
//!
//! A query is often assembled rather than written: `"ВЫБРАТЬ ... ИЗ " + Имя + " КАК Т"`,
//! a text completed by `Текст = Текст + ...` further down, a template whose `#Таблица` or `%1`
//! is substituted before execution. The platform executes the assembled text, never the
//! literal alone, so the literal's own parse errors say nothing about the query.

use lexer::sdbl::skip_sdbl_trivia;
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
    has_foreign_markers, has_sdbl_package_member, has_sdbl_package_member_tokens, is_query_opener,
    is_sdbl_non_alias_keyword, looks_like_sdbl, mask_swallowed_prefix,
    split_first_significant_word,
};

/// The place of a string literal in a concatenation.
pub(super) enum ConcatRole {
    /// Not an operand of `+`.
    Alone,
    /// The first literal of a concatenation all of whose operands are constant strings; the
    /// pieces are the operands in order.
    Head(Vec<ConcatPiece>),
    /// A later literal of an all-constant concatenation: its text is part of the head's.
    Tail,
    /// An operand of a concatenation with a value known only at run time.
    /// `opening_kind` classifies what the enclosing concatenation starts with; `preceding` holds
    /// the consecutive constant operands immediately before this literal with no run-time operand
    /// between them; `right_flow` describes how the operand(s) immediately following this literal
    /// continue the trailing word.
    Dynamic { opening_kind: OpeningKind, preceding: Vec<ConcatPiece>, right_flow: WordFlow },
}

pub(super) fn concat_role(literal: &SyntaxNode) -> ConcatRole {
    // Walk up once through enclosing `+` chains and `?()` branches, collecting each distinct
    // `+` chain's operand list at most once to compute `opening_kind`, `preceding`, and
    // `right_flow`.
    let mut current = literal.clone();
    let mut crossed_ternary = false;
    let mut saw_concat = false;
    let mut right_flow = WordFlow::identity();
    let mut preceding = Vec::new();
    let mut outer_operands = Vec::new();
    loop {
        let top = unwrap_up(&current);
        let Some(parent) = top.parent() else { break };
        if is_concatenation(&parent) {
            let mut root = parent.clone();
            loop {
                let root_top = unwrap_up(&root);
                match root_top.parent() {
                    Some(p) if is_concatenation(&p) => root = p,
                    _ => break,
                }
            }
            let mut operands = Vec::new();
            collect_operands(&root, &mut operands);
            if let Some(pos) = operands.iter().position(|op| op == &current) {
                if !crossed_ternary && !saw_concat {
                    let mut start = pos;
                    while start > 0 && constant_piece(&operands[start - 1]).is_some() {
                        start -= 1;
                    }
                    preceding = operands[start..pos].iter().filter_map(constant_piece).collect();
                }
                if !right_flow.open.is_empty() {
                    right_flow = right_flow.compose(tail_word_flow(&operands[pos + 1..]));
                }
            }
            outer_operands = operands;
            saw_concat = true;
            current = root;
        } else if parent.kind() == SyntaxKind::TERNARY_EXPR && !is_ternary_condition(&parent, &top)
        {
            crossed_ternary = true;
            current = parent;
        } else {
            break;
        }
    }
    if !saw_concat {
        return ConcatRole::Alone;
    }
    // A `?()` operand is no constant piece: its branch is chosen at run time.
    let opening: Vec<_> = outer_operands.iter().map_while(constant_piece).collect();
    if opening.len() == outer_operands.len() {
        return if first_literal(&opening) == Some(literal) {
            ConcatRole::Head(opening)
        } else {
            ConcatRole::Tail
        };
    }
    let opening_kind = classify_operands_opening(&outer_operands, 0);
    ConcatRole::Dynamic { opening_kind, preceding, right_flow }
}

const MAX_FLOW_SUFFIXES: usize = 8;
const MAX_FLOW_SUFFIX_BYTES: usize = 64;

/// Static summary of how expressions right of a literal can continue a trailing identifier.
#[derive(Default)]
pub(super) struct WordFlow {
    closed: Vec<String>,
    open: Vec<String>,
    has_delim: bool,
    has_dynamic: bool,
}

impl WordFlow {
    fn identity() -> Self {
        Self { open: vec![String::new()], ..Self::default() }
    }

    fn is_open_boundary(&self) -> bool {
        self.has_dynamic || !self.closed.is_empty() || self.open.iter().any(|s| !s.is_empty())
    }

    fn push_suffix(dst: &mut Vec<String>, value: String, overflow: &mut bool) {
        if value.len() > MAX_FLOW_SUFFIX_BYTES {
            *overflow = true;
        } else if !dst.contains(&value) {
            if dst.len() < MAX_FLOW_SUFFIXES {
                dst.push(value);
            } else {
                *overflow = true;
            }
        }
    }

    fn compose(self, next: WordFlow) -> WordFlow {
        if self.open.is_empty() {
            return self;
        }
        let (mut closed, mut open) = (self.closed, Vec::new());
        let (mut has_delim, mut has_dynamic) =
            (self.has_delim, self.has_dynamic || next.has_dynamic);
        for prefix in &self.open {
            if next.has_delim {
                if prefix.is_empty() {
                    has_delim = true;
                } else {
                    Self::push_suffix(&mut closed, prefix.clone(), &mut has_dynamic);
                }
            }
            for suffix in &next.closed {
                Self::push_suffix(&mut closed, format!("{prefix}{suffix}"), &mut has_dynamic);
            }
            for suffix in &next.open {
                Self::push_suffix(&mut open, format!("{prefix}{suffix}"), &mut has_dynamic);
            }
        }
        WordFlow { closed, open, has_delim, has_dynamic }
    }

    fn union(mut self, other: WordFlow) -> WordFlow {
        self.has_delim |= other.has_delim;
        self.has_dynamic |= other.has_dynamic;
        for suffix in other.closed {
            Self::push_suffix(&mut self.closed, suffix, &mut self.has_dynamic);
        }
        for suffix in other.open {
            Self::push_suffix(&mut self.open, suffix, &mut self.has_dynamic);
        }
        self
    }

    fn trailing_word_splits_keyword(&self, value: &str) -> bool {
        let last_word_start = value
            .rfind(|c: char| !(c.is_alphanumeric() || c == '_'))
            .map_or(0, |idx| idx + value[idx..].chars().next().map_or(1, char::len_utf8));
        let last_word = &value[last_word_start..];
        !last_word.is_empty()
            && self
                .closed
                .iter()
                .chain(self.open.iter().filter(|s| !s.is_empty()))
                .any(|suffix| is_sdbl_non_alias_keyword(&format!("{last_word}{suffix}")))
    }
}

fn tail_word_flow(operands: &[SyntaxNode]) -> WordFlow {
    let mut flow = WordFlow::identity();
    for operand in operands {
        if flow.open.is_empty() {
            break;
        }
        flow = flow.compose(expr_word_flow(operand));
    }
    flow
}

fn expr_word_flow(expr: &SyntaxNode) -> WordFlow {
    let expr = unwrap_down(expr);
    if is_concatenation(&expr) {
        let mut inner = Vec::new();
        collect_operands(&expr, &mut inner);
        return tail_word_flow(&inner);
    }
    if expr.kind() == SyntaxKind::TERNARY_EXPR {
        let mut branches = active_children(&expr).skip(1);
        return match (branches.next(), branches.next()) {
            (Some(then_br), Some(else_br)) => {
                expr_word_flow(&then_br).union(expr_word_flow(&else_br))
            }
            _ => WordFlow { has_dynamic: true, ..WordFlow::default() },
        };
    }
    match constant_piece(&expr) {
        Some(ConcatPiece::Char(..)) => WordFlow { has_delim: true, ..WordFlow::default() },
        Some(ConcatPiece::Literal(lit)) => {
            let Some(text) = extract_string_literal(&lit) else {
                return WordFlow { has_dynamic: true, ..WordFlow::default() };
            };
            if text.is_empty() {
                return WordFlow::identity();
            }
            let ident_len: usize = text
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .map(char::len_utf8)
                .sum();
            let mut flow = WordFlow::default();
            if ident_len == 0 {
                flow.has_delim = true;
            } else if ident_len == text.len() {
                WordFlow::push_suffix(&mut flow.open, text, &mut flow.has_dynamic);
            } else {
                WordFlow::push_suffix(
                    &mut flow.closed,
                    text[..ident_len].to_owned(),
                    &mut flow.has_dynamic,
                );
            }
            flow
        }
        None => WordFlow { has_dynamic: true, ..WordFlow::default() },
    }
}

fn first_literal(pieces: &[ConcatPiece]) -> Option<&SyntaxNode> {
    pieces.iter().find_map(|piece| match piece {
        ConcatPiece::Literal(node) => Some(node),
        ConcatPiece::Char(..) => None,
    })
}

pub(super) struct ExtractedQuerySource {
    pub(super) text: String,
    pub(super) quote_corrections: Vec<(usize, usize)>,
    pub(super) literal_map: Option<LiteralTextMap>,
    pub(super) dynamic: bool,
    pub(super) right_boundary_open: bool,
    pub(super) right_word_splits_keyword: bool,
}

/// Extracts the SDBL query text and source mapping for a string literal when it holds a
/// query or a package fragment with a query after `;`.
pub(super) fn extract_query_source(
    node: &SyntaxNode,
    value: &str,
    torn: Option<(String, LiteralTextMap)>,
) -> Option<ExtractedQuerySource> {
    match concat_role(node) {
        ConcatRole::Tail => None,
        ConcatRole::Head(pieces) => extract_concatenated_text(&pieces)
            .filter(|(text, _)| looks_like_sdbl(text))
            .map(|(text, map)| ExtractedQuerySource {
                text,
                quote_corrections: Vec::new(),
                literal_map: Some(map),
                dynamic: false,
                right_boundary_open: false,
                right_word_splits_keyword: false,
            }),
        ConcatRole::Alone => looks_like_sdbl(value)
            .then(|| single_literal_source(node, value, torn, false, false, false)),
        ConcatRole::Dynamic { opening_kind, preceding, right_flow } => {
            let (known_query_opening, allow_drop) = classify_dynamic_query(&opening_kind, value)?;
            let swallowed_len =
                active_prefix_after_preceding(&preceding, value, known_query_opening, allow_drop)?;
            let right_boundary_open = right_flow.is_open_boundary();
            let right_word_splits_keyword = right_flow.trailing_word_splits_keyword(value);
            let mut source = single_literal_source(
                node,
                value,
                torn,
                true,
                right_boundary_open,
                right_word_splits_keyword,
            );
            if swallowed_len > 0 {
                // Ensure positions map via byte-indexed `LiteralTextMap` before replacing the
                // commented/quoted prefix with ASCII spaces of the exact same byte length.
                if source.literal_map.is_none() {
                    if let Some((text, map)) =
                        extract_concatenated_text(&[ConcatPiece::Literal(node.clone())])
                    {
                        source.text = text;
                        source.quote_corrections.clear();
                        source.literal_map = Some(map);
                    }
                }
                mask_swallowed_prefix(&mut source.text, swallowed_len);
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
    right_boundary_open: bool,
    right_word_splits_keyword: bool,
) -> ExtractedQuerySource {
    match torn {
        Some((text, map)) => ExtractedQuerySource {
            text,
            quote_corrections: Vec::new(),
            literal_map: Some(map),
            dynamic,
            right_boundary_open,
            right_word_splits_keyword,
        },
        None => match extract_sdbl_literal(node) {
            Some(extracted) => ExtractedQuerySource {
                text: extracted.text,
                quote_corrections: extracted.quote_corrections,
                literal_map: extracted.literal_map,
                dynamic,
                right_boundary_open,
                right_word_splits_keyword,
            },
            None => ExtractedQuerySource {
                text: value.to_owned(),
                quote_corrections: Vec::new(),
                literal_map: None,
                dynamic,
                right_boundary_open,
                right_word_splits_keyword,
            },
        },
    }
}

/// Uses the SDBL lexer on `preceding + value` to verify that `value` still holds an active
/// SDBL query rather than being swallowed by an unclosed `//` comment, string literal, or
/// split token started in the immediately preceding constant operands.
///
/// Returns `Some(swallowed_len)` where `value[..swallowed_len]` is the prefix of `value`
/// absorbed by a token that began inside `preceding` (0 when none), or `None` when no active
/// SDBL package member remains after that prefix.
fn active_prefix_after_preceding(
    preceding: &[ConcatPiece],
    value: &str,
    known_query_opening: bool,
    allow_drop: bool,
) -> Option<usize> {
    if preceding.is_empty() {
        return Some(0);
    }
    let mut combined = String::new();
    for piece in preceding {
        match piece {
            ConcatPiece::Literal(node) => {
                let Some(part) = extract_string_literal(node) else {
                    return Some(0);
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
    if start_idx > 0 && tokens[start_idx - 1].kind == lexer::sdbl::SdblTokenKind::String {
        while tokens
            .get(start_idx)
            .is_some_and(|tok| tok.kind == lexer::sdbl::SdblTokenKind::String)
        {
            start_idx += 1;
        }
    }
    let remaining = &tokens[start_idx..];
    if !has_sdbl_package_member_tokens(remaining, known_query_opening, allow_drop) {
        return None;
    }
    let active_offset = remaining.first().map_or(combined.len(), |tok| tok.offset);
    Some(active_offset.saturating_sub(prefix_len))
}

pub(super) enum OpeningKind {
    Unknown,
    NonQuery,
    Query(String),
}

fn classify_operands_opening(operands: &[SyntaxNode], depth: u8) -> OpeningKind {
    let leading: Vec<_> = operands.iter().map_while(constant_piece).collect();
    if !leading.is_empty() {
        match classify_opening(&leading) {
            OpeningKind::Unknown => {}
            decided => return decided,
        }
    }
    let Some(first_dynamic) = operands.get(leading.len()) else {
        return OpeningKind::Unknown;
    };
    classify_expr_opening(first_dynamic, depth)
}

fn classify_expr_opening(expr: &SyntaxNode, depth: u8) -> OpeningKind {
    if depth >= 4 {
        return OpeningKind::Unknown;
    }
    let expr = unwrap_down(expr);
    if is_concatenation(&expr) {
        let mut inner = Vec::new();
        collect_operands(&expr, &mut inner);
        return classify_operands_opening(&inner, depth + 1);
    }
    if expr.kind() == SyntaxKind::TERNARY_EXPR {
        let mut branches = active_children(&expr).skip(1);
        let (Some(then_br), Some(else_br)) = (branches.next(), branches.next()) else {
            return OpeningKind::Unknown;
        };
        return match (
            classify_expr_opening(&then_br, depth + 1),
            classify_expr_opening(&else_br, depth + 1),
        ) {
            (OpeningKind::Query(a), OpeningKind::Query(b)) => {
                if looks_like_sdbl(&a) && looks_like_sdbl(&b) {
                    OpeningKind::Query(a)
                } else {
                    OpeningKind::Query(String::from("ВЫБРАТЬ "))
                }
            }
            (OpeningKind::NonQuery, OpeningKind::NonQuery) => OpeningKind::NonQuery,
            _ => OpeningKind::Unknown,
        };
    }
    constant_piece(&expr).map_or(OpeningKind::Unknown, |piece| classify_opening(&[piece]))
}

fn classify_opening(pieces: &[ConcatPiece]) -> OpeningKind {
    let mut text = String::new();
    let mut first_word_checked = false;
    for piece in pieces {
        match piece {
            ConcatPiece::Literal(node) => {
                let Some(part) = extract_string_literal(node) else {
                    return OpeningKind::Unknown;
                };
                text.push_str(&part);
            }
            ConcatPiece::Char(ch, _) => text.push(*ch),
        }
        if !first_word_checked {
            let word = split_first_significant_word(&text).0;
            if !word.is_empty() {
                let may_continue = text
                    .chars()
                    .last()
                    .is_some_and(|c| !c.is_whitespace() && !matches!(c, '(' | ',' | ';'));
                if !may_continue {
                    if !is_query_opener(word) {
                        return OpeningKind::NonQuery;
                    }
                    first_word_checked = true;
                }
            }
        }
    }
    let word = split_first_significant_word(&text).0;
    if word.is_empty() {
        OpeningKind::Unknown
    } else if is_query_opener(word) {
        OpeningKind::Query(text)
    } else {
        OpeningKind::NonQuery
    }
}

/// Returns `Some((known_query_opening, allow_drop))` when a literal concatenated with a
/// run-time value holds a query, or `None` otherwise; `opening_kind` classifies what the
/// assembled text opens with.
///
/// Any literal that already passes [`looks_like_sdbl`] is kept unconditionally. A literal that
/// does not start with a query keyword is examined only when it contains `;` (a package piece
/// opening with a separator or with the end of an earlier query): when the opening is unknown,
/// candidate members after `;` must carry non-prose SDBL structure so ordinary messages like
/// `Имя + " не найден; выбрать sample.csv из каталога как шаблон"` are never misread as queries.
fn classify_dynamic_query(opening_kind: &OpeningKind, piece: &str) -> Option<(bool, bool)> {
    if looks_like_sdbl(piece) {
        return Some((true, true));
    }
    if !piece.contains(';') {
        return None;
    }
    match opening_kind {
        OpeningKind::Query(opening_text) => {
            let in_package = looks_like_sdbl(opening_text)
                || skip_sdbl_trivia(piece).starts_with(';')
                || looks_like_sdbl(&format!("{opening_text}\n{piece}"));
            (in_package && has_sdbl_package_member(piece, true, true)).then_some((true, true))
        }
        OpeningKind::NonQuery => None,
        OpeningKind::Unknown => {
            let allow_drop = skip_sdbl_trivia(piece).starts_with(';');
            has_sdbl_package_member(piece, false, allow_drop).then_some((false, allow_drop))
        }
    }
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
