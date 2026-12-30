use crate::Sig;

use crate::event::NodeKind;
use crate::parser::token_set::TokenSet;
use crate::parser::Parser;

use super::expressions;

pub fn stmt_list(p: &mut Parser, terminator: Sig) -> bool {
    !stmt_list_of(p, &[terminator], &[terminator]).is_empty()
}

pub fn statement(p: &mut Parser) -> bool {
    if p.at(T![Ident]) {
        return assignment_or_call(p);
    }

    match p.current() {
        Some(T![Semicolon]) => {
            let m = p.start();
            p.bump();
            m.complete(p, NodeKind::EmptyStmt);
            p.set_unterminated_expr(false);
        }
        Some(T![KwReturn]) => return_stmt(p),
        Some(T![KwIf]) => p.nested(if_stmt),
        Some(T![KwWhile]) => p.nested(while_stmt),
        Some(T![KwFor]) => p.nested(for_stmt),
        Some(T![KwTry]) => p.nested(try_stmt),
        Some(T![KwRaise]) => raise_stmt(p),
        Some(T![KwBreak]) => {
            let m = p.start();
            p.bump();
            p.eat(T![Semicolon]);
            m.complete(p, NodeKind::BreakStmt);
            p.set_unterminated_expr(false);
        }
        Some(T![KwContinue]) => {
            let m = p.start();
            p.bump();
            p.eat(T![Semicolon]);
            m.complete(p, NodeKind::ContinueStmt);
            p.set_unterminated_expr(false);
        }
        Some(T![KwGoto]) => goto_stmt(p),
        Some(T![Tilde]) => label_stmt(p),
        Some(T![KwExecute]) => execute_stmt(p),
        Some(T![KwAddHandler]) => add_handler_stmt(p),
        Some(T![KwRemoveHandler]) => remove_handler_stmt(p),
        Some(T![KwVar]) => super::items::var_declaration(p),
        Some(T![PreRegion]) => super::preprocessor_region(p),
        Some(T![PreEndRegion]) => super::preprocessor_end_region(p),
        Some(T![PreIf]) => p.nested(super::preprocessor_if),
        // The end of the branch read of a torn conditional group, where the
        // statements of that branch end. It is matched by position, so it comes
        // before the crossed block, whose directives share its nesting depth.
        Some(T![PreElsIf] | T![PreElse] | T![PreEndIf]) if p.at_torn_if_end() => {
            super::torn_preprocessor_if_end(p)
        }
        // A directive of a `#Если` block that ended at the closer of a statement
        // it crossed (see `Parser::cross_preproc_if`). It stands among the
        // statements, as the platform reads it; only `#КонецЕсли` closes the block.
        Some(T![PreElsIf]) if p.at_crossed_preproc_if_directive() => {
            p.bump();
            p.within_boundary(at_then, super::preproc_expression);
            if p.expect(T![KwThen]) && p.unterminated_expr() {
                p.mark_torn_tail_pos();
            }
        }
        Some(T![PreElse]) if p.at_crossed_preproc_if_directive() => {
            p.bump();
            if p.unterminated_expr() {
                p.mark_torn_tail_pos();
            }
        }
        Some(T![PreEndIf]) if p.at_crossed_preproc_if_directive() => {
            p.bump_crossed_preproc_if_end();
            if p.unterminated_expr() {
                p.mark_torn_tail_pos();
            }
        }
        Some(T![PreDelete]) => super::preprocessor_delete(p),
        Some(T![PreInsert]) => super::preprocessor_insert(p),
        // The closer of an insertion that opened the construct around this list,
        // or tore apart the statement before this one, when the statement ended
        // inside it — a literal whose closing line was inserted takes its `;`
        // along.
        Some(T![PreEndInsert]) if p.inline_insert_open() => {
            p.bump_inline_insert_marker();
            if p.unterminated_expr() {
                p.mark_torn_tail_pos();
            }
        }
        _ => {
            if p.current().is_some() {
                let m = p.start();
                let errors = p.error_checkpoint();
                let is_sign = p.at(T![Plus]) || p.at(T![Minus]);
                let continues_reported = p.continues_reported_statement(is_sign);
                // A bare constructor keeps its old reading: whether the platform
                // takes `Новый Т();` as a statement is not decided here.
                let is_await_or_new = p.at(T![KwAwait]) || p.at(T![KwNew]);
                // The platform applies `#Если`, `#Вставка` and `#Удаление` to the
                // text, so an expression tail after an extension block or an
                // unterminated `#Если` branch continues the torn expression.
                let continues_torn_expression = p.at_torn_tail();
                p.watch_statement_chain();
                expressions::expression(p);
                let chain = p.take_statement_chain();
                let is_call = chain.is_some_and(|c| c.ends_in_call && c.end == p.token_pos());
                // An assignment target that is not a name is another owner's to judge,
                // as it is for a name in `assignment_or_call`.
                let is_assignment = chain.is_some_and(|c| c.before_eq);
                let had_error = p.has_error_since(errors);
                // A statement is a call or `Ждать`. What an earlier error already
                // named, or one raised inside the expression, is not named twice.
                if is_await_or_new
                    || continues_torn_expression
                    || is_call
                    || is_assignment
                    || continues_reported
                    || had_error
                {
                    m.complete(p, NodeKind::CallStmt);
                    let ate_semicolon = p.eat(T![Semicolon]);
                    p.set_unterminated_expr(!ate_semicolon && !had_error);
                } else {
                    p.error_custom_at_marker(m, "ожидался вызов или присваивание");
                    p.eat(T![Semicolon]);
                    p.set_unterminated_expr(false);
                }
            }
        }
    }

    false
}

