use cfg_types::LocalRange;
use syntax::{
    ast::{AstNode, PreIfDir},
    SyntaxElement, SyntaxKind, SyntaxNode,
};
use text_size::TextRange;

use crate::common_module_ref::EnvScope;
use crate::hir::{PreprocIfStmt, Stmt};
use crate::preproc_condition::PreprocCondition;

use super::control_flow::is_statement_node;
use super::stmt::lower_stmt_list;
use super::LoweringCtx;

const MAX_NESTED_PREPROC_DEPTH: usize = 16;

pub(crate) fn lower_preproc_if(ctx: &mut LoweringCtx, node: &SyntaxNode) -> Option<Stmt> {
    let condition_node = node.children().find(|n| n.kind() == SyntaxKind::PRE_EXPR);
    let condition_range =
        condition_node.as_ref().map(|n| n.text_range()).unwrap_or_else(|| node.text_range());
    let condition = parse_header_condition(node);

    let directive_range = get_directive_header_range(node);

    let outer_env = ctx.current_env;
    let mut remaining = outer_env;
    let directive_id = ctx.alloc_preproc_directive_id();
    let mut arm_idx = 0u32;

    ctx.current_env = remaining.take_branch(&condition);
    ctx.preproc_arm_stack.push((directive_id, arm_idx));
    let then_branch = lower_stmt_list(ctx, node);
    ctx.preproc_arm_stack.pop();

    let mut elsif_branches = Vec::new();
    let mut elsif_conditions = Vec::new();
    for elsif in node.children().filter(|n| n.kind() == SyntaxKind::PRE_ELSIF_CLAUSE) {
        let elsif_cond_node = elsif.children().find(|n| n.kind() == SyntaxKind::PRE_EXPR);
        let elsif_cond_range =
            elsif_cond_node.as_ref().map(|n| n.text_range()).unwrap_or_else(|| elsif.text_range());
        let elsif_cond = parse_header_condition(&elsif);

        let elsif_directive_range = get_directive_header_range(&elsif);
        arm_idx += 1;
        ctx.current_env = remaining.take_branch(&elsif_cond);
        ctx.preproc_arm_stack.push((directive_id, arm_idx));
        let elsif_body = lower_stmt_list(ctx, &elsif);
        ctx.preproc_arm_stack.pop();
        elsif_conditions.push(elsif_cond);
        elsif_branches.push((
            LocalRange::of_detached_node(elsif_cond_range),
            LocalRange::of_detached_node(elsif_directive_range),
            elsif_body.into_boxed_slice(),
        ));
    }

    let else_branch =
        node.children().find(|n| n.kind() == SyntaxKind::PRE_ELSE_CLAUSE).map(|else_node| {
            arm_idx += 1;
            ctx.current_env = remaining;
            ctx.preproc_arm_stack.push((directive_id, arm_idx));
            let stmts = lower_stmt_list(ctx, &else_node).into_boxed_slice();
            ctx.preproc_arm_stack.pop();
            stmts
        });
    ctx.current_env = outer_env;

    let local = LocalRange::of_detached_node;
    Some(Stmt::PreprocIf(Box::new(PreprocIfStmt {
        condition_range: local(condition_range),
        directive_range: local(directive_range),
        full_range: local(node.text_range()),
        condition,
        then_branch: then_branch.into_boxed_slice(),
        elsif_branches: elsif_branches.into_boxed_slice(),
        elsif_conditions: elsif_conditions.into_boxed_slice(),
        else_branch,
    })))
}

/// Parse the branch condition from the directive's raw header line. The
/// header — not the `PRE_EXPR` node — is authoritative: after parser error
/// recovery `PRE_EXPR` may cover only a valid prefix of a malformed
/// condition, which must lower to `Unknown`, not to the prefix.
pub(crate) fn parse_header_condition(node: &SyntaxNode) -> PreprocCondition {
    let text = node.text().to_string();
    let header = text.lines().next().unwrap_or("");
    PreprocCondition::parse_directive_header(header)
}

