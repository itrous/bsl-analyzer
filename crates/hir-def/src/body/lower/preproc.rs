use cfg_types::LocalRange;
use syntax::{
    ast::{AstNode, PreIfDir},
    SyntaxElement, SyntaxKind, SyntaxNode,
};
use text_size::TextRange;

use crate::execution_env::EnvFlags;
use crate::hir::{PreprocIfStmt, Stmt};
use crate::preproc_condition::{PreprocCondition, PreprocSymbol};

use super::control_flow::is_statement_node;
use super::stmt::lower_stmt_list;
use super::LoweringCtx;

const MAX_PREPROC_TRY_DEPTH: usize = 16;

pub(crate) fn lower_preproc_if(ctx: &mut LoweringCtx, node: &SyntaxNode) -> Option<Stmt> {
    let condition_node = node.children().find(|n| n.kind() == SyntaxKind::PRE_EXPR);
    let condition_range =
        condition_node.as_ref().map(|n| n.text_range()).unwrap_or_else(|| node.text_range());
    let condition = parse_header_condition(node);

    let directive_range = get_directive_header_range(node);

    // Mutually exclusive `#Если` branches never compile together, so statements on the same
    // source line in different branches must not trigger `OneStatementPerLine`.
    let outer_branch = ctx.preproc_branch_id;
    ctx.preproc_branch_id = ctx.alloc_preproc_branch_id();
    let then_branch = lower_stmt_list(ctx, node);

    let mut elsif_branches = Vec::new();
    let mut elsif_conditions = Vec::new();
    for elsif in node.children().filter(|n| n.kind() == SyntaxKind::PRE_ELSIF_CLAUSE) {
        let elsif_cond_node = elsif.children().find(|n| n.kind() == SyntaxKind::PRE_EXPR);
        let elsif_cond_range =
            elsif_cond_node.as_ref().map(|n| n.text_range()).unwrap_or_else(|| elsif.text_range());
        elsif_conditions.push(parse_header_condition(&elsif));

        let elsif_directive_range = get_directive_header_range(&elsif);
        ctx.preproc_branch_id = ctx.alloc_preproc_branch_id();
        let elsif_body = lower_stmt_list(ctx, &elsif);
        elsif_branches.push((
            LocalRange::of_detached_node(elsif_cond_range),
            LocalRange::of_detached_node(elsif_directive_range),
            elsif_body.into_boxed_slice(),
        ));
    }

    let else_branch =
        node.children().find(|n| n.kind() == SyntaxKind::PRE_ELSE_CLAUSE).map(|else_node| {
            ctx.preproc_branch_id = ctx.alloc_preproc_branch_id();
            lower_stmt_list(ctx, &else_node).into_boxed_slice()
        });
    ctx.preproc_branch_id = outer_branch;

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

/// Whether `child`, sitting at the end of a `#Если`/`#ИначеЕсли`/`#Иначе` branch, is continued
/// by an expression tail or shared `;` after `#КонецЕсли` (e.g. `#Если ... Сумма = 1 #Иначе
/// Сумма = 2 #КонецЕсли + 3;`).
pub(super) fn statement_continues_after_directive(
    stmt_list: &SyntaxNode,
    child: &SyntaxNode,
) -> bool {
    if preproc_if_of(stmt_list).is_none() {
        return false;
    }

    // Only the last statement of a branch can continue past `#КонецЕсли`.
    let mut after_child = child.next_sibling();
    while let Some(sibling) = after_child {
        if matches!(sibling.kind(), SyntaxKind::PRE_ELSIF_CLAUSE | SyntaxKind::PRE_ELSE_CLAUSE) {
            break;
        }
        if is_statement_node(&sibling) || sibling.kind() == SyntaxKind::PRE_IF_DIR {
            return false;
        }
        if matches!(
            sibling.kind(),
            SyntaxKind::PRE_INSERT_DIR | SyntaxKind::PRE_DELETE_DIR | SyntaxKind::PRE_TORN_IF_PART
        ) {
            return true;
        }
        after_child = sibling.next_sibling();
    }

    let mut branch = stmt_list.clone();
    loop {
        let Some(pre_if) = preproc_if_of(&branch) else {
            return false;
        };
        let mut next = pre_if.next_sibling_or_token();
        while let Some(element) = next {
            match &element {
                SyntaxElement::Token(tok) if tok.kind().is_trivia() => {}
                SyntaxElement::Token(tok) if tok.kind() == SyntaxKind::SEMICOLON => return true,
                SyntaxElement::Token(tok) if tok.kind() == SyntaxKind::PRE_END_IF => break,
                SyntaxElement::Token(_) => return false,
                SyntaxElement::Node(node) => match node.kind() {
                    SyntaxKind::PRE_REGION_DIR => {}
                    SyntaxKind::PRE_ELSIF_CLAUSE | SyntaxKind::PRE_ELSE_CLAUSE => break,
                    SyntaxKind::EMPTY_STMT
                    | SyntaxKind::PRE_INSERT_DIR
                    | SyntaxKind::PRE_DELETE_DIR
                    | SyntaxKind::PRE_TORN_IF_PART => return true,
                    SyntaxKind::PRE_IF_DIR => {
                        if pre_if_has_continuation_start(node, 0) {
                            return true;
                        }
                        if PreIfDir::cast(node.clone())
                            .is_some_and(|dir| dir.else_clause().is_some())
                        {
                            return false;
                        }
                    }
                    _ => return node_starts_with_expr_continuation(node),
                },
            }
            next = element.next_sibling_or_token();
        }
        let Some(parent) = pre_if.parent() else {
            return false;
        };
        branch = parent;
    }
}

fn preproc_if_of(branch: &SyntaxNode) -> Option<SyntaxNode> {
    match branch.kind() {
        SyntaxKind::PRE_IF_DIR => Some(branch.clone()),
        SyntaxKind::PRE_ELSIF_CLAUSE | SyntaxKind::PRE_ELSE_CLAUSE => {
            branch.parent().filter(|parent| parent.kind() == SyntaxKind::PRE_IF_DIR)
        }
        _ => None,
    }
}

fn pre_if_has_continuation_start(node: &SyntaxNode, depth: usize) -> bool {
    if depth >= MAX_PREPROC_TRY_DEPTH {
        return false;
    }
    let Some(pre_if) = PreIfDir::cast(node.clone()) else {
        return false;
    };
    let branch_continues = |mut nodes: Box<dyn Iterator<Item = SyntaxNode> + '_>| {
        let Some(first) = nodes.find(|n| n.kind() != SyntaxKind::PRE_REGION_DIR) else {
            return false;
        };
        match first.kind() {
            SyntaxKind::EMPTY_STMT
            | SyntaxKind::PRE_INSERT_DIR
            | SyntaxKind::PRE_DELETE_DIR
            | SyntaxKind::PRE_TORN_IF_PART => true,
            SyntaxKind::PRE_IF_DIR => pre_if_has_continuation_start(&first, depth + 1),
            _ => node_starts_with_expr_continuation(&first),
        }
    };

    if branch_continues(Box::new(pre_if.then_body_nodes())) {
        return true;
    }
    for elsif in pre_if.elsif_clauses() {
        if branch_continues(Box::new(elsif.body_nodes())) {
            return true;
        }
    }
    if let Some(else_clause) = pre_if.else_clause() {
        if branch_continues(Box::new(else_clause.body_nodes())) {
            return true;
        }
    }
    false
}