/// Закрыватель после списка, восстановление в котором съело похожее на него слово.
///
/// Опечатка в закрывателе (`КонецЕслли`) разбирается как неизвестный оператор, и требовать
/// после него ещё и пропущенный `КонецЕсли` значит сообщить об одной ошибке дважды.
/// Посторонний оператор такой поблажки не даёт: конструкция после него по-прежнему не
/// закрыта, и сказать об этом больше некому.
pub(super) fn expect_stmt_list_terminator(p: &mut Parser, terminator: Sig, closer_typo: bool) {
    if p.at(terminator) || !closer_typo {
        p.expect(terminator);
    }
}

fn return_stmt(p: &mut Parser) {
    let m = p.start();
    p.bump();
    p.set_unterminated_expr(false);
    if p.at_closed_closing_inline_directives() {
        while (p.at(T![PreEndInsert]) && p.inline_insert_open())
            || p.at_torn_if_end()
            || p.at(T![PreDelete])
        {
            p.check_iteration_limit();
            if p.at(T![PreEndInsert]) && p.inline_insert_open() {
                p.bump_inline_insert_marker();
            } else if p.at_torn_if_end() {
                super::torn_preprocessor_if_end(p);
            } else {
                super::preprocessor_delete(p);
            }
        }
    }

    // `Возврат` may carry a value or not, and what says it does not is the
    // end of the statement or the end of something enclosing it. The blocks
    // that are open have already stated their closers, so asking them beats
    // keeping a list here — a list has no way to know that `КонецЦикла` with
    // no loop open closes nothing.
    if !at_end_of_statement(p) {
        expressions::expression(p);
    }

    let ate_semicolon = p.eat(T![Semicolon]);
    p.set_unterminated_expr(!ate_semicolon);

    m.complete(p, NodeKind::ReturnStmt);
}

// A block states the words that close it while it parses what it encloses, so
// that a rule tripping over one of them reports the trip and leaves the word
// for the block. Without that, the count of false "closer is missing" reports
// is the nesting depth: one unclosed call inside `Попытка` inside `Процедура`
// costs `Исключение`, `КонецПопытки` and `КонецПроцедуры` all three.

fn at_end_do(p: &Parser) -> bool {
    p.at(T![KwEndDo])
}

// A header waits for the word that ends it as surely as the block waits for
// the word that closes it, and a condition never written leaves the parser
// standing on that word. `Если Тогда` used to consume the `Тогда` in front of
// it and then report it missing.

/// The `Тогда` the `Если` header ends at.
///
/// Byte-identical to the predicate of the same name in `grammar.rs`, and kept
/// apart on purpose — that one is awaited by `#Если`. See the banner there for
/// why one predicate answering both questions would stop telling the two
/// positions apart.
///
/// Provenance: `docs/legal/bsl-clean-room-slice-b3.md`, findings D1 and D2.
fn at_then(p: &Parser) -> bool {
    p.at(T![KwThen])
}

