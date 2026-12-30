use hir::{ModuleCodeClause, ModuleCodeCursor};
use ide_db::RootDatabase;
use syntax::{SyntaxKind, SyntaxNode, SyntaxToken, TextRange, TextSize, TokenAtOffset};

use super::Candidate;
use crate::completion::fuzzy::PrefixMatcher;
use crate::completion::{CompletionItem, CompletionItemKind};

/// Variables the module body creates by an assignment reaching the cursor.
pub(super) fn complete_module_code_variables<DB: RootDatabase>(
    db: &DB,
    file_id: vfs::FileId,
    offset: TextSize,
    matcher: &PrefixMatcher,
) -> Vec<Candidate> {
    let parse = db.parse(file_id);
    let cursor = cursor_from_syntax(&parse.syntax_node(), offset);
    hir::module_code_locals_at(db, file_id, &cursor)
        .into_iter()
        .filter(|(name, _)| matcher.admits(name.as_str()))
        .map(|(name, ty)| (assigned_variable_item(&name), ty))
        .collect()
}

pub(super) fn assigned_variable_item(name: &hir::Name) -> CompletionItem {
    CompletionItem {
        label: name.as_str().to_string(),
        detail: Some("Переменная".to_string()),
        kind: CompletionItemKind::Variable,
        insert_text: name.as_str().to_string(),
        documentation: None,
        sort_text: None,
        filter_text: None,
        source: None,
    }
}

fn cursor_from_syntax(root: &SyntaxNode, offset: TextSize) -> ModuleCodeCursor {
    let Some(prev_tok) = prev_non_trivia_token(root, offset) else {
        return ModuleCodeCursor { offset, open_assign_range: None, enclosing_clauses: Vec::new() };
    };

    let open_assign_range = open_assign_at(&prev_tok, offset);
    let mut enclosing_clauses: Vec<(TextRange, ModuleCodeClause)> = prev_tok
        .parent_ancestors()
        .filter_map(|node| Some((node.text_range(), classify_compound(&node, offset)?)))
        .collect();
    enclosing_clauses.reverse();

    ModuleCodeCursor { offset, open_assign_range, enclosing_clauses }
}

fn prev_non_trivia_token(root: &SyntaxNode, offset: TextSize) -> Option<SyntaxToken> {
    let clamped = offset.min(root.text_range().end());
    let mut cur = match root.token_at_offset(clamped) {
        TokenAtOffset::None => return None,
        TokenAtOffset::Single(tok) => {
            if tok.text_range().start() < clamped {
                Some(tok)
            } else {
                syntax::prev_token_past_empty(&tok)
            }
        }
        TokenAtOffset::Between(left, _right) => Some(left),
    };
    while let Some(tok) = cur {
        if !tok.kind().is_trivia() {
            return Some(tok);
        }
        cur = syntax::prev_token_past_empty(&tok);
    }
    None
}

fn open_assign_at(prev_tok: &SyntaxToken, offset: TextSize) -> Option<TextRange> {
    let assign = prev_tok.parent_ancestors().find(|node| node.kind() == SyntaxKind::ASSIGN_STMT)?;
    if let Some(semi) = assign_semicolon(&assign) {
        if semi.text_range().end() <= offset {
            return None;
        }
    }
    let range = assign.text_range();
    if offset <= range.end() {
        return Some(range);
    }
    if !has_newline_between(prev_tok, offset) || assign_is_incomplete(&assign) {
        return Some(range);
    }
    None
}

fn assign_semicolon(assign: &SyntaxNode) -> Option<SyntaxToken> {
    syntax::trailing_semicolon(assign).or_else(|| {
        assign
            .descendants_with_tokens()
            .filter_map(|el| el.into_token())
            .find(|tok| tok.kind() == SyntaxKind::SEMICOLON)
    })
}

fn has_newline_between(token: &SyntaxToken, offset: TextSize) -> bool {
    let mut cur = syntax::next_token_past_empty(token);
    while let Some(tok) = cur {
        if tok.text_range().start() >= offset {
            break;
        }
        if tok.kind() == SyntaxKind::NEWLINE {
            return true;
        }
        cur = syntax::next_token_past_empty(&tok);
    }
    false
}