fn get_directive_header_range(node: &SyntaxNode) -> TextRange {
    let text = node.text().to_string();
    if let Some(newline_pos) = text.find('\n') {
        let start = node.text_range().start();
        TextRange::new(start, start + text_size::TextSize::from(newline_pos as u32))
    } else {
        node.text_range()
    }
}

/// Whether `stmt_list` is a module-level `#Если`/`#ИначеЕсли`/`#Иначе` branch not enclosed in any
/// runtime compound statement (`Если`, loop, `Попытка`).
pub(super) fn is_module_top_level_preproc(stmt_list: &SyntaxNode) -> bool {
    if !is_preproc_branch(stmt_list) {
        return false;
    }
    stmt_list
        .ancestors()
        .all(|node| is_preproc_branch(&node) || node.kind() == SyntaxKind::SOURCE_FILE)
}

fn is_preproc_branch(node: &SyntaxNode) -> bool {
    matches!(
        node.kind(),
        SyntaxKind::PRE_IF_DIR | SyntaxKind::PRE_ELSIF_CLAUSE | SyntaxKind::PRE_ELSE_CLAUSE
    )
}

/// Whether `child`, sitting in a `#Если`/`#ИначеЕсли`/`#Иначе` branch compiled under `scope`, is
/// continued past `#КонецЕсли` by an expression tail (including adjacent string literals) or a
/// shared `;` in every live compilation environment.
pub(super) fn statement_continues_after_directive(
    stmt_list: &SyntaxNode,
    child: &SyntaxNode,
    scope: EnvScope,
) -> bool {
    if !is_preproc_branch(stmt_list) || scope.is_dead() {
        return false;
    }
    let allow_adjacent_string = ends_with_string_literal(child);
    let (uncovered, any_expr_cont) = tail_continuation_outcome(
        child.next_sibling_or_token(),
        stmt_list,
        scope,
        allow_adjacent_string,
        0,
    );
    uncovered.is_dead() || any_expr_cont
}