/// The comma between the two operands of a handler statement. It stands at
/// the statement's own level, where no group is open to speak for it.
fn at_handler_comma(p: &Parser) -> bool {
    p.at(T![Comma])
}

fn at_do(p: &Parser) -> bool {
    p.at(T![KwDo])
}

fn at_to_or_do(p: &Parser) -> bool {
    matches!(p.current(), Some(T![KwTo] | T![KwDo]))
}

fn at_if_closer(p: &Parser) -> bool {
    matches!(p.current(), Some(T![KwElsIf] | T![KwElse] | T![KwEndIf]))
}

fn at_try_closer(p: &Parser) -> bool {
    matches!(p.current(), Some(T![KwExcept] | T![KwEndTry]))
}

fn if_stmt(p: &mut Parser) {
    let m = p.start();
    p.bump();

    let recovered = p.within_boundary(at_if_closer, |p| {
        p.within_boundary(at_then, expressions::expression);

        p.expect(T![KwThen]);

        let mut recovered =
            stmt_list_of(p, &[T![KwElsIf], T![KwElse], T![KwEndIf]], &[T![KwEndIf]]);

        while p.at(T![KwElsIf]) {
            p.check_iteration_limit();
            let em = p.start();
            p.bump();
            p.within_boundary(at_then, expressions::expression);
            p.expect(T![KwThen]);
            recovered = recovered.union(stmt_list_of(
                p,
                &[T![KwElsIf], T![KwElse], T![KwEndIf]],
                &[T![KwEndIf]],
            ));
            em.complete(p, NodeKind::ElseIfClause);
        }

        if p.at(T![KwElse]) {
            let em = p.start();
            p.bump();
            recovered = recovered.union(stmt_list_of(p, &[T![KwEndIf]], &[T![KwEndIf]]));
            em.complete(p, NodeKind::ElseClause);
        }
        recovered
    });

    expect_stmt_list_terminator(p, T![KwEndIf], recovered.contains(T![KwEndIf]));

    p.eat(T![Semicolon]);

    m.complete(p, NodeKind::IfStmt);
}

fn while_stmt(p: &mut Parser) {
    let m = p.start();
    p.bump();

    let recovered = p.within_boundary(at_end_do, |p| {
        p.within_boundary(at_do, expressions::expression);

        p.expect(T![KwDo]);

        stmt_list(p, T![KwEndDo])
    });

    expect_stmt_list_terminator(p, T![KwEndDo], recovered);

    p.eat(T![Semicolon]);

    m.complete(p, NodeKind::WhileStmt);
}

fn for_stmt(p: &mut Parser) {
    let m = p.start();
    p.bump();

    if p.at(T![KwEach]) {
        let recovered = p.within_boundary(at_end_do, |p| {
            p.bump();

            loop_variable(p, T![KwIn]);

            p.within_boundary(at_do, |p| {
                p.expect(T![KwIn]);

                expressions::expression(p);
            });

            p.expect(T![KwDo]);

            stmt_list(p, T![KwEndDo])
        });

        expect_stmt_list_terminator(p, T![KwEndDo], recovered);

        p.eat(T![Semicolon]);

        m.complete(p, NodeKind::ForEachStmt);
    } else {
        let recovered = p.within_boundary(at_end_do, |p| {
            loop_variable(p, T![Eq]);

            p.expect(T![Eq]);

            // The scope has to outlive the `По` it protects: an expect run
            // outside it would take the `Цикл` the header is still waiting
            // for, and then report that same `Цикл` missing.
            // `По` stops being awaited the moment it is consumed, so the
            // second bound is parsed under `Цикл` alone. Keeping `По` a
            // boundary past its own position leaves a repeated one standing,
            // and the expect for `Цикл` then takes the real `Цикл` instead.
            p.within_boundary(at_to_or_do, |p| {
                expressions::expression(p);

                p.expect(T![KwTo]);
            });

            p.within_boundary(at_do, |p| {
                expressions::expression(p);
            });

            p.expect(T![KwDo]);

            stmt_list(p, T![KwEndDo])
        });

        expect_stmt_list_terminator(p, T![KwEndDo], recovered);

        p.eat(T![Semicolon]);

        m.complete(p, NodeKind::ForStmt);
    }
}