fn assign_is_incomplete(assign: &SyntaxNode) -> bool {
    for node in assign.descendants() {
        match node.kind() {
            SyntaxKind::ERROR => return true,
            SyntaxKind::ARG_LIST | SyntaxKind::PAREN_EXPR | SyntaxKind::TERNARY_EXPR => {
                if !has_direct_token(&node, SyntaxKind::R_PAREN) {
                    return true;
                }
            }
            SyntaxKind::INDEX_EXPR => {
                if !has_direct_token(&node, SyntaxKind::R_BRACKET) {
                    return true;
                }
            }
            _ => {}
        }
    }
    let last = assign
        .descendants_with_tokens()
        .filter_map(|el| el.into_token())
        .filter(|tok| !tok.kind().is_trivia())
        .last();
    last.is_some_and(|tok| {
        matches!(
            tok.kind(),
            SyntaxKind::EQ
                | SyntaxKind::COMMA
                | SyntaxKind::DOT
                | SyntaxKind::PLUS
                | SyntaxKind::MINUS
                | SyntaxKind::STAR
                | SyntaxKind::SLASH
                | SyntaxKind::PERCENT
                | SyntaxKind::KW_AND
                | SyntaxKind::KW_OR
                | SyntaxKind::KW_NOT
                | SyntaxKind::LT
                | SyntaxKind::LE
                | SyntaxKind::GT
                | SyntaxKind::GE
                | SyntaxKind::NEQ
                | SyntaxKind::QUESTION
                | SyntaxKind::L_PAREN
                | SyntaxKind::L_BRACKET
        )
    })
}

fn classify_compound(node: &SyntaxNode, offset: TextSize) -> Option<ModuleCodeClause> {
    match node.kind() {
        SyntaxKind::IF_STMT => classify_branching(
            node,
            offset,
            SyntaxKind::KW_END_IF,
            SyntaxKind::ELSIF_CLAUSE,
            SyntaxKind::ELSE_CLAUSE,
        ),
        SyntaxKind::PRE_IF_DIR => classify_branching(
            node,
            offset,
            SyntaxKind::PRE_END_IF,
            SyntaxKind::PRE_ELSIF_CLAUSE,
            SyntaxKind::PRE_ELSE_CLAUSE,
        ),
        SyntaxKind::TRY_STMT => {
            if let Some(clause) = check_closer(node, offset, SyntaxKind::KW_END_TRY) {
                return clause;
            }
            match direct_token(node, SyntaxKind::KW_EXCEPT) {
                Some(kw) if offset > kw.text_range().start() => Some(ModuleCodeClause::TryExcept),
                _ => Some(ModuleCodeClause::TryBody),
            }
        }
        SyntaxKind::WHILE_STMT | SyntaxKind::FOR_STMT | SyntaxKind::FOR_EACH_STMT => {
            if let Some(clause) = check_closer(node, offset, SyntaxKind::KW_END_DO) {
                return clause;
            }
            match direct_token(node, SyntaxKind::KW_DO) {
                Some(kw) if offset >= kw.text_range().end() => Some(ModuleCodeClause::LoopBody),
                _ => Some(ModuleCodeClause::Header),
            }
        }
        _ => None,
    }
}

fn classify_branching(
    node: &SyntaxNode,
    offset: TextSize,
    closer_kind: SyntaxKind,
    elsif_kind: SyntaxKind,
    else_kind: SyntaxKind,
) -> Option<ModuleCodeClause> {
    if let Some(clause) = check_closer(node, offset, closer_kind) {
        return clause;
    }
    if let Some(else_node) = node.children().find(|child| child.kind() == else_kind) {
        if else_node.text_range().start() < offset {
            return Some(ModuleCodeClause::Else);
        }
    }
    let mut active_elsif: Option<(usize, SyntaxNode)> = None;
    for (idx, elsif_node) in node.children().filter(|child| child.kind() == elsif_kind).enumerate()
    {
        if elsif_node.text_range().start() < offset {
            active_elsif = Some((idx, elsif_node));
        }
    }
    if let Some((idx, elsif_node)) = active_elsif {
        return match direct_token(&elsif_node, SyntaxKind::KW_THEN) {
            Some(kw) if offset >= kw.text_range().end() => Some(ModuleCodeClause::ElsIf(idx)),
            _ => Some(ModuleCodeClause::Header),
        };
    }
    match direct_token(node, SyntaxKind::KW_THEN) {
        Some(kw) if offset >= kw.text_range().end() => Some(ModuleCodeClause::Then),
        _ => Some(ModuleCodeClause::Header),
    }
}

/// Returns `Some(Some(AfterEnd))` when `offset` sits on the closing keyword/semicolon,
/// `Some(None)` when `offset` is already past the closed compound statement, and
/// `None` when `offset` is still inside the statement body (or the closer is missing).
fn check_closer(
    node: &SyntaxNode,
    offset: TextSize,
    closer_kind: SyntaxKind,
) -> Option<Option<ModuleCodeClause>> {
    let closer = direct_token(node, closer_kind)?;
    if offset <= closer.text_range().start() {
        return None;
    }
    if offset <= node.text_range().end() {
        Some(Some(ModuleCodeClause::AfterEnd))
    } else {
        Some(None)
    }
}

fn direct_token(node: &SyntaxNode, kind: SyntaxKind) -> Option<SyntaxToken> {
    node.children_with_tokens().filter_map(|el| el.into_token()).find(|tok| tok.kind() == kind)
}

fn has_direct_token(node: &SyntaxNode, kind: SyntaxKind) -> bool {
    direct_token(node, kind).is_some()
}