/// Walks forward from `start_elem` inside `container` (and out through enclosing `#Если` branches)
/// under `scope`, returning `(uncovered_envs, any_expr_continuation)`:
/// - `uncovered_envs` holds the environments where `child` is followed by a new statement or block
///   end without `;` or an expression tail;
/// - `any_expr_continuation` is `true` if any live environment continues the expression itself
///   (where inserting `;` via `Fix::safe` would break that compilation variant).
fn tail_continuation_outcome(
    mut start_elem: Option<SyntaxElement>,
    container: &SyntaxNode,
    mut scope: EnvScope,
    allow_adjacent_string: bool,
    depth: usize,
) -> (EnvScope, bool) {
    let mut current_container = container.clone();
    let mut total_uncovered = EnvScope::empty();
    let mut any_expr_cont = false;

    loop {
        if scope.is_dead() {
            return (total_uncovered, any_expr_cont);
        }

        let mut next = start_elem.take();
        let mut exited_branch = false;
        let mut next_pre_if: Option<SyntaxNode> = None;

        while let Some(element) = next {
            match &element {
                SyntaxElement::Token(tok) if tok.kind().is_trivia() => {}
                SyntaxElement::Token(tok) if tok.kind() == SyntaxKind::SEMICOLON => {
                    return (total_uncovered, any_expr_cont);
                }
                SyntaxElement::Token(tok) if tok.kind() == SyntaxKind::PRE_END_IF => {
                    exited_branch = true;
                    break;
                }
                SyntaxElement::Token(_) => {
                    return (total_uncovered.union(scope), any_expr_cont);
                }
                SyntaxElement::Node(node) => match node.kind() {
                    SyntaxKind::PRE_REGION_DIR => {}
                    SyntaxKind::PRE_ELSIF_CLAUSE | SyntaxKind::PRE_ELSE_CLAUSE => {
                        exited_branch = true;
                        break;
                    }
                    SyntaxKind::EMPTY_STMT => {
                        return (total_uncovered, any_expr_cont);
                    }
                    SyntaxKind::PRE_INSERT_DIR
                    | SyntaxKind::PRE_DELETE_DIR
                    | SyntaxKind::PRE_TORN_IF_PART => {
                        return (total_uncovered, true);
                    }
                    SyntaxKind::PRE_IF_DIR => {
                        next_pre_if = Some(node.clone());
                        break;
                    }
                    _ => {
                        if node_starts_with_expr_continuation(node, allow_adjacent_string) {
                            return (total_uncovered, true);
                        }
                        return (total_uncovered.union(scope), any_expr_cont);
                    }
                },
            }
            next = element.next_sibling_or_token();
        }

        if let Some(pre_if_node) = next_pre_if {
            if depth >= MAX_NESTED_PREPROC_DEPTH {
                return (total_uncovered, any_expr_cont);
            }
            let Some(pre_if) = PreIfDir::cast(pre_if_node.clone()) else {
                return (total_uncovered.union(scope), any_expr_cont);
            };
            let mut remaining = scope;
            let mut fallthrough = EnvScope::empty();

            let mut visit_branch = |branch_node: &SyntaxNode, branch_scope: EnvScope| {
                if branch_scope.is_dead() {
                    return;
                }
                match first_body_element(branch_node) {
                    Some(first) => {
                        let (unc, expr_cont) = tail_continuation_outcome(
                            Some(first),
                            branch_node,
                            branch_scope,
                            allow_adjacent_string,
                            depth + 1,
                        );
                        total_uncovered = total_uncovered.union(unc);
                        any_expr_cont |= expr_cont;
                    }
                    None => fallthrough = fallthrough.union(branch_scope),
                }
            };

            let then_scope = remaining.take_branch(&parse_header_condition(&pre_if_node));
            visit_branch(&pre_if_node, then_scope);

            for elsif in pre_if.elsif_clauses() {
                let elsif_scope = remaining.take_branch(&parse_header_condition(elsif.syntax()));
                visit_branch(elsif.syntax(), elsif_scope);
            }

            if let Some(else_clause) = pre_if.else_clause() {
                visit_branch(else_clause.syntax(), remaining);
            } else {
                fallthrough = fallthrough.union(remaining);
            }

            scope = fallthrough;
            start_elem = pre_if_node.next_sibling_or_token();
            continue;
        }

        if exited_branch || start_elem.is_none() {
            if !is_preproc_branch(&current_container) {
                return (total_uncovered.union(scope), any_expr_cont);
            }
            let Some(pre_if) = branching_of(&current_container) else {
                return (total_uncovered.union(scope), any_expr_cont);
            };
            let Some(parent) = pre_if.parent() else {
                return (total_uncovered.union(scope), any_expr_cont);
            };
            start_elem = pre_if.next_sibling_or_token();
            current_container = parent;
        }
    }
}

/// First significant element inside a `#Если`/`#ИначеЕсли`/`#Иначе` branch body (after its header
/// keyword `Тогда` / `#Иначе`, stopping before sibling clauses or `#КонецЕсли`).
fn first_body_element(branch: &SyntaxNode) -> Option<SyntaxElement> {
    let mut after_header = branch.kind() == SyntaxKind::PRE_ELSE_CLAUSE;
    for element in branch.children_with_tokens() {
        if !after_header {
            if element.as_token().is_some_and(|tok| tok.kind() == SyntaxKind::KW_THEN) {
                after_header = true;
            }
            continue;
        }
        match &element {
            SyntaxElement::Token(tok) if tok.kind().is_trivia() => continue,
            SyntaxElement::Token(tok) if tok.kind() == SyntaxKind::PRE_END_IF => return None,
            SyntaxElement::Token(tok)
                if branch.kind() == SyntaxKind::PRE_ELSE_CLAUSE
                    && tok.kind() == SyntaxKind::PRE_ELSE =>
            {
                continue
            }
            SyntaxElement::Node(node) if node.kind() == SyntaxKind::PRE_REGION_DIR => continue,
            SyntaxElement::Node(node)
                if matches!(
                    node.kind(),
                    SyntaxKind::PRE_ELSIF_CLAUSE | SyntaxKind::PRE_ELSE_CLAUSE
                ) =>
            {
                return None
            }
            _ => return Some(element),
        }
    }
    None
}

