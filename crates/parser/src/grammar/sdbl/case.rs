//! `ВЫБОР … КОНЕЦ` and its recovery.

use crate::event::NodeKind;
use crate::parser::recovery::CaseScan;
use crate::parser::Parser;

use super::expressions::expression;
use super::select;

#[derive(Clone, Copy)]
enum Target {
    Word,
    End,
}

pub(super) fn case_expr(p: &mut Parser) {
    let m = p.start();
    let outer_cases_in_group = p.outer_cases_in_group();
    let is_nested = outer_cases_in_group > 0;
    let outer_expects_then = p.outer_expects_then();

    p.bump();

    p.in_case(|p| {
        let is_searched_case = p.at_keyword("WHEN") || p.at_keyword("КОГДА");

        if !is_searched_case {
            expression(p);
        }

        let mut has_when = false;
        let mut last_branch_has_value = true;
        while p.at_keyword("WHEN") || p.at_keyword("КОГДА") {
            has_when = true;
            last_branch_has_value = when_clause(p);
        }

        if !has_when && !p.missing_word_reported_here() {
            p.error_custom("в выражении CASE отсутствует 'КОГДА' / 'WHEN'");
        }

        if p.at_keyword("ELSE") || p.at_keyword("ИНАЧЕ") {
            p.bump();
            branch_value(p);
            last_branch_has_value = true;
        }

        if p.at_keyword("END") || p.at_keyword("КОНЕЦ") {
            p.bump();
        } else {
            if last_branch_has_value && !p.missing_word_reported_here() {
                p.error_missing_word("ожидалось 'КОНЕЦ' / 'END' в выражении CASE");
            }
            // Inside a nested `ВЫБОР`, a `КОГДА`/`ИНАЧЕ` resumes the enclosing `ВЫБОР`. A `ТОГДА`
            // when nested inside a `КОГДА` condition also resumes the enclosing `ВЫБОР`, unless
            // enough unmatched `КОНЕЦ` tokens stand ahead for all enclosing `ВЫБОР`s in this group
            // plus this inner one (meaning this `ТОГДА` is stray inside a closed inner `ВЫБОР`).
            let outer_then_resumes =
                outer_expects_then && at_then(p) && !has_own_end_ahead(p, outer_cases_in_group);
            let outer_resumes = is_nested
                && (p.at_keyword("WHEN")
                    || p.at_keyword("КОГДА")
                    || p.at_keyword("ELSE")
                    || p.at_keyword("ИНАЧЕ")
                    || outer_then_resumes);
            let mut closed = false;
            if !outer_resumes {
                // The branches may have stopped at text out of order, with the `КОНЕЦ` further on.
                // At top level more than one `КОНЕЦ` belongs here when the text has lost an inner
                // `ВЫБОР`; inside a nested `ВЫБОР` a second `КОНЕЦ` closes the outer one.
                while let Some(len) = tokens_before(p, Target::End) {
                    skip(p, len, None);
                    p.bump();
                    p.missing_word_goes_on();
                    closed = true;
                    if is_nested {
                        break;
                    }
                }
            }
            let at_brace_extension = p.at(T![LBrace])
                && (has_closing_brace_ahead(p)
                    || p.ahead(1, |p| select::at_sdbl_keyword(p, "SELECT", "ВЫБРАТЬ")));
            let field_goes_on = p.at(T![Comma])
                || at_alias(p, 0)
                || at_implicit_alias(p)
                || at_brace_extension
                || select::is_clause_keyword(p);
            if !closed
                && !outer_resumes
                && !field_goes_on
                && !p.at_end()
                && !p.at_statement_separator()
            {
                // One stray token goes with the error. Whatever is behind it is read by the rule
                // that holds the `ВЫБОР`: it may be the alias of the field, even without a `КАК`.
                skip(p, 1, None);
            }
        }
    });

    m.complete(p, NodeKind::SdblCaseExpr);
}

/// Returns whether a word of the `ВЫБОР` follows the branch. One that broke off before that has
/// been reported, and a missing `КОНЕЦ` would be a second error about the same text.
fn when_clause(p: &mut Parser) -> bool {
    let m = p.start();

    p.bump();
    let checkpoint = p.error_checkpoint();

    p.in_when_condition(expression);

    let mut goes_on = true;
    if !at_then(p) {
        if !p.has_error_here_since(checkpoint) {
            p.error_missing_word("ожидалось 'ТОГДА' / 'THEN' после условия 'КОГДА' / 'WHEN'");
        }
        match tokens_before(p, Target::Word) {
            None => goes_on = false,
            Some(0) => {}
            Some(len) => {
                // Up to any word but `ТОГДА` this is the value, if it reads as one.
                let is_value = !p.ahead(len, at_then) && p.attempt(len, expression);
                if !is_value {
                    skip(p, len, None);
                }
            }
        }
    }
    if at_then(p) {
        p.bump();
        branch_value(p);
    }

    m.complete(p, NodeKind::SdblWhenClause);
    goes_on
}