/// The variable of a loop header, up to the `next` word that follows it.
///
/// Its absence is reported only in front of that word: anything else there is
/// already the complaint of the `expect` that comes after.
fn loop_variable(p: &mut Parser, next: Sig) {
    if p.at(T![Ident]) {
        p.bump();
    } else if p.at(next) {
        p.error_custom_no_bump("ожидалось имя переменной цикла");
    }
}

fn try_stmt(p: &mut Parser) {
    let m = p.start();
    p.bump();

    let (body_typos, except_typos) = p.within_boundary(at_try_closer, |p| {
        // Тело идёт до `Исключение`, но опечатка `КонецПопытки` попадает в него
        // раньше: список обязан запомнить оба закрывателя, о пропаже которых
        // спросят после него.
        let body_typos = stmt_list_of(p, &[T![KwExcept]], &[T![KwExcept], T![KwEndTry]]);

        expect_stmt_list_terminator(p, T![KwExcept], body_typos.contains(T![KwExcept]));

        let em = p.start();
        let except_typos = stmt_list_of(p, &[T![KwEndTry]], &[T![KwEndTry]]);
        em.complete(p, NodeKind::ExceptClause);
        (body_typos, except_typos)
    });

    expect_stmt_list_terminator(
        p,
        T![KwEndTry],
        body_typos.contains(T![KwEndTry]) || except_typos.contains(T![KwEndTry]),
    );

    p.eat(T![Semicolon]);

    m.complete(p, NodeKind::TryStmt);
}

fn raise_stmt(p: &mut Parser) {
    let m = p.start();
    p.bump();
    p.set_unterminated_expr(false);
    if p.at_closed_closing_inline_directives() {
        while (p.at(T![PreEndInsert]) && p.inline_insert_open())
            || p.at_torn_if_end()
            || p.at(T![PreDelete])
        {
            p.check_iteration_limit();
            if p.at(T![PreEndInsert]) && p.inline_insert_open() {
                p.bump_inline_insert_marker();
            } else if p.at_torn_if_end() {
                super::torn_preprocessor_if_end(p);
            } else {
                super::preprocessor_delete(p);
            }
        }
    }

    if p.at(T![LParen]) && !paren_continues_as_expression(p) {
        parse_raise_call_args(p);
        while (p.at(T![PreEndInsert]) && p.inline_insert_open())
            || ((p.at_torn_if_end() || p.at_torn_if_inline())
                && expressions::at_inline_directives_before(p, |kind| kind == T![Semicolon]))
        {
            p.check_iteration_limit();
            if p.at(T![PreEndInsert]) && p.inline_insert_open() {
                p.bump_inline_insert_marker();
            } else {
                expressions::inline_directives(p);
            }
        }
    } else if !at_end_of_statement(p) {
        expressions::expression(p);
    }

    let ate_semicolon = p.eat(T![Semicolon]);
    p.set_unterminated_expr(!ate_semicolon);

    m.complete(p, NodeKind::RaiseStmt);
}

/// Whether the `(` at the cursor starts a parenthesised expression followed
/// by an expression continuation (e.g. `ВызватьИсключение (А) + Б;`) rather
/// than a call-argument list (`ВызватьИсключение("текст", Категория);`).
fn paren_continues_as_expression(p: &Parser) -> bool {
    if !p.at(T![LParen]) {
        return false;
    }
    let mut depth = 1usize;
    let mut n = 1usize;
    let mut empty = true;
    let mut after_dot = false;
    let mut open = p.open_inline_inserts();
    let mut torn = Vec::new();
    while let Some(next_n) = p.skip_inline_directives_at(n, &mut open, &mut torn) {
        n = next_n;
        let Some(kind) = p.nth(n) else {
            return false;
        };
        match kind {
            T![Semicolon] => return false,
            T![KwRaise]
            | T![KwGoto]
            | T![KwProcedure]
            | T![KwFunction]
            | T![KwEndProcedure]
            | T![KwEndFunction]
                if !after_dot =>
            {
                return false;
            }
            T![LParen] => {
                empty = false;
                depth += 1;
            }
            T![RParen] => {
                depth -= 1;
                if depth == 0 {
                    if empty {
                        return false;
                    }
                    let Some(after) = p.skip_inline_directives_at(n + 1, &mut open, &mut torn)
                    else {
                        return false;
                    };
                    return p
                        .nth(after)
                        .is_some_and(|k| expressions::EXPRESSION_CONTINUATION_OPS.contains(k));
                }
            }
            T![Comma] if depth == 1 => return false,
            _ => {
                empty = false;
            }
        }
        after_dot = kind == T![Dot];
        n += 1;
    }
    false
}