fn node_starts_with_expr_continuation(node: &SyntaxNode) -> bool {
    let Some(first_token) = node
        .descendants_with_tokens()
        .filter_map(|el| el.into_token())
        .find(|tok| !tok.kind().is_trivia())
    else {
        return false;
    };
    matches!(
        first_token.kind(),
        SyntaxKind::SEMICOLON
            | SyntaxKind::PLUS
            | SyntaxKind::MINUS
            | SyntaxKind::STAR
            | SyntaxKind::SLASH
            | SyntaxKind::PERCENT
            | SyntaxKind::EQ
            | SyntaxKind::NEQ
            | SyntaxKind::LT
            | SyntaxKind::LE
            | SyntaxKind::GT
            | SyntaxKind::GE
            | SyntaxKind::KW_AND
            | SyntaxKind::KW_OR
            | SyntaxKind::DOT
            | SyntaxKind::L_BRACKET
            | SyntaxKind::L_PAREN
            | SyntaxKind::COMMA
            | SyntaxKind::R_PAREN
            | SyntaxKind::R_BRACKET
    )
}

/// Whether a `НачатьТранзакцию()` immediately preceding `pre_if` in `stmt_list` is guaranteed to
/// enter `Попытка` in every compilation environment where `stmt_list` itself compiles.
pub(super) fn begin_followed_by_pre_if_try(stmt_list: &SyntaxNode, pre_if: &SyntaxNode) -> bool {
    let active = enclosing_branch_condition(stmt_list);
    continuation_opens_with_try(Some(pre_if.clone()), stmt_list, active.as_ref(), 0)
}

