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
    syntax::trailing_semicolon(assign).or_else(|| find_active_semicolon(assign))
}

fn find_active_semicolon(node: &SyntaxNode) -> Option<SyntaxToken> {
    for element in syntax::ast_utils::active_children_with_tokens(node) {
        match element {
            syntax::NodeOrToken::Token(tok) if tok.kind() == SyntaxKind::SEMICOLON => {
                return Some(tok);
            }
            syntax::NodeOrToken::Node(child) => {
                if let Some(tok) = find_active_semicolon(&child) {
                    return Some(tok);
                }
            }
            syntax::NodeOrToken::Token(_) => {}
        }
    }
    None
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
    if has_incomplete_active_node(assign) {
        return true;
    }
    last_active_non_trivia_token(assign).is_some_and(|tok| {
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

fn has_incomplete_active_node(node: &SyntaxNode) -> bool {
    for child in syntax::ast_utils::active_children(node) {
        let incomplete = match child.kind() {
            SyntaxKind::ERROR => true,
            SyntaxKind::ARG_LIST | SyntaxKind::PAREN_EXPR | SyntaxKind::TERNARY_EXPR => {
                !has_direct_token(&child, SyntaxKind::R_PAREN)
            }
            SyntaxKind::INDEX_EXPR => !has_direct_token(&child, SyntaxKind::R_BRACKET),
            _ => false,
        };
        if incomplete || has_incomplete_active_node(&child) {
            return true;
        }
    }
    false
}

fn last_active_non_trivia_token(node: &SyntaxNode) -> Option<SyntaxToken> {
    let mut last = None;
    for element in syntax::ast_utils::active_children_with_tokens(node) {
        match element {
            syntax::NodeOrToken::Token(tok) if !tok.kind().is_trivia() => last = Some(tok),
            syntax::NodeOrToken::Node(child) => {
                if let Some(tok) = last_active_non_trivia_token(&child) {
                    last = Some(tok);
                }
            }
            syntax::NodeOrToken::Token(_) => {}
        }
    }
    last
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
            if in_body_after_header(node, SyntaxKind::KW_DO, offset) {
                Some(ModuleCodeClause::LoopBody)
            } else {
                Some(ModuleCodeClause::Header)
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
        return if in_body_after_header(&elsif_node, SyntaxKind::KW_THEN, offset) {
            Some(ModuleCodeClause::ElsIf(idx))
        } else {
            Some(ModuleCodeClause::Header)
        };
    }
    if in_body_after_header(node, SyntaxKind::KW_THEN, offset) {
        Some(ModuleCodeClause::Then)
    } else {
        Some(ModuleCodeClause::Header)
    }
}

/// Whether `offset` is past the header of a compound clause — either after its explicit
/// separator keyword (`Тогда`/`Цикл`) or inside the parsed body when the keyword was omitted.
fn in_body_after_header(node: &SyntaxNode, header_kw: SyntaxKind, offset: TextSize) -> bool {
    if direct_token(node, header_kw).is_some_and(|kw| offset >= kw.text_range().end()) {
        return true;
    }
    if let Some(stmt_list) = node.children().find(|child| child.kind() == SyntaxKind::STMT_LIST) {
        return offset >= stmt_list.text_range().start();
    }
    if matches!(node.kind(), SyntaxKind::PRE_IF_DIR | SyntaxKind::PRE_ELSIF_CLAUSE) {
        return node
            .children()
            .find(|child| {
                !matches!(
                    child.kind(),
                    SyntaxKind::PRE_EXPR
                        | SyntaxKind::PRE_ELSIF_CLAUSE
                        | SyntaxKind::PRE_ELSE_CLAUSE
                )
            })
            .is_some_and(|first_body| offset >= first_body.text_range().start());
    }
    false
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