fn ends_with_string_literal(node: &SyntaxNode) -> bool {
    node.descendants_with_tokens()
        .filter_map(|el| el.into_token())
        .filter(|tok| !tok.kind().is_trivia())
        .last()
        .is_some_and(|tok| matches!(tok.kind(), SyntaxKind::STRING | SyntaxKind::STRING_TAIL))
}

fn node_starts_with_expr_continuation(node: &SyntaxNode, allow_adjacent_string: bool) -> bool {
    let Some(first_token) = node
        .descendants_with_tokens()
        .filter_map(|el| el.into_token())
        .find(|tok| !tok.kind().is_trivia())
    else {
        return false;
    };
    let kind = first_token.kind();
    kind.is_operator()
        || matches!(
            kind,
            SyntaxKind::SEMICOLON
                | SyntaxKind::KW_AND
                | SyntaxKind::KW_OR
                | SyntaxKind::DOT
                | SyntaxKind::L_BRACKET
                | SyntaxKind::L_PAREN
                | SyntaxKind::COMMA
                | SyntaxKind::R_PAREN
                | SyntaxKind::R_BRACKET
        )
        || (allow_adjacent_string && matches!(kind, SyntaxKind::STRING | SyntaxKind::STRING_START))
}

/// Environments within `scope` where a `НачатьТранзакцию()` immediately preceding `pre_if` in
/// `stmt_list` is NOT immediately followed by `Попытка`.
pub(super) fn begin_pre_if_uncovered_by_try(
    stmt_list: &SyntaxNode,
    pre_if: &SyntaxNode,
    scope: EnvScope,
    consume_shared_semicolon: bool,
) -> EnvScope {
    continuation_uncovered_by_try(
        Some(pre_if.clone()),
        stmt_list,
        scope,
        consume_shared_semicolon,
        0,
    )
}

/// Environments within `scope` where a `НачатьТранзакцию()` closing `stmt_list` is NOT
/// immediately followed by `Попытка` after exiting enclosing `Если` / `#Если` branches.
pub(super) fn branch_end_uncovered_by_try(
    stmt_list: &SyntaxNode,
    scope: EnvScope,
    consume_shared_semicolon: bool,
) -> EnvScope {
    continuation_uncovered_by_try(None, stmt_list, scope, consume_shared_semicolon, 0)
}