/// `НачатьТранзакцию()` that closes a branch of `Если` hands control straight to the
/// statement after `КонецЕсли`: in `Если СвояТранзакция Тогда НачатьТранзакцию(); КонецЕсли;
/// Попытка` nothing runs between the begin and its `Попытка`. The same holds for a branch of
/// `#Если`. Nested `Если` and `#Если` whose closers also close the enclosing branch are followed
/// outward under the active preprocessor branch condition.
pub(super) fn branch_end_is_followed_by_try(stmt_list: &SyntaxNode) -> bool {
    let active = enclosing_branch_condition(stmt_list);
    continuation_opens_with_try(None, stmt_list, active.as_ref(), 0)
}

fn continuation_opens_with_try(
    start_sibling: Option<SyntaxNode>,
    container: &SyntaxNode,
    active: Option<&PreprocCondition>,
    depth: usize,
) -> bool {
    if depth >= MAX_PREPROC_TRY_DEPTH {
        return false;
    }

    let mut next = start_sibling;
    while let Some(node) = &next {
        if matches!(node.kind(), SyntaxKind::PRE_ELSIF_CLAUSE | SyntaxKind::PRE_ELSE_CLAUSE) {
            next = None;
            break;
        }
        if is_statement_node(node) || node.kind() == SyntaxKind::PRE_IF_DIR {
            break;
        }
        next = node.next_sibling();
    }

    match next {
        Some(node) if node.kind() == SyntaxKind::TRY_STMT => true,
        Some(node) if node.kind() == SyntaxKind::PRE_IF_DIR => {
            let Some(pre_if) = PreIfDir::cast(node.clone()) else {
                return false;
            };

            let c0 = parse_header_condition(&node);
            let then_active = conjoin(active, &c0);
            if is_satisfiable(&then_active)
                && !branch_or_fallthrough_opens_with_try(
                    pre_if.then_body_nodes(),
                    &node,
                    &node,
                    container,
                    &then_active,
                    depth + 1,
                )
            {
                return false;
            }
            let mut negated = PreprocCondition::Not(Box::new(c0));

            for elsif in pre_if.elsif_clauses() {
                let ci = parse_header_condition(elsif.syntax());
                let branch_cond =
                    PreprocCondition::And(Box::new(negated.clone()), Box::new(ci.clone()));
                let elsif_active = conjoin(active, &branch_cond);
                if is_satisfiable(&elsif_active)
                    && !branch_or_fallthrough_opens_with_try(
                        elsif.body_nodes(),
                        elsif.syntax(),
                        &node,
                        container,
                        &elsif_active,
                        depth + 1,
                    )
                {
                    return false;
                }
                negated = PreprocCondition::And(
                    Box::new(negated),
                    Box::new(PreprocCondition::Not(Box::new(ci))),
                );
            }

            let else_active = conjoin(active, &negated);
            if is_satisfiable(&else_active) {
                if let Some(else_clause) = pre_if.else_clause() {
                    if !branch_or_fallthrough_opens_with_try(
                        else_clause.body_nodes(),
                        else_clause.syntax(),
                        &node,
                        container,
                        &else_active,
                        depth + 1,
                    ) {
                        return false;
                    }
                } else if !continuation_opens_with_try(
                    node.next_sibling(),
                    container,
                    Some(&else_active),
                    depth + 1,
                ) {
                    return false;
                }
            }

            true
        }
        Some(_) => false,
        None => {
            let Some(branching) = branching_of(container) else {
                return false;
            };
            let Some(outer) = branching.parent() else {
                return false;
            };
            continuation_opens_with_try(branching.next_sibling(), &outer, active, depth + 1)
        }
    }
}

