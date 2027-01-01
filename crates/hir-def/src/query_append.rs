//! Query texts a body completes by later assignments: `Текст = Текст + "..."`.
//!
//! The appended literal is no query by itself, so [`Body::sdbl_exprs`] does not hold it.
//! The metadata graph reads the names it adds from the joined text built here. Diagnostics
//! and IDE features never see these texts: they have no place in the source.

use indexmap::IndexMap;
use intern::NormName;

use crate::body::lower::utils::looks_like_sdbl;
use crate::body::Body;
use crate::hir::{BinaryOp, Expr, ExprIdx, Stmt, StmtIdx};
use crate::query_text::{
    expr_path_key, is_text_property, query_constructor_text_arg, static_text, PathKey,
};

/// Stands for an operand known only at run time. Being a part of an identifier, it keeps
/// the name pieces around it from reading as a complete name: `"Справочник." + Вид +
/// "Настройки"` must not name `Справочник.Настройки`.
const UNKNOWN_OPERAND: &str = "__";

#[derive(Clone)]
struct QueryText {
    text: String,
    /// A later assignment added to the text.
    appended: bool,
}

/// Query texts by the variable or property holding them (`Текст`, `Запрос.Текст`), in the order
/// they were assigned: a [`NormName`] has no order of its own that would be the same in every run.
type Held = IndexMap<PathKey, QueryText>;

/// The texts that grow from a recognised query literal by appending to its holder.
///
/// Statements are followed in order. Branches of `Если`, `#Если` and `Попытка` each start
/// from the state before the statement, so a text never joins pieces of two alternatives.
pub(crate) fn appended_query_texts(body: &Body) -> Vec<String> {
    if body.sdbl_exprs.is_empty() {
        return Vec::new();
    }
    let mut collector = Collector { body, finished: Vec::new() };
    let mut held = Held::new();
    collector.walk(&body.body_stmts, &mut held);
    collector.finish_all(held);
    collector.finished
}

struct Collector<'a> {
    body: &'a Body,
    finished: Vec<String>,
}

impl Collector<'_> {
    fn walk(&mut self, stmts: &[StmtIdx], held: &mut Held) {
        let body = self.body;
        for &stmt in stmts {
            match body.stmt_idx(stmt) {
                Stmt::Assign { target, value } => self.assign(*target, *value, held),
                Stmt::If(stmt) => {
                    let mut branches: Vec<&[StmtIdx]> = vec![&*stmt.then_branch];
                    branches.extend(stmt.elsif_branches.iter().map(|(_, branch)| &**branch));
                    branches.extend(stmt.else_branch.as_deref());
                    self.walk_branches(&branches, stmt.else_branch.is_none(), held);
                }
                Stmt::PreprocIf(stmt) => {
                    let branches: Vec<_> = stmt.branches().map(|branch| branch.stmts).collect();
                    self.walk_branches(&branches, stmt.else_branch.is_none(), held);
                }
                Stmt::Try { body, except } => self.walk_branches(&[body, except], false, held),
                Stmt::While { body, .. } => self.walk_branches(&[body], true, held),
                Stmt::For { var, body: stmts, .. } | Stmt::ForEach { var, body: stmts, .. } => {
                    let var = NormName::intern(body.binding_idx(*var).name.as_str());
                    self.release(&[var], held);
                    self.walk_branches(&[stmts], true, held);
                }
                // Nothing below in this branch continues the texts held here.
                Stmt::Return { .. } | Stmt::Raise { .. } => self.finish_all(std::mem::take(held)),
                _ => {}
            }
        }
    }

    /// Walks alternative branches and joins their outcomes. `skippable`: the statement may
    /// run none of them. Of two texts one holder may have, only one is continued below and
    /// the other is finished here: the names appended later are the same for both, and the
    /// number of texts stays linear in the number of branches.
    fn walk_branches(&mut self, branches: &[&[StmtIdx]], skippable: bool, held: &mut Held) {
        let entry = std::mem::take(held);
        if skippable {
            *held = entry.clone();
        }
        for stmts in branches {
            let mut branch = entry.clone();
            self.walk(stmts, &mut branch);
            for (holder, query) in branch {
                let kept = held.get(&holder);
                if kept.is_some_and(|kept| kept.text.starts_with(&query.text)) {
                    continue;
                }
                let extends = kept.is_some_and(|kept| query.text.starts_with(&kept.text));
                if let Some(other) = held.insert(holder, query).filter(|_| !extends) {
                    self.finish(other);
                }
            }
        }
    }

    fn assign(&mut self, target: ExprIdx, value: ExprIdx, held: &mut Held) {
        let Some(holder) = self.holder(target) else { return };
        let operands = self.operands(value);
        if operands.len() > 1 && self.holder(operands[0]).as_ref() == Some(&holder) {
            if let Some(query) = held.get_mut(&holder) {
                query.text.push_str(&self.joined_text(&operands[1..]));
                query.appended = true;
            }
            return;
        }

        self.release(&holder, held);
        // `Запрос = Новый Запрос("...")`: the text lives on in `Запрос.Текст`.
        let text_arg = match self.body.expr_idx(value) {
            Expr::New { type_name, args } => {
                query_constructor_text_arg(self.body, type_name.as_ref(), args)
            }
            _ => None,
        };
        let (holder, operands) = match text_arg {
            Some(text) => (text_property_of(holder), self.operands(text)),
            None => (holder, operands),
        };
        if self.body.sdbl_exprs.iter().any(|(literal, ..)| operands.contains(literal)) {
            let text = self.joined_text(&operands);
            // `Сообщение = Причина + "ВЫБРАТЬ ..."` holds a query but is not one.
            if looks_like_sdbl(&text) {
                held.insert(holder, QueryText { text, appended: false });
            }
        }
    }

    /// The holder is overwritten, and with it the properties of the object it held.
    fn release(&mut self, holder: &[NormName], held: &mut Held) {
        held.retain(|key, query| {
            let released = key.starts_with(holder);
            if released {
                self.finish(query.clone());
            }
            !released
        });
    }

    fn finish_all(&mut self, held: Held) {
        held.into_values().for_each(|query| self.finish(query));
    }

    /// A text nothing was appended to is already among the body's query literals.
    fn finish(&mut self, query: QueryText) {
        if query.appended && !self.finished.contains(&query.text) {
            self.finished.push(query.text);
        }
    }

    /// The path of a variable or a property; `Запрос.Text` is `Запрос.Текст`.
    fn holder(&self, expr: ExprIdx) -> Option<PathKey> {
        let mut path = expr_path_key(self.body, expr)?;
        if matches!(self.body.expr_idx(expr), Expr::Field { field, .. } if is_text_property(field))
        {
            path.pop();
            path = text_property_of(path);
        }
        Some(path)
    }

    /// The operands of a chain of `+`, left to right.
    fn operands(&self, expr: ExprIdx) -> Vec<ExprIdx> {
        let Expr::BinaryOp { lhs, rhs, op: BinaryOp::Add } = self.body.expr_idx(expr) else {
            return vec![expr];
        };
        let mut operands = self.operands(*lhs);
        operands.extend(self.operands(*rhs));
        operands
    }

    fn joined_text(&self, operands: &[ExprIdx]) -> String {
        operands
            .iter()
            .map(|&operand| static_text(self.body, operand).unwrap_or(UNKNOWN_OPERAND))
            .collect()
    }
}

fn text_property_of(mut query: PathKey) -> PathKey {
    query.push(NormName::intern("Текст"));
    query
}
