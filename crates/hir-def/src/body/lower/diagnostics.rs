use std::collections::hash_map::Entry;
use std::collections::HashMap;
use stdx::case::CaseExt;

use syntax::{SyntaxKind, SyntaxNode};
use text_size::TextRange;

use crate::body::BodyDiagnostic;

use super::control_flow::is_statement_node;
use super::utils::comparable_tokens;
use super::LoweringCtx;

pub(crate) fn check_duplicated_code_blocks(ctx: &mut LoweringCtx, branch_nodes: &[SyntaxNode]) {
    if branch_nodes.len() < 2 {
        return;
    }

    let mut seen: HashMap<Vec<String>, (usize, bool)> = HashMap::new();
    let mut duplicated_first: Vec<usize> = Vec::new();

    for (i, block) in branch_nodes.iter().enumerate() {
        if !has_statements(block) {
            continue;
        }
        let tokens = comparable_tokens(block);
        match seen.entry(tokens) {
            Entry::Vacant(entry) => {
                entry.insert((i, false));
            }
            Entry::Occupied(mut entry) => {
                let (first_idx, already_marked) = entry.get_mut();
                if !*already_marked {
                    *already_marked = true;
                    duplicated_first.push(*first_idx);
                }
            }
        }
    }

    duplicated_first.sort_unstable();
    for idx in duplicated_first {
        ctx.emit(BodyDiagnostic::IfElseDuplicatedCodeBlock {
            range: branch_nodes[idx].text_range(),
        });
    }
}

fn has_statements(block: &SyntaxNode) -> bool {
    block.descendants().any(|node| {
        is_statement_node(&node)
            && !matches!(node.kind(), SyntaxKind::EMPTY_STMT | SyntaxKind::ERROR)
    })
}

pub(crate) fn is_find_by_code_method(name: &str) -> bool {
    let lower = name.fold_lower();
    matches!(lower.as_str(), "найтипокоду" | "findbycode")
}

fn is_global_call_named(node: &SyntaxNode, ru: &str, en: &str) -> bool {
    if node.kind() != SyntaxKind::CALL_STMT {
        return false;
    }

    if node.descendants().any(|n| n.kind() == SyntaxKind::FIELD_EXPR) {
        return false;
    }

    let Some(ident) = node
        .descendants_with_tokens()
        .filter_map(|el| el.into_token())
        .find(|t| t.kind() == SyntaxKind::IDENT)
    else {
        return false;
    };

    let lower = ident.text().fold_lower();
    lower == ru || lower == en
}

pub(crate) fn is_global_begin_transaction_call(node: &SyntaxNode) -> bool {
    is_global_call_named(node, "начатьтранзакцию", "begintransaction")
}

pub(crate) fn is_inside_try_body(node: &SyntaxNode) -> bool {
    let mut current = node.clone();
    while let Some(parent) = current.parent() {
        if parent.kind() == SyntaxKind::TRY_STMT {
            return true;
        }
        current = parent;
    }
    false
}

pub(crate) fn is_inside_try_body_not_except(node: &SyntaxNode) -> bool {
    let mut current = node.clone();
    while let Some(parent) = current.parent() {
        match parent.kind() {
            SyntaxKind::EXCEPT_CLAUSE => return false,
            SyntaxKind::TRY_STMT => return true,
            _ => {}
        }
        current = parent;
    }
    false
}

pub(crate) fn check_try_number_call(node: &SyntaxNode) -> Option<TextRange> {
    if node.kind() != SyntaxKind::CALL_EXPR {
        return None;
    }

    if !is_inside_try_body_not_except(node) {
        return None;
    }

    let first_child = node.children().next()?;
    if first_child.kind() != SyntaxKind::IDENT {
        return None;
    }

    let name = first_child.text().to_string().fold_lower();
    if name == "число" || name == "number" {
        return Some(node.text_range());
    }

    None
}

pub(crate) fn is_global_commit_transaction_call(node: &SyntaxNode) -> bool {
    is_global_call_named(node, "зафиксироватьтранзакцию", "committransaction")
}