fn continuation_uncovered_by_try(
    mut start_sibling: Option<SyntaxNode>,
    container: &SyntaxNode,
    mut scope: EnvScope,
    mut consume_shared_semicolon: bool,
    depth: usize,
) -> EnvScope {
    let mut current_container = container.clone();
    let mut total_uncovered = EnvScope::empty();

    loop {
        if scope.is_dead() {
            return total_uncovered;
        }

        let mut next = start_sibling.take();
        while let Some(node) = &next {
            if matches!(node.kind(), SyntaxKind::PRE_ELSIF_CLAUSE | SyntaxKind::PRE_ELSE_CLAUSE) {
                next = None;
                break;
            }
            if consume_shared_semicolon && node.kind() == SyntaxKind::EMPTY_STMT {
                consume_shared_semicolon = false;
                next = node.next_sibling();
                continue;
            }
            if is_statement_node(node) || node.kind() == SyntaxKind::PRE_IF_DIR {
                break;
            }
            next = node.next_sibling();
        }

        match next {
            Some(node) if node.kind() == SyntaxKind::TRY_STMT => return total_uncovered,
            Some(node) if node.kind() == SyntaxKind::PRE_IF_DIR => {
                if depth >= MAX_NESTED_PREPROC_DEPTH {
                    return total_uncovered;
                }
                let Some(pre_if) = PreIfDir::cast(node.clone()) else {
                    return total_uncovered.union(scope);
                };

                let mut remaining = scope;
                let mut fallthrough = EnvScope::empty();

                let mut inspect_branch =
                    |first: Option<SyntaxNode>,
                     skipped_semi: bool,
                     branch_container: &SyntaxNode,
                     branch_scope: EnvScope| {
                        if branch_scope.is_dead() {
                            return;
                        }
                        match first {
                            Some(first_node) => {
                                let unc = continuation_uncovered_by_try(
                                    Some(first_node),
                                    branch_container,
                                    branch_scope,
                                    consume_shared_semicolon && !skipped_semi,
                                    depth + 1,
                                );
                                total_uncovered = total_uncovered.union(unc);
                            }
                            None if skipped_semi => {
                                let unc = continuation_uncovered_by_try(
                                    node.next_sibling(),
                                    &current_container,
                                    branch_scope,
                                    false,
                                    depth + 1,
                                );
                                total_uncovered = total_uncovered.union(unc);
                            }
                            None => fallthrough = fallthrough.union(branch_scope),
                        }
                    };

                let then_scope = remaining.take_branch(&parse_header_condition(&node));
                if !then_scope.is_dead() {
                    let (first, skipped) =
                        first_branch_stmt(pre_if.then_body_nodes(), consume_shared_semicolon);
                    inspect_branch(first, skipped, &node, then_scope);
                }

                for elsif in pre_if.elsif_clauses() {
                    let elsif_scope =
                        remaining.take_branch(&parse_header_condition(elsif.syntax()));
                    if !elsif_scope.is_dead() {
                        let (first, skipped) =
                            first_branch_stmt(elsif.body_nodes(), consume_shared_semicolon);
                        inspect_branch(first, skipped, elsif.syntax(), elsif_scope);
                    }
                }

                if let Some(else_clause) = pre_if.else_clause() {
                    if !remaining.is_dead() {
                        let (first, skipped) =
                            first_branch_stmt(else_clause.body_nodes(), consume_shared_semicolon);
                        inspect_branch(first, skipped, else_clause.syntax(), remaining);
                    }
                } else {
                    fallthrough = fallthrough.union(remaining);
                }

                // All empty/fallthrough arms of this `#Если` merge into one `EnvScope`, keeping
                // sequential empty `#Если` directives linear in the number of blocks.
                scope = fallthrough;
                start_sibling = node.next_sibling();
            }
            Some(_) => return total_uncovered.union(scope),
            None => {
                let Some(branching) = branching_of(&current_container) else {
                    return total_uncovered.union(scope);
                };
                let Some(outer) = branching.parent() else {
                    return total_uncovered.union(scope);
                };
                start_sibling = branching.next_sibling();
                current_container = outer;
            }
        }
    }
}

fn first_branch_stmt(
    mut branch_nodes: impl Iterator<Item = SyntaxNode>,
    consume_shared_semicolon: bool,
) -> (Option<SyntaxNode>, bool) {
    let mut skipped_semi = false;
    let first = branch_nodes.find(|n| {
        if consume_shared_semicolon && !skipped_semi && n.kind() == SyntaxKind::EMPTY_STMT {
            skipped_semi = true;
            return false;
        }
        is_statement_node(n) || n.kind() == SyntaxKind::PRE_IF_DIR
    });
    (first, skipped_semi)
}

/// The `Если` or `#Если` whose branch holds the statements of `list`. The branches of `#Если`
/// have no `STMT_LIST`: the first one is the directive node itself, the others its clauses.
fn branching_of(list: &SyntaxNode) -> Option<SyntaxNode> {
    match list.kind() {
        SyntaxKind::PRE_IF_DIR => Some(list.clone()),
        SyntaxKind::PRE_ELSIF_CLAUSE | SyntaxKind::PRE_ELSE_CLAUSE => {
            list.parent().filter(|parent| parent.kind() == SyntaxKind::PRE_IF_DIR)
        }
        SyntaxKind::STMT_LIST => {
            let parent = list.parent()?;
            match parent.kind() {
                SyntaxKind::IF_STMT => Some(parent),
                SyntaxKind::ELSIF_CLAUSE | SyntaxKind::ELSE_CLAUSE => {
                    parent.parent().filter(|grand| grand.kind() == SyntaxKind::IF_STMT)
                }
                _ => None,
            }
        }
        _ => None,
    }
}