fn at_then(p: &Parser) -> bool {
    p.at_keyword("THEN") || p.at_keyword("ТОГДА")
}

/// Reads the value of a branch and skips what stands between it and the next word of the
/// `ВЫБОР`: the word would otherwise become the alias of the field, and the rest of the query
/// would leave the tree.
fn branch_value(p: &mut Parser) {
    let checkpoint = p.error_checkpoint();
    expression(p);

    if let Some(len @ 1..) = tokens_before(p, Target::Word) {
        let report = !p.has_error_here_since(checkpoint);
        skip(p, len, report.then_some("пропуск некорректного фрагмента"));
    }
}

/// How many tokens stand before the next target word of the `ВЫБОР` being read, in O(1) via a
/// table precomputed once over the input. `None` when the field or the clause ends first.
fn tokens_before(p: &mut Parser, target: Target) -> Option<usize> {
    let start = p.token_pos();
    let end = p.end();
    if start >= end {
        return None;
    }
    let scan = p.sdbl_case_scan(start, build_case_scan);
    let in_group = p.open_group_count() > 0;
    let found = match (target, in_group) {
        (Target::Word, false) => scan.word_top,
        (Target::Word, true) => scan.word_in_group,
        (Target::End, false) => scan.end_top,
        (Target::End, true) => scan.end_in_group,
    };
    (found != u32::MAX && (found as usize) < end).then(|| found as usize - start)
}

/// Whether at least `outer_cases_in_group + 1` unmatched `END`/`КОНЕЦ` tokens stand ahead at
/// this group level: enough for every enclosing `ВЫБОР` plus the current inner one.
fn has_own_end_ahead(p: &mut Parser, outer_cases_in_group: usize) -> bool {
    let mut pos = p.token_pos();
    let end = p.end();
    let in_group = p.open_group_count() > 0;
    for _ in 0..=outer_cases_in_group {
        if pos >= end {
            return false;
        }
        let scan = p.sdbl_case_scan(pos, build_case_scan);
        let found = if in_group { scan.end_in_group } else { scan.end_top };
        if found == u32::MAX || (found as usize) >= end {
            return false;
        }
        pos = found as usize + 1;
    }
    true
}

/// Whether the `{` at the cursor has a matching `}` before the end of the current slice/statement.
fn has_closing_brace_ahead(p: &mut Parser) -> bool {
    let pos = p.token_pos();
    let end = p.end();
    if pos >= end {
        return false;
    }
    let close = p.sdbl_case_scan(pos, build_case_scan).brace_close;
    close != u32::MAX && (close as usize) < end
}

#[derive(Clone, Copy)]
enum Role {
    Other,
    Stop,
    RParen,
    LParen,
    CaseOpen,
    CaseEnd,
    CaseWord,
}