/// Whether nothing more of this statement can follow: its own separator, the
/// end of the input, or a word an enclosing construct is waiting for.
fn at_end_of_statement(p: &Parser) -> bool {
    p.at(T![Semicolon]) || p.at_end() || p.at_enclosing_boundary()
}

fn parse_raise_call_args(p: &mut Parser) {
    assert!(p.at(T![LParen]));
    p.bump();

    p.within_boundary(super::at_paren_list_punctuation, |p| {
        while !p.at(T![RParen]) && !p.at_end() {
            p.check_iteration_limit();

            if p.at(T![Comma]) {
            } else if !p.at(T![RParen]) {
                expressions::expression(p);
            }

            if p.at(T![Comma]) {
                p.bump();
            } else if !p.at(T![RParen]) {
                break;
            }
        }
    });

    p.expect(T![RParen]);
}

/// A label without its tilde is taken and reported.
///
/// 4.2.4.2 makes the tilde part of the label; 4.6.7 writes `Перейти <Метка>;`
/// and its example writes `Перейти ~Метка1;`. Taking the name anyway leaves the
/// statement its shape instead of losing the label with the tilde. The name
/// itself is asked for only in front of the `;`: a jump not yet ended is still
/// being typed, and so is one at the end of the input.
///
/// Provenance: `docs/legal/bsl-clean-room-slice-b3.md`, finding D10.
fn goto_stmt(p: &mut Parser) {
    let m = p.start();
    p.bump();

    let tilde = p.eat(T![Tilde]);

    // A word spelled as a keyword is a label name when written flush against
    // its tilde: `Перейти ~КонецЦикла;` builds on the platform. A tilde left
    // alone while typing does not take the `КонецЦикла` of the next line.
    let keyword_name =
        tilde && p.current().is_some_and(|kind| kind.is_keyword()) && !p.a_gap_precedes();
    if p.at(T![Ident]) || keyword_name {
        // A name that a statement goes on from is the statement of the next
        // line, reached because the label is not written yet; what is left of
        // it is an error of its own (including a plain call whose `(А);` / `();`
        // remainder is itself rejected as a statement). A chained call like
        // `(А).Удалить();` still reads as a valid statement, so the tilde is
        // reported there.
        if !tilde && p.nth(1).is_some() {
            let starts_a_statement = matches!(p.nth(1), Some(T![Eq] | T![Dot] | T![LBracket]))
                || (p.nth(1) == Some(T![LParen]) && !p.ahead(1, paren_continues_as_expression));
            if !starts_a_statement {
                p.error_custom_no_bump("ожидался знак '~' перед именем метки");
            }
        }
        p.bump();
    } else if p.at(T![Semicolon]) {
        p.error_custom_no_bump("ожидалось имя метки");
    }

    p.eat(T![Semicolon]);
    p.set_unterminated_expr(false);

    m.complete(p, NodeKind::GotoStmt);
}

fn label_stmt(p: &mut Parser) {
    let m = p.start();
    p.bump();
    // `~КонецЦикла:` builds on the platform: the word behind the tilde names the
    // label even when spelled as a keyword. It is taken only flush against the
    // tilde and before its colon, so a construct word is never read as a label.
    let keyword_name = p.current().is_some_and(|kind| kind.is_keyword())
        && !p.a_gap_precedes()
        && p.nth(1) == Some(T![Colon]);
    if keyword_name {
        p.bump();
    } else {
        p.expect(T![Ident]);
    }
    p.expect(T![Colon]);
    p.set_unterminated_expr(false);
    m.complete(p, NodeKind::LabelStmt);
}

/// The parentheses of 4.6.8 are read as optional.
///
/// The section writes `Выполнить(<Строка>)` with the parentheses inside the
/// form rather than in brackets of optionality. They are optional here because
/// the bare form occurs 41 times across a corpus of 75 438 files, against 1833
/// parenthesised ones, and refusing it would be 41 false errors on code that
/// builds.
///
/// Provenance: `docs/legal/bsl-clean-room-slice-b3.md`, finding D8.
fn execute_stmt(p: &mut Parser) {
    let m = p.start();
    p.bump();

    expressions::expression(p);

    let ate_semicolon = p.eat(T![Semicolon]);
    p.set_unterminated_expr(!ate_semicolon);

    m.complete(p, NodeKind::ExecuteStmt);
}

