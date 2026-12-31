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
    let incoming_unterm = ctx.unterminated_expr_envs;
    let incoming_torn = ctx.torn_tail_envs;
    let mut remaining = outer_env;
    let mut outgoing_unterm = EnvScope::empty();
    let directive_id = ctx.alloc_preproc_directive_id();
    let mut arm_idx = 0u32;

    let then_env = remaining.take_branch(&condition);
    ctx.current_env = then_env;
    ctx.unterminated_expr_envs = incoming_unterm.intersect(then_env);
    ctx.torn_tail_envs = ctx.unterminated_expr_envs;
    ctx.preproc_arm_stack.push((directive_id, arm_idx));
    let then_branch = lower_stmt_list(ctx, node);
    ctx.preproc_arm_stack.pop();
    outgoing_unterm = outgoing_unterm.union(ctx.unterminated_expr_envs.intersect(then_env));

    let mut elsif_branches = Vec::new();
    let mut elsif_conditions = Vec::new();
    for elsif in node.children().filter(|n| n.kind() == SyntaxKind::PRE_ELSIF_CLAUSE) {
        let elsif_cond_node = elsif.children().find(|n| n.kind() == SyntaxKind::PRE_EXPR);
        let elsif_cond_range =
            elsif_cond_node.as_ref().map(|n| n.text_range()).unwrap_or_else(|| elsif.text_range());
        let elsif_cond = parse_header_condition(&elsif);

        let elsif_directive_range = get_directive_header_range(&elsif);
        arm_idx += 1;
        let elsif_env = remaining.take_branch(&elsif_cond);
        ctx.current_env = elsif_env;
        ctx.unterminated_expr_envs = incoming_unterm.intersect(elsif_env);
        ctx.torn_tail_envs = ctx.unterminated_expr_envs;
        ctx.preproc_arm_stack.push((directive_id, arm_idx));
        let elsif_body = lower_stmt_list(ctx, &elsif);
        ctx.preproc_arm_stack.pop();
        outgoing_unterm = outgoing_unterm.union(ctx.unterminated_expr_envs.intersect(elsif_env));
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
            ctx.unterminated_expr_envs = incoming_unterm.intersect(remaining);
            ctx.torn_tail_envs = ctx.unterminated_expr_envs;
            ctx.preproc_arm_stack.push((directive_id, arm_idx));
            let stmts = lower_stmt_list(ctx, &else_node).into_boxed_slice();
            ctx.preproc_arm_stack.pop();
            outgoing_unterm =
                outgoing_unterm.union(ctx.unterminated_expr_envs.intersect(remaining));
            stmts
        });
    if else_branch.is_none() {
        outgoing_unterm = outgoing_unterm.union(incoming_unterm.intersect(remaining));
    }
    ctx.current_env = outer_env;
    ctx.unterminated_expr_envs = incoming_unterm.without(outer_env).union(outgoing_unterm);
    ctx.torn_tail_envs = incoming_torn.without(outer_env).union(outgoing_unterm);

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

/// Raw header text of a `#Если`/`#ИначеЕсли` directive up through `Тогда`/`Then` on its first
/// line, so single-line directives (`#Если Сервер Тогда ... #КонецЕсли`) parse the same header
/// in both lowering and `ConditionalTree` while malformed/multi-line headers stay rejected.
pub(crate) fn directive_header_line(node: &SyntaxNode) -> String {
    let start = node.text_range().start();
    let full = node.text().to_string();
    let prefix = if let Some(then_tok) = node
        .children_with_tokens()
        .filter_map(|el| el.into_token())
        .find(|tok| tok.kind() == SyntaxKind::KW_THEN)
    {
        let len = usize::from(then_tok.text_range().end() - start);
        full.get(..len).unwrap_or("")
    } else {
        full.as_str()
    };
    prefix.lines().next().unwrap_or("").to_owned()
}