/// Precomputes O(1) `CASE` recovery targets for every token position in two linear passes.
/// Respects `{…}` brace opacity for parens, qualifying dots (`Т.Конец` / `End.A` vs `.\nDROP`),
/// clause/query boundaries, and nested `CASE … END` balance.
fn build_case_scan(p: &mut Parser) -> Vec<CaseScan> {
    let total = p.end();
    let mut jumps = vec![u32::MAX; total];
    let mut brace_closes = vec![u32::MAX; total];
    let mut roles = vec![Role::Other; total];
    let mut paren_stack: Vec<(usize, usize)> = Vec::new();
    let mut brace_stack: Vec<(usize, usize)> = Vec::new();
    let mut case_stack: Vec<usize> = Vec::new();
    let mut after_a_dot = false;
    let mut after_a_receiver = false;

    for (pos, role) in roles.iter_mut().enumerate() {
        let Some(kind) = p.nth(pos) else { break };
        let reaches_here = after_a_dot && !p.ahead(pos, Parser::a_line_break_precedes);
        let qualifier_before_dot = pos + 1 < total && p.nth(pos + 1) == Some(T![Dot]);
        let mut closed_a_paren = false;

        *role = match kind {
            T![Semicolon] => {
                paren_stack.clear();
                brace_stack.clear();
                case_stack.clear();
                Role::Stop
            }
            T![LBrace] => {
                brace_stack.push((pos, paren_stack.len()));
                Role::Other
            }
            T![RBrace] => {
                if let Some((open_brace, base)) = brace_stack.pop() {
                    brace_closes[open_brace] = pos as u32;
                    paren_stack.truncate(base);
                }
                Role::Other
            }
            T![LParen] => {
                paren_stack.push((pos, case_stack.len()));
                Role::LParen
            }
            T![RParen] => {
                let brace_base = brace_stack.last().map_or(0, |&(_, base)| base);
                if paren_stack.len() > brace_base {
                    if let Some((open, saved_cases)) = paren_stack.pop() {
                        jumps[open] = pos as u32;
                        case_stack.truncate(saved_cases);
                        closed_a_paren = true;
                    }
                    Role::RParen
                } else if brace_stack.is_empty() {
                    Role::RParen
                } else {
                    Role::Other
                }
            }
            T![Comma] => {
                let base = paren_stack.last().map_or(0, |&(_, saved)| saved);
                case_stack.truncate(base);
                Role::Stop
            }
            // `AS`/`КАК` followed by an alias name is never a field name after a dangling dot
            // (same rule as `expressions.rs::column_or_function`), so keep it as a boundary.
            _ if at_alias(p, pos) => {
                let base = paren_stack.last().map_or(0, |&(_, saved)| saved);
                case_stack.truncate(base);
                Role::Stop
            }
            _ if reaches_here || qualifier_before_dot => Role::Other,
            _ if p.nth_at_keyword(pos, "CASE") || p.nth_at_keyword(pos, "ВЫБОР") => {
                case_stack.push(pos);
                Role::CaseOpen
            }
            _ if p.nth_at_keyword(pos, "END") || p.nth_at_keyword(pos, "КОНЕЦ") => {
                let base = paren_stack.last().map_or(0, |&(_, saved)| saved);
                if case_stack.len() > base {
                    if let Some(open) = case_stack.pop() {
                        jumps[open] = pos as u32;
                    }
                }
                Role::CaseEnd
            }
            _ if p.nth_at_keyword(pos, "WHEN")
                || p.nth_at_keyword(pos, "КОГДА")
                || p.nth_at_keyword(pos, "THEN")
                || p.nth_at_keyword(pos, "ТОГДА")
                || p.nth_at_keyword(pos, "ELSE")
                || p.nth_at_keyword(pos, "ИНАЧЕ") =>
            {
                Role::CaseWord
            }
            _ if p.ahead(pos, select::is_clause_keyword)
                || p.ahead(pos, super::at_query_boundary) =>
            {
                let base = paren_stack.last().map_or(0, |&(_, saved)| saved);
                case_stack.truncate(base);
                Role::Stop
            }
            _ => Role::Other,
        };

        after_a_dot = kind == T![Dot] && after_a_receiver;
        after_a_receiver = (qualifier_before_dot && kind == T![Ident])
            || p.ahead(pos, |p| super::ends_a_name(p, reaches_here, closed_a_paren));
    }

    let mut scan = vec![CaseScan::NONE; total + 1];
    for pos in (0..total).rev() {
        let next = scan[pos + 1];
        let mut entry = match roles[pos] {
            Role::Stop => CaseScan::NONE,
            Role::RParen => CaseScan {
                word_top: next.word_top,
                end_top: next.end_top,
                word_in_group: u32::MAX,
                end_in_group: u32::MAX,
                brace_close: u32::MAX,
            },
            Role::LParen => {
                let close = jumps[pos];
                if close != u32::MAX {
                    scan[close as usize + 1]
                } else {
                    next
                }
            }
            Role::CaseOpen => {
                let close = jumps[pos];
                if close != u32::MAX {
                    scan[close as usize + 1]
                } else {
                    CaseScan::NONE
                }
            }
            Role::CaseEnd => {
                let at = pos as u32;
                CaseScan {
                    word_top: at,
                    word_in_group: at,
                    end_top: at,
                    end_in_group: at,
                    brace_close: u32::MAX,
                }
            }
            Role::CaseWord => {
                let at = pos as u32;
                CaseScan {
                    word_top: at,
                    word_in_group: at,
                    end_top: next.end_top,
                    end_in_group: next.end_in_group,
                    brace_close: u32::MAX,
                }
            }
            Role::Other => next,
        };
        entry.brace_close = brace_closes[pos];
        scan[pos] = entry;
    }
    scan.pop();
    scan
}

/// Whether the current token is an implicit field alias (without `КАК`), directly followed by the
/// end of the selected field.
fn at_implicit_alias(p: &mut Parser) -> bool {
    select::at_an_alias_name(p)
        && (matches!(p.nth(1), None | Some(T![Comma] | T![Semicolon] | T![RParen] | T![LBrace]))
            || p.ahead(1, select::is_clause_keyword)
            || p.ahead(1, super::at_query_boundary))
}

/// Whether an alias with its `КАК` stands `n` tokens ahead. Without a name behind it, or before
/// `Т.Поле`, the word is as stray as any other.
fn at_alias(p: &mut Parser, n: usize) -> bool {
    p.ahead(n, super::at_the_alias_separator)
        && p.ahead(n + 1, select::at_an_alias_name)
        && p.nth(n + 2) != Some(T![Dot])
}

/// Takes the next `len` tokens as text that belongs to no rule. Without a message it is a part of
/// the fault reported before it.
fn skip(p: &mut Parser, len: usize, message: Option<&'static str>) {
    let m = p.start();
    for _ in 0..len {
        p.bump();
    }
    if let Some(message) = message {
        p.error_custom_at_marker(m, message);
    } else {
        m.complete(p, NodeKind::Error);
        p.missing_word_goes_on();
    }
}