fn branch_or_fallthrough_opens_with_try(
    mut branch_nodes: impl Iterator<Item = SyntaxNode>,
    branch_container: &SyntaxNode,
    pre_if_node: &SyntaxNode,
    outer_container: &SyntaxNode,
    branch_active: &PreprocCondition,
    depth: usize,
) -> bool {
    match branch_nodes.find(|n| is_statement_node(n) || n.kind() == SyntaxKind::PRE_IF_DIR) {
        Some(first) => {
            continuation_opens_with_try(Some(first), branch_container, Some(branch_active), depth)
        }
        None => continuation_opens_with_try(
            pre_if_node.next_sibling(),
            outer_container,
            Some(branch_active),
            depth,
        ),
    }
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

/// Conjunction of all enclosing `#Если`/`#ИначеЕсли`/`#Иначе` branch conditions active at `node`.
fn enclosing_branch_condition(node: &SyntaxNode) -> Option<PreprocCondition> {
    let mut combined: Option<PreprocCondition> = None;
    let mut prev: Option<SyntaxNode> = None;
    for ancestor in node.ancestors() {
        let clause_cond = match ancestor.kind() {
            SyntaxKind::PRE_IF_DIR => {
                let from_other_clause = prev.as_ref().is_some_and(|child| {
                    matches!(
                        child.kind(),
                        SyntaxKind::PRE_ELSIF_CLAUSE | SyntaxKind::PRE_ELSE_CLAUSE
                    )
                });
                if from_other_clause {
                    None
                } else {
                    Some(parse_header_condition(&ancestor))
                }
            }
            SyntaxKind::PRE_ELSIF_CLAUSE => ancestor.parent().and_then(|parent| {
                let pre_if = PreIfDir::cast(parent.clone())?;
                let mut cond = PreprocCondition::Not(Box::new(parse_header_condition(&parent)));
                for elsif in pre_if.elsif_clauses() {
                    if elsif.syntax() == &ancestor {
                        return Some(PreprocCondition::And(
                            Box::new(cond),
                            Box::new(parse_header_condition(&ancestor)),
                        ));
                    }
                    cond = PreprocCondition::And(
                        Box::new(cond),
                        Box::new(PreprocCondition::Not(Box::new(parse_header_condition(
                            elsif.syntax(),
                        )))),
                    );
                }
                None
            }),
            SyntaxKind::PRE_ELSE_CLAUSE => ancestor.parent().and_then(|parent| {
                let pre_if = PreIfDir::cast(parent.clone())?;
                let mut cond = PreprocCondition::Not(Box::new(parse_header_condition(&parent)));
                for elsif in pre_if.elsif_clauses() {
                    cond = PreprocCondition::And(
                        Box::new(cond),
                        Box::new(PreprocCondition::Not(Box::new(parse_header_condition(
                            elsif.syntax(),
                        )))),
                    );
                }
                Some(cond)
            }),
            _ => None,
        };
        if let Some(cond) = clause_cond {
            combined = Some(conjoin(combined.as_ref(), &cond));
        }
        prev = Some(ancestor);
    }
    combined
}

fn conjoin(lhs: Option<&PreprocCondition>, rhs: &PreprocCondition) -> PreprocCondition {
    match lhs {
        Some(left) => PreprocCondition::And(Box::new(left.clone()), Box::new(rhs.clone())),
        None => rhs.clone(),
    }
}

/// Whether `cond` can hold in at least one 1C execution environment. Unrecognized symbols or
/// malformed conditions return `true` conservatively unless recognized operands contradict.
fn is_satisfiable(cond: &PreprocCondition) -> bool {
    if cond.is_contradiction() {
        return false;
    }
    if !cond.is_env_modelled() {
        return true;
    }
    for env in EnvFlags::ALL.iter() {
        if cond.eval_with(env, Some(false)) != Some(false)
            || cond.eval_with(env, Some(true)) != Some(false)
        {
            return true;
        }
    }
    for runtime in [
        PreprocSymbol::MobileAppClient,
        PreprocSymbol::MobileAppServer,
        PreprocSymbol::MobileStandaloneServer,
    ] {
        if cond.eval_mobile_app(runtime) != Some(false) {
            return true;
        }
    }
    false
}