fn add_handler_stmt(p: &mut Parser) {
    let m = p.start();
    p.bump();

    p.within_boundary(at_handler_comma, |p| {
        expressions::expression(p);

        p.expect(T![Comma]);
    });

    expressions::expression(p);

    let ate_semicolon = p.eat(T![Semicolon]);
    p.set_unterminated_expr(!ate_semicolon);

    m.complete(p, NodeKind::AddHandlerStmt);
}

fn remove_handler_stmt(p: &mut Parser) {
    let m = p.start();
    p.bump();

    p.within_boundary(at_handler_comma, |p| {
        expressions::expression(p);

        p.expect(T![Comma]);
    });

    expressions::expression(p);

    let ate_semicolon = p.eat(T![Semicolon]);
    p.set_unterminated_expr(!ate_semicolon);

    m.complete(p, NodeKind::RemoveHandlerStmt);
}

fn assignment_or_call(p: &mut Parser) -> bool {
    let m = p.start();
    let errors = p.error_checkpoint();
    let at_torn_tail = p.at_torn_tail();

    let end = expressions::postfix_expression_for_assignment(p);
    let is_valid_stmt = end == expressions::PostfixEnd::Call
        // The rest of an expression begun inside the block, see `statement`.
        || (at_torn_tail && end == expressions::PostfixEnd::Index);

    if p.eat(T![Eq]) {
        expressions::expression(p);
        m.complete(p, NodeKind::AssignStmt);
        let ate_semicolon = p.eat(T![Semicolon]);
        p.set_unterminated_expr(!ate_semicolon);
        false
    } else if is_valid_stmt || p.has_error_since(errors) {
        m.complete(p, NodeKind::CallStmt);
        let ate_semicolon = p.eat(T![Semicolon]);
        p.set_unterminated_expr(is_valid_stmt && !ate_semicolon);
        if at_torn_tail && is_valid_stmt && !ate_semicolon && (p.at(T![Plus]) || p.at(T![Minus])) {
            p.mark_torn_tail_pos();
        }
        false
    } else {
        p.error_custom_at_marker(m, "ожидался вызов или присваивание");
        p.eat(T![Semicolon]);
        p.set_unterminated_expr(false);
        true
    }
}

/// Список операторов до одного из `terminators`.
///
/// Возвращает не «было восстановление», а множество закрывателей из `closers`,
/// опечатки которых оно съело: только такое слово — испорченная попытка закрыть
/// конструкцию, и только после него вторая жалоба о пропаже закрывателя была бы
/// дублем. Посторонний оператор такой поблажки не даёт: конструкция после него
/// по-прежнему не закрыта, и сказать об этом больше некому. Список ветки `Если`
/// кончается ещё на `ИначеЕсли` и `Иначе`, но опечатка в них конструкцию не
/// закрывает и структурную ошибку не отменяет.
///
/// Закрывателей несколько там, где список кончается раньше, чем следующий
/// успевает стать ожидаемым: тело `Попытки` останавливается на `Исключение`, но
/// опечатка `КонецПопытки` попадает в него до этого.
fn stmt_list_of(p: &mut Parser, terminators: &[Sig], closers: &[Sig]) -> TokenSet {
    let m = p.start();
    let mut recovered_closer_typos = TokenSet::empty();
    p.set_unterminated_expr(false);

    // The list ends at its own terminator and at every closer further out.
    // Rules inside refuse to consume an enclosing closer, so a list waiting
    // only for its own would wait for a token nothing will reach.
    while !p.at_end() && !terminators.iter().any(|t| p.at(*t)) && !p.at_enclosing_boundary() {
        p.check_iteration_limit();

        if p.at_end() || terminators.iter().any(|t| p.at(*t)) || p.at_enclosing_boundary() {
            break;
        }

        let head = p.token_pos();
        if statement(p) {
            for closer in closers {
                if p.resembles_closer(head, *closer) {
                    recovered_closer_typos =
                        recovered_closer_typos.union(TokenSet::new(&[*closer]));
                }
            }
        }
    }

    p.set_unterminated_expr(false);
    m.complete(p, NodeKind::StmtList);
    recovered_closer_typos
}