/// Parse the branch condition from the directive's raw header text up through `Тогда`/`Then`.
///
/// The raw header — not the `PRE_EXPR` node — is authoritative so parser error recovery cannot
/// turn a malformed condition into a valid prefix, while stopping at `KW_THEN` keeps single-line
/// directives (`#Если Сервер Тогда А = 1; #КонецЕсли`) parseable.
pub(crate) fn parse_header_condition(node: &SyntaxNode) -> PreprocCondition {
    let header = directive_header_line(node);
    PreprocCondition::parse_directive_header(&header)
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

pub(super) fn is_preproc_branch(node: &SyntaxNode) -> bool {
    matches!(
        node.kind(),
        SyntaxKind::PRE_IF_DIR | SyntaxKind::PRE_ELSIF_CLAUSE | SyntaxKind::PRE_ELSE_CLAUSE
    )
}

/// Environment mask in which `node` counts as a standalone statement on its line, or `None`
/// when `node` is only a torn expression continuation after a preprocessor boundary.
pub(super) fn line_tracking_env(ctx: &LoweringCtx, node: &SyntaxNode) -> Option<EnvScope> {
    if node.kind() != SyntaxKind::CALL_STMT
        || ctx.current_env.is_dead()
        || ctx.torn_tail_envs.is_dead()
    {
        return Some(ctx.current_env);
    }
    let Some(first_kind) = first_non_trivia_token_kind(node) else {
        return Some(ctx.current_env);
    };
    if !is_expr_continuation_token(first_kind, true) {
        return Some(ctx.current_env);
    }
    let torn_envs = ctx.torn_tail_envs.intersect(ctx.current_env);
    if torn_envs.is_dead() {
        return Some(ctx.current_env);
    }
    // Only `(` can start a valid standalone call statement in environments where no expression
    // remained open (e.g. `(А).Количество()`); operators, `.`, `[`, string tails, etc. are purely
    // torn continuations.
    if first_kind != SyntaxKind::L_PAREN {
        return None;
    }
    let standalone = ctx.current_env.without(torn_envs);
    (!standalone.is_dead()).then_some(standalone)
}

/// Updates open-expression and torn-tail tracking for opaque inline extension directives
/// (`#Вставка`, `#Удаление`) and torn conditional fragments (`PRE_TORN_IF_PART`).
pub(super) fn apply_inline_directive_state(ctx: &mut LoweringCtx, node: &SyntaxNode) {
    match node.kind() {
        SyntaxKind::PRE_INSERT_DIR => {
            let last_body_token = node
                .children_with_tokens()
                .filter_map(|el| el.into_token())
                .filter(|tok| {
                    !tok.kind().is_trivia()
                        && !matches!(
                            tok.kind(),
                            SyntaxKind::PRE_INSERT | SyntaxKind::PRE_END_INSERT
                        )
                })
                .last();
            match last_body_token.map(|tok| tok.kind()) {
                Some(SyntaxKind::SEMICOLON) => {
                    ctx.unterminated_expr_envs =
                        ctx.unterminated_expr_envs.without(ctx.current_env);
                    ctx.torn_tail_envs = ctx.torn_tail_envs.without(ctx.current_env);
                }
                None => {
                    ctx.torn_tail_envs = ctx
                        .torn_tail_envs
                        .union(ctx.unterminated_expr_envs.intersect(ctx.current_env));
                }
                Some(_) => {
                    ctx.unterminated_expr_envs = ctx.unterminated_expr_envs.union(ctx.current_env);
                    ctx.torn_tail_envs = ctx.torn_tail_envs.union(ctx.current_env);
                }
            }
        }
        SyntaxKind::PRE_DELETE_DIR | SyntaxKind::PRE_TORN_IF_PART => {
            ctx.torn_tail_envs =
                ctx.torn_tail_envs.union(ctx.unterminated_expr_envs.intersect(ctx.current_env));
        }
        _ => {}
    }
}

/// Updates `ctx`'s open-expression and torn-tail environment masks after lowering `stmt`,
/// mirroring `Parser::unterminated_expr` across `#Если` boundaries.
pub(super) fn advance_unterminated_state(ctx: &mut LoweringCtx, stmt: &SyntaxNode) {
    let leaves_open = match stmt.kind() {
        SyntaxKind::ASSIGN_STMT
        | SyntaxKind::RETURN_STMT
        | SyntaxKind::RAISE_STMT
        | SyntaxKind::EXECUTE_STMT
        | SyntaxKind::ADD_HANDLER_STMT
        | SyntaxKind::REMOVE_HANDLER_STMT => !super::stmt::has_trailing_semicolon(stmt),
        SyntaxKind::CALL_STMT => {
            !super::stmt::should_skip_semicolon_check(stmt)
                && !super::stmt::has_trailing_semicolon(stmt)
        }
        _ => false,
    };

    ctx.torn_tail_envs = ctx.torn_tail_envs.without(ctx.current_env);
    if leaves_open {
        ctx.unterminated_expr_envs = ctx.unterminated_expr_envs.union(ctx.current_env);
    } else {
        ctx.unterminated_expr_envs = ctx.unterminated_expr_envs.without(ctx.current_env);
    }
}

/// Environments within `scope` where `child` (without its own trailing `;`) is NOT continued by
/// an expression tail or shared `;` past `#КонецЕсли`. Returns `EnvScope::empty()` when no live
/// environment needs a `;` or when any live environment continues the expression itself (where
/// `Fix::safe` inserting `;` would break that compilation variant).
pub(super) fn missing_semicolon_uncovered_envs(
    stmt_list: &SyntaxNode,
    child: &SyntaxNode,
    scope: EnvScope,
) -> EnvScope {
    if !is_preproc_branch(stmt_list) {
        return scope;
    }
    if scope.is_dead() {
        return EnvScope::empty();
    }
    let allow_adjacent_string = ends_with_string_literal(child);
    let (uncovered, any_expr_cont) = tail_continuation_outcome(
        child.next_sibling_or_token(),
        stmt_list,
        scope,
        allow_adjacent_string,
    );
    if any_expr_cont {
        EnvScope::empty()
    } else {
        uncovered
    }
}

struct PreIfTailOutcome {
    uncovered: EnvScope,
    fallthrough: EnvScope,
    any_expr_cont: bool,
}

fn tail_continuation_outcome(
    mut start_elem: Option<SyntaxElement>,
    container: &SyntaxNode,
    mut scope: EnvScope,
    allow_adjacent_string: bool,
) -> (EnvScope, bool) {
    let mut current_container = container.clone();
    let mut total_uncovered = EnvScope::empty();
    let mut any_expr_cont = false;

    loop {
        if scope.is_dead() {
            return (total_uncovered, any_expr_cont);
        }

        let mut next = start_elem.take();
        let mut next_pre_if: Option<SyntaxNode> = None;

        while let Some(element) = next {
            match &element {
                SyntaxElement::Token(tok) if tok.kind().is_trivia() => {}
                SyntaxElement::Token(tok) if tok.kind() == SyntaxKind::SEMICOLON => {
                    return (total_uncovered, any_expr_cont);
                }
                SyntaxElement::Token(tok) if tok.kind() == SyntaxKind::PRE_END_IF => break,
                SyntaxElement::Token(_) => {
                    return (total_uncovered.union(scope), any_expr_cont);
                }
                SyntaxElement::Node(node) => match node.kind() {
                    SyntaxKind::PRE_REGION_DIR => {}
                    SyntaxKind::PRE_ELSIF_CLAUSE | SyntaxKind::PRE_ELSE_CLAUSE => break,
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
            let outcome = inspect_pre_if_tail(&pre_if_node, scope, allow_adjacent_string, 0);
            total_uncovered = total_uncovered.union(outcome.uncovered);
            any_expr_cont |= outcome.any_expr_cont;
            scope = outcome.fallthrough;
            start_elem = pre_if_node.next_sibling_or_token();
            continue;
        }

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

/// Inspects only the interior of `pre_if_node` (never walking past its `#КонецЕсли`), merging
/// every branch that reaches the end of `pre_if_node` into a single `fallthrough` mask.
fn inspect_pre_if_tail(
    pre_if_node: &SyntaxNode,
    scope: EnvScope,
    allow_adjacent_string: bool,
    depth: usize,
) -> PreIfTailOutcome {
    if depth >= MAX_NESTED_PREPROC_DEPTH || scope.is_dead() {
        return PreIfTailOutcome {
            uncovered: EnvScope::empty(),
            fallthrough: EnvScope::empty(),
            any_expr_cont: false,
        };
    }
    let Some(pre_if) = PreIfDir::cast(pre_if_node.clone()) else {
        return PreIfTailOutcome {
            uncovered: scope,
            fallthrough: EnvScope::empty(),
            any_expr_cont: false,
        };
    };

    let mut remaining = scope;
    let mut uncovered = EnvScope::empty();
    let mut fallthrough = EnvScope::empty();
    let mut any_expr_cont = false;

    let mut visit_branch = |branch_node: &SyntaxNode, branch_scope: EnvScope| {
        if branch_scope.is_dead() {
            return;
        }
        let out = inspect_branch_tail(branch_node, branch_scope, allow_adjacent_string, depth + 1);
        uncovered = uncovered.union(out.uncovered);
        fallthrough = fallthrough.union(out.fallthrough);
        any_expr_cont |= out.any_expr_cont;
    };

    let then_scope = remaining.take_branch(&parse_header_condition(pre_if_node));
    visit_branch(pre_if_node, then_scope);

    for elsif in pre_if.elsif_clauses() {
        let elsif_scope = remaining.take_branch(&parse_header_condition(elsif.syntax()));
        visit_branch(elsif.syntax(), elsif_scope);
    }

    if let Some(else_clause) = pre_if.else_clause() {
        visit_branch(else_clause.syntax(), remaining);
    } else {
        fallthrough = fallthrough.union(remaining);
    }

    PreIfTailOutcome { uncovered, fallthrough, any_expr_cont }
}

fn inspect_branch_tail(
    branch: &SyntaxNode,
    mut scope: EnvScope,
    allow_adjacent_string: bool,
    depth: usize,
) -> PreIfTailOutcome {
    let mut uncovered = EnvScope::empty();
    let mut any_expr_cont = false;
    let mut next = first_body_element(branch);

    while let Some(element) = next {
        if scope.is_dead() {
            break;
        }
        match &element {
            SyntaxElement::Token(tok) if tok.kind().is_trivia() => {}
            SyntaxElement::Token(tok) if tok.kind() == SyntaxKind::SEMICOLON => {
                scope = EnvScope::empty();
                break;
            }
            SyntaxElement::Token(tok) if tok.kind() == SyntaxKind::PRE_END_IF => break,
            SyntaxElement::Token(_) => {
                uncovered = uncovered.union(scope);
                scope = EnvScope::empty();
                break;
            }
            SyntaxElement::Node(node) => match node.kind() {
                SyntaxKind::PRE_REGION_DIR => {}
                SyntaxKind::PRE_ELSIF_CLAUSE | SyntaxKind::PRE_ELSE_CLAUSE => break,
                SyntaxKind::EMPTY_STMT => {
                    scope = EnvScope::empty();
                    break;
                }
                SyntaxKind::PRE_INSERT_DIR
                | SyntaxKind::PRE_DELETE_DIR
                | SyntaxKind::PRE_TORN_IF_PART => {
                    any_expr_cont = true;
                    scope = EnvScope::empty();
                    break;
                }
                SyntaxKind::PRE_IF_DIR => {
                    let nested = inspect_pre_if_tail(node, scope, allow_adjacent_string, depth);
                    uncovered = uncovered.union(nested.uncovered);
                    any_expr_cont |= nested.any_expr_cont;
                    scope = nested.fallthrough;
                }
                _ => {
                    if node_starts_with_expr_continuation(node, allow_adjacent_string) {
                        any_expr_cont = true;
                    } else {
                        uncovered = uncovered.union(scope);
                    }
                    scope = EnvScope::empty();
                    break;
                }
            },
        }
        next = element.next_sibling_or_token();
    }

    PreIfTailOutcome { uncovered, fallthrough: scope, any_expr_cont }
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

fn first_non_trivia_token_kind(node: &SyntaxNode) -> Option<SyntaxKind> {
    node.descendants_with_tokens()
        .filter_map(|el| el.into_token())
        .find(|tok| !tok.kind().is_trivia())
        .map(|tok| tok.kind())
}

fn is_expr_continuation_token(kind: SyntaxKind, allow_adjacent_string: bool) -> bool {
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

fn node_starts_with_expr_continuation(node: &SyntaxNode, allow_adjacent_string: bool) -> bool {
    first_non_trivia_token_kind(node)
        .is_some_and(|kind| is_expr_continuation_token(kind, allow_adjacent_string))
}

/// Environments within `scope` where a `НачатьТранзакцию()` immediately preceding `pre_if` in
/// `stmt_list` is NOT immediately followed by `Попытка`.
pub(super) fn begin_pre_if_uncovered_by_try(
    stmt_list: &SyntaxNode,
    pre_if: &SyntaxNode,
    scope: EnvScope,
    consume_shared_semicolon: bool,
) -> EnvScope {
    continuation_uncovered_by_try(Some(pre_if.clone()), stmt_list, scope, consume_shared_semicolon)
}

/// Environments within `scope` where a `НачатьТранзакцию()` closing `stmt_list` is NOT
/// immediately followed by `Попытка` after exiting enclosing `Если` / `#Если` branches.
pub(super) fn branch_end_uncovered_by_try(
    stmt_list: &SyntaxNode,
    scope: EnvScope,
    consume_shared_semicolon: bool,
) -> EnvScope {
    continuation_uncovered_by_try(None, stmt_list, scope, consume_shared_semicolon)
}

#[derive(Clone, Copy)]
struct TryCarry {
    /// Environments still allowed to skip one shared terminator `EMPTY_STMT`.
    with_semi: EnvScope,
    /// Environments that already consumed (or did not need) a shared terminator `;`.
    without_semi: EnvScope,
}

impl TryCarry {
    const fn empty() -> Self {
        Self { with_semi: EnvScope::empty(), without_semi: EnvScope::empty() }
    }

    fn is_dead(self) -> bool {
        self.with_semi.is_dead() && self.without_semi.is_dead()
    }

    fn union(self, other: Self) -> Self {
        Self {
            with_semi: self.with_semi.union(other.with_semi),
            without_semi: self.without_semi.union(other.without_semi),
        }
    }

    fn all_envs(self) -> EnvScope {
        self.with_semi.union(self.without_semi)
    }

    fn take_branch(&mut self, cond: &PreprocCondition) -> Self {
        Self {
            with_semi: self.with_semi.take_branch(cond),
            without_semi: self.without_semi.take_branch(cond),
        }
    }
}

fn continuation_uncovered_by_try(
    mut start_sibling: Option<SyntaxNode>,
    container: &SyntaxNode,
    scope: EnvScope,
    consume_shared_semicolon: bool,
) -> EnvScope {
    let mut current_container = container.clone();
    let mut carry = if consume_shared_semicolon {
        TryCarry { with_semi: scope, without_semi: EnvScope::empty() }
    } else {
        TryCarry { with_semi: EnvScope::empty(), without_semi: scope }
    };
    let mut total_uncovered = EnvScope::empty();

    loop {
        if carry.is_dead() {
            return total_uncovered;
        }

        let mut next = start_sibling.take();
        while let Some(node) = &next {
            if matches!(node.kind(), SyntaxKind::PRE_ELSIF_CLAUSE | SyntaxKind::PRE_ELSE_CLAUSE) {
                next = None;
                break;
            }
            if node.kind() == SyntaxKind::EMPTY_STMT {
                total_uncovered = total_uncovered.union(carry.without_semi);
                carry = TryCarry { with_semi: EnvScope::empty(), without_semi: carry.with_semi };
                if carry.is_dead() {
                    return total_uncovered;
                }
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
                // Inspect only inside `node`; every nested empty `#Если` merges back into `carry`
                // so sequential directives stay O(N) without accumulating recursion depth.
                let (unc, fallthrough) = inspect_pre_if_try(&node, carry, 0);
                total_uncovered = total_uncovered.union(unc);
                carry = fallthrough;
                start_sibling = node.next_sibling();
            }
            Some(_) => return total_uncovered.union(carry.all_envs()),
            None => {
                let Some(branching) = branching_of(&current_container) else {
                    return total_uncovered.union(carry.all_envs());
                };
                let Some(outer) = branching.parent() else {
                    return total_uncovered.union(carry.all_envs());
                };
                start_sibling = branching.next_sibling();
                current_container = outer;
            }
        }
    }
}

/// Inspects only the interior of `pre_if_node`, returning `(uncovered, fallthrough)` without
/// walking past its `#КонецЕсли`.
fn inspect_pre_if_try(
    pre_if_node: &SyntaxNode,
    carry: TryCarry,
    depth: usize,
) -> (EnvScope, TryCarry) {
    if depth >= MAX_NESTED_PREPROC_DEPTH || carry.is_dead() {
        return (EnvScope::empty(), TryCarry::empty());
    }
    let Some(pre_if) = PreIfDir::cast(pre_if_node.clone()) else {
        return (carry.all_envs(), TryCarry::empty());
    };

    let mut remaining = carry;
    let mut uncovered = EnvScope::empty();
    let mut fallthrough = TryCarry::empty();

    let then_carry = remaining.take_branch(&parse_header_condition(pre_if_node));
    if !then_carry.is_dead() {
        let (unc, ft) = inspect_branch_try(pre_if.then_body_nodes(), then_carry, depth + 1);
        uncovered = uncovered.union(unc);
        fallthrough = fallthrough.union(ft);
    }

    for elsif in pre_if.elsif_clauses() {
        let elsif_carry = remaining.take_branch(&parse_header_condition(elsif.syntax()));
        if !elsif_carry.is_dead() {
            let (unc, ft) = inspect_branch_try(elsif.body_nodes(), elsif_carry, depth + 1);
            uncovered = uncovered.union(unc);
            fallthrough = fallthrough.union(ft);
        }
    }

    if let Some(else_clause) = pre_if.else_clause() {
        if !remaining.is_dead() {
            let (unc, ft) = inspect_branch_try(else_clause.body_nodes(), remaining, depth + 1);
            uncovered = uncovered.union(unc);
            fallthrough = fallthrough.union(ft);
        }
    } else {
        fallthrough = fallthrough.union(remaining);
    }

    (uncovered, fallthrough)
}

fn inspect_branch_try(
    branch_nodes: impl Iterator<Item = SyntaxNode>,
    mut carry: TryCarry,
    depth: usize,
) -> (EnvScope, TryCarry) {
    let mut uncovered = EnvScope::empty();
    for node in branch_nodes {
        if carry.is_dead() {
            break;
        }
        if node.kind() == SyntaxKind::EMPTY_STMT {
            uncovered = uncovered.union(carry.without_semi);
            carry = TryCarry { with_semi: EnvScope::empty(), without_semi: carry.with_semi };
            continue;
        }
        if node.kind() == SyntaxKind::TRY_STMT {
            return (uncovered, TryCarry::empty());
        }
        if node.kind() == SyntaxKind::PRE_IF_DIR {
            let (nested_unc, nested_ft) = inspect_pre_if_try(&node, carry, depth);
            uncovered = uncovered.union(nested_unc);
            carry = nested_ft;
            continue;
        }
        if is_statement_node(&node) {
            return (uncovered.union(carry.all_envs()), TryCarry::empty());
        }
    }
    (uncovered, carry)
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