pub(crate) fn check_commit_transaction_in_try(
    try_stmt: &SyntaxNode,
) -> Vec<(SyntaxNode, CommitViolation)> {
    let mut violations = Vec::new();

    let has_except = try_stmt.children().any(|n| n.kind() == SyntaxKind::EXCEPT_CLAUSE);

    let try_body = try_stmt.children().find(|n| n.kind() == SyntaxKind::STMT_LIST);

    let except_clause = try_stmt.children().find(|n| n.kind() == SyntaxKind::EXCEPT_CLAUSE);

    if let Some(body) = &try_body {
        let stmts: Vec<_> = body.children().filter(is_executable_stmt).collect();

        for (i, stmt) in stmts.iter().enumerate() {
            if is_global_commit_transaction_call(stmt) {
                if !has_except {
                    violations.push((stmt.clone(), CommitViolation::TryWithoutExcept));
                } else if i < stmts.len() - 1 {
                    violations.push((stmt.clone(), CommitViolation::CodeAfterCommit));
                }
            }
        }
    }

    if let Some(except) = &except_clause {
        for node in except.descendants() {
            if is_global_commit_transaction_call(&node) {
                violations.push((node, CommitViolation::InsideExceptHandler));
            }
        }
    }

    violations
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommitViolation {
    InsideExceptHandler,
    TryWithoutExcept,
    CodeAfterCommit,
}

fn is_executable_stmt(node: &SyntaxNode) -> bool {
    matches!(
        node.kind(),
        SyntaxKind::CALL_STMT
            | SyntaxKind::ASSIGN_STMT
            | SyntaxKind::RETURN_STMT
            | SyntaxKind::IF_STMT
            | SyntaxKind::FOR_STMT
            | SyntaxKind::WHILE_STMT
            | SyntaxKind::FOR_EACH_STMT
            | SyntaxKind::TRY_STMT
            | SyntaxKind::BREAK_STMT
            | SyntaxKind::CONTINUE_STMT
            | SyntaxKind::RAISE_STMT
            | SyntaxKind::GOTO_STMT
            | SyntaxKind::EXECUTE_STMT
    )
}

pub(crate) fn is_global_rollback_transaction_call(node: &SyntaxNode) -> bool {
    is_global_call_named(node, "отменитьтранзакцию", "rollbacktransaction")
}

pub(crate) fn check_rollback_transaction_in_try(try_stmt: &SyntaxNode) -> Vec<SyntaxNode> {
    let mut violations = Vec::new();

    // The body of an outer `Попытка` is searched to its full depth, so every rollback of a
    // nested one is reported there already.
    let in_outer_try_body = try_stmt.ancestors().skip(1).any(|node| {
        node.kind() == SyntaxKind::STMT_LIST
            && node.parent().is_some_and(|parent| parent.kind() == SyntaxKind::TRY_STMT)
    });
    if in_outer_try_body {
        return violations;
    }

    let try_body = try_stmt.children().find(|n| n.kind() == SyntaxKind::STMT_LIST);
    let except_clause = try_stmt.children().find(|n| n.kind() == SyntaxKind::EXCEPT_CLAUSE);

    if let Some(body) = &try_body {
        for node in body.descendants() {
            if is_global_rollback_transaction_call(&node) {
                violations.push(node);
            }
        }
    }

    if let Some(except) = &except_clause {
        let except_body = except.children().find(|n| n.kind() == SyntaxKind::STMT_LIST);

        if let Some(body) = except_body {
            let stmts: Vec<_> = body.children().filter(is_executable_stmt).collect();
            violations
                .extend(stmts.into_iter().skip(1).filter(is_global_rollback_transaction_call));
        }
    }

    violations
}

pub(crate) fn get_call_method_ident(node: &SyntaxNode) -> Option<(String, TextRange)> {
    node.descendants_with_tokens()
        .filter_map(|el| el.into_token())
        .find(|t| t.kind() == SyntaxKind::IDENT)
        .map(|t| (t.text().to_string(), t.text_range()))
}

pub(crate) fn is_followed_by_loop_exit(expr_node: &SyntaxNode) -> bool {
    let Some(parent_stmt) = expr_node.parent() else {
        return false;
    };

    let Some(next_sibling) = parent_stmt.next_sibling() else {
        return false;
    };

    matches!(next_sibling.kind(), SyntaxKind::BREAK_STMT | SyntaxKind::RETURN_STMT)
}

pub(crate) fn extend_range_with_semicolon(
    node: &SyntaxNode,
    original_range: TextRange,
) -> TextRange {
    syntax::trailing_semicolon(node)
        .map_or(original_range, |token| original_range.cover(token.text_range()))
}

const EXTERNAL_CODE_METHODS: &[&str] = &["создать", "create", "подключить", "connect"];

pub(crate) fn is_external_code_tools_name(name: &str) -> bool {
    if stdx::case::eq_ignore_case(name, "РасширенияКонфигурации")
        || name.eq_ignore_ascii_case("ConfigurationExtensions")
    {
        return true;
    }
    [bsl_metadata::MdoType::ExternalDataProcessor, bsl_metadata::MdoType::ExternalReport]
        .into_iter()
        .map(bsl_metadata::mdo_collections::for_mdo_type)
        .any(|info| {
            name.eq_ignore_ascii_case(info.xml_dir)
                || stdx::case::eq_ignore_case(name, info.ru_plural)
        })
}

pub(crate) fn is_external_code_tools_method(name: &str) -> bool {
    let lower = name.fold_lower();
    EXTERNAL_CODE_METHODS.contains(&lower.as_str())
}

pub(crate) fn is_this_form_identifier(name: &str) -> bool {
    let lower = name.fold_lower();
    lower == "этаформа" || lower == "thisform"
}

pub(crate) fn is_call_expr_callee(node: &SyntaxNode) -> bool {
    if let Some(parent) = node.parent() {
        let actual_parent =
            if parent.kind() == SyntaxKind::EXPR { parent.parent() } else { Some(parent) };

        if let Some(p) = actual_parent {
            if p.kind() == SyntaxKind::CALL_EXPR {
                if let Some(first_child) = p.children().next() {
                    return first_child.text_range().contains_range(node.text_range());
                }
            }
        }
    }
    false
}

pub(crate) fn is_field_access_field(node: &SyntaxNode) -> bool {
    if let Some(parent) = node.parent() {
        let actual_parent =
            if parent.kind() == SyntaxKind::EXPR { parent.parent() } else { Some(parent) };

        if let Some(p) = actual_parent {
            if p.kind() == SyntaxKind::FIELD_EXPR {
                if let Some(first_child) = p.children().next() {
                    return !first_child.text_range().contains_range(node.text_range());
                }
            }
        }
    }
    false
}
