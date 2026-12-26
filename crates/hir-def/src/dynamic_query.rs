//! Flow-sensitive HIR-level detection of dynamically assembled SDBL query texts for graph
//! completeness.
//!
//! Kept strictly separate from syntax-lowering `query_fragment` (which suppresses
//! `QueryParseError` on partial templates): graph completeness only needs to know whether
//! a body constructs or mutates query text in a way that static `sdbl_exprs()` cannot see.
//!
//! shortcut: intraprocedural HIR walk only (no interprocedural dataflow for helper functions
//! returning a query fragment without `Новый Запрос` or SDBL clause keywords like `ИЗ`/`FROM`);
//! upgrade if/when graph indexing gains cross-procedural string-flow.

use cfg_types::IdConversion;
use intern::NormName;
use rustc_hash::FxHashSet;
use stdx::case::CaseExt;

use crate::{
    body::Body,
    common_module_ref::{dead_stmts, EnvScope},
    hir::{BinaryOp, Expr, ExprIdx, Literal, Stmt, StmtIdx},
    name::Name,
};

type PathKey = Vec<NormName>;

#[derive(Clone, Default)]
struct FlowState {
    query_paths: FxHashSet<PathKey>,
    sdbl_paths: FxHashSet<PathKey>,
    dynamic_paths: FxHashSet<PathKey>,
}

impl FlowState {
    fn join_from(&mut self, other: &Self) {
        self.query_paths.extend(other.query_paths.iter().cloned());
        self.sdbl_paths.extend(other.sdbl_paths.iter().cloned());
        self.dynamic_paths.extend(other.dynamic_paths.iter().cloned());
    }
}

/// Whether `body` assembles or transforms an SDBL query dynamically (incomplete SDBL
/// literal/placeholder, dynamic string assembly flowing into `Новый Запрос(...)` or
/// `Запрос.Текст`, or string substitution/concatenation applied to an SDBL query variable).
pub(crate) fn body_has_dynamic_query(body: &Body, method_env: EnvScope) -> bool {
    if method_env.is_dead() {
        return false;
    }

    let has_preproc = body.stmts_iter().any(|(_, s)| matches!(s, Stmt::PreprocIf { .. }));
    let dead = if has_preproc { dead_stmts(body, method_env) } else { FxHashSet::default() };
    let enclosing = if dead.is_empty() { None } else { Some(body.build_enclosing_stmt_index()) };
    let is_dead_expr = |idx: ExprIdx| -> bool {
        let Some(enclosing) = enclosing.as_deref() else {
            return false;
        };
        enclosing
            .get(idx.into_raw().into_u32() as usize)
            .and_then(|s| *s)
            .is_some_and(|stmt| dead.contains(&stmt.to_idx()))
    };

    let mut sdbl_exprs: FxHashSet<ExprIdx> = FxHashSet::default();
    for (expr_id, _, query) in body.sdbl_exprs() {
        let idx = expr_id.to_idx();
        if is_dead_expr(idx) {
            continue;
        }
        if query.incomplete {
            return true;
        }
        sdbl_exprs.insert(idx);
    }

    let mut state = FlowState::default();
    walk_stmts(body, body.body_stmts_typed(), &dead, &sdbl_exprs, &mut state)
}

fn walk_stmts(
    body: &Body,
    stmts: &[StmtIdx],
    dead: &FxHashSet<StmtIdx>,
    sdbl_exprs: &FxHashSet<ExprIdx>,
    state: &mut FlowState,
) -> bool {
    for &stmt_idx in stmts {
        if dead.contains(&stmt_idx) {
            continue;
        }
        if walk_stmt(body, stmt_idx, dead, sdbl_exprs, state) {
            return true;
        }
    }
    false
}

fn walk_stmt(
    body: &Body,
    stmt_idx: StmtIdx,
    dead: &FxHashSet<StmtIdx>,
    sdbl_exprs: &FxHashSet<ExprIdx>,
    state: &mut FlowState,
) -> bool {
    match body.stmt_idx(stmt_idx) {
        Stmt::Expr(expr) | Stmt::Execute { expr } => {
            expr_triggers_dynamic(body, *expr, sdbl_exprs, state)
        }
        Stmt::Return { value } | Stmt::Raise { value } => {
            value.is_some_and(|expr| expr_triggers_dynamic(body, expr, sdbl_exprs, state))
        }
        Stmt::AddHandler { event, handler } | Stmt::RemoveHandler { event, handler } => {
            expr_triggers_dynamic(body, *event, sdbl_exprs, state)
                || expr_triggers_dynamic(body, *handler, sdbl_exprs, state)
        }
        Stmt::Assign { target, value } => {
            if expr_triggers_dynamic(body, *value, sdbl_exprs, state) {
                return true;
            }
            if let Expr::Field { base, field } = body.expr_idx(*target) {
                if is_text_property(field) {
                    if let Some(owner) = expr_path_key(body, *base) {
                        if state.query_paths.contains(&owner)
                            && is_dynamic_string_expr(body, *value, &state.dynamic_paths)
                        {
                            return true;
                        }
                        if !sdbl_exprs.is_empty()
                            && expr_carries_sdbl(body, *value, sdbl_exprs, state)
                        {
                            state.query_paths.insert(owner);
                        }
                    }
                    return false;
                }
            }
            if let Some(path) = expr_path_key(body, *target) {
                let is_dyn = is_dynamic_string_expr(body, *value, &state.dynamic_paths);
                if state.sdbl_paths.contains(&path) && is_dyn {
                    return true;
                }
                let constructs_q = expr_constructs_query(body, *value, &state.query_paths);
                let carries_sdbl =
                    !sdbl_exprs.is_empty() && expr_carries_sdbl(body, *value, sdbl_exprs, state);
                if constructs_q {
                    state.query_paths.insert(path.clone());
                } else {
                    state.query_paths.remove(&path);
                }
                if carries_sdbl {
                    state.sdbl_paths.insert(path.clone());
                } else {
                    state.sdbl_paths.remove(&path);
                }
                if is_dyn {
                    state.dynamic_paths.insert(path);
                } else {
                    state.dynamic_paths.remove(&path);
                }
            }
            false
        }
        Stmt::If(if_stmt) => {
            if expr_triggers_dynamic(body, if_stmt.condition, sdbl_exprs, state) {
                return true;
            }
            let entry = state.clone();
            let mut merged = FlowState::default();

            let mut then_state = entry.clone();
            if walk_stmts(body, &if_stmt.then_branch, dead, sdbl_exprs, &mut then_state) {
                return true;
            }
            merged.join_from(&then_state);

            for (cond, branch) in &if_stmt.elsif_branches {
                if expr_triggers_dynamic(body, *cond, sdbl_exprs, &entry) {
                    return true;
                }
                let mut branch_state = entry.clone();
                if walk_stmts(body, branch, dead, sdbl_exprs, &mut branch_state) {
                    return true;
                }
                merged.join_from(&branch_state);
            }

            if let Some(else_branch) = &if_stmt.else_branch {
                let mut else_state = entry;
                if walk_stmts(body, else_branch, dead, sdbl_exprs, &mut else_state) {
                    return true;
                }
                merged.join_from(&else_state);
            } else {
                merged.join_from(&entry);
            }
            *state = merged;
            false
        }
        Stmt::PreprocIf(pre) => {
            let entry = state.clone();
            let mut merged = FlowState::default();
            let mut any_live = false;
            for branch in pre.branches() {
                if branch.stmts.iter().all(|s| dead.contains(s)) && !branch.stmts.is_empty() {
                    continue;
                }
                any_live = true;
                let mut branch_state = entry.clone();
                if walk_stmts(body, branch.stmts, dead, sdbl_exprs, &mut branch_state) {
                    return true;
                }
                merged.join_from(&branch_state);
            }
            if pre.else_branch.is_none() || !any_live {
                merged.join_from(&entry);
            }
            *state = merged;
            false
        }
        Stmt::While { condition, body: loop_body } => {
            if expr_triggers_dynamic(body, *condition, sdbl_exprs, state) {
                return true;
            }
            walk_loop_body(body, loop_body, dead, sdbl_exprs, state)
        }
        Stmt::For { from, to, body: loop_body, .. } => {
            if expr_triggers_dynamic(body, *from, sdbl_exprs, state)
                || expr_triggers_dynamic(body, *to, sdbl_exprs, state)
            {
                return true;
            }
            walk_loop_body(body, loop_body, dead, sdbl_exprs, state)
        }
        Stmt::ForEach { collection, body: loop_body, .. } => {
            if expr_triggers_dynamic(body, *collection, sdbl_exprs, state) {
                return true;
            }
            walk_loop_body(body, loop_body, dead, sdbl_exprs, state)
        }
        Stmt::Try { body: try_body, except } => {
            let entry = state.clone();
            let mut try_state = entry.clone();
            if walk_stmts(body, try_body, dead, sdbl_exprs, &mut try_state) {
                return true;
            }
            let mut except_state = entry;
            except_state.join_from(&try_state);
            if walk_stmts(body, except, dead, sdbl_exprs, &mut except_state) {
                return true;
            }
            try_state.join_from(&except_state);
            *state = try_state;
            false
        }
        Stmt::VarDecl { .. } | Stmt::Break | Stmt::Continue | Stmt::Goto(_) | Stmt::Label(_) => {
            false
        }
    }
}

fn walk_loop_body(
    body: &Body,
    loop_body: &[StmtIdx],
    dead: &FxHashSet<StmtIdx>,
    sdbl_exprs: &FxHashSet<ExprIdx>,
    state: &mut FlowState,
) -> bool {
    // Two passes propagate loop-carried mutations (e.g. `Текст = Текст + ...` on iter 2).
    let entry = state.clone();
    let mut iter_state = entry.clone();
    for _ in 0..2 {
        if walk_stmts(body, loop_body, dead, sdbl_exprs, &mut iter_state) {
            return true;
        }
        iter_state.join_from(&entry);
    }
    *state = iter_state;
    false
}

/// Whether evaluating `idx` directly invokes a dynamic query constructor or applies a string
/// substitution directly to an SDBL query literal/variable/`Query.Text`.
fn expr_triggers_dynamic(
    body: &Body,
    idx: ExprIdx,
    sdbl_exprs: &FxHashSet<ExprIdx>,
    state: &FlowState,
) -> bool {
    match body.expr_idx(idx) {
        Expr::New { type_name, args } => {
            if let Some(text_arg) = query_constructor_text_arg(body, type_name.as_ref(), args) {
                if is_dynamic_string_expr(body, text_arg, &state.dynamic_paths) {
                    return true;
                }
            }
            args.iter().any(|&a| expr_triggers_dynamic(body, a, sdbl_exprs, state))
        }
        Expr::Call { callee, args } => {
            if !sdbl_exprs.is_empty()
                && is_substitution_callee(body, *callee)
                && args.first().is_some_and(|&arg| expr_carries_sdbl(body, arg, sdbl_exprs, state))
            {
                return true;
            }
            expr_triggers_dynamic(body, *callee, sdbl_exprs, state)
                || args.iter().any(|&a| expr_triggers_dynamic(body, a, sdbl_exprs, state))
        }
        Expr::MethodCall { receiver, method, args } => {
            if !sdbl_exprs.is_empty()
                && is_substitution_name(method)
                && args.first().is_some_and(|&arg| expr_carries_sdbl(body, arg, sdbl_exprs, state))
            {
                return true;
            }
            expr_triggers_dynamic(body, *receiver, sdbl_exprs, state)
                || args.iter().any(|&a| expr_triggers_dynamic(body, a, sdbl_exprs, state))
        }
        Expr::BinaryOp { lhs, rhs, .. } => {
            expr_triggers_dynamic(body, *lhs, sdbl_exprs, state)
                || expr_triggers_dynamic(body, *rhs, sdbl_exprs, state)
        }
        Expr::UnaryOp { expr, .. } | Expr::Await { expr } => {
            expr_triggers_dynamic(body, *expr, sdbl_exprs, state)
        }
        Expr::Ternary { condition, then_expr, else_expr } => {
            expr_triggers_dynamic(body, *condition, sdbl_exprs, state)
                || expr_triggers_dynamic(body, *then_expr, sdbl_exprs, state)
                || expr_triggers_dynamic(body, *else_expr, sdbl_exprs, state)
        }
        Expr::Index { base, index } => {
            expr_triggers_dynamic(body, *base, sdbl_exprs, state)
                || expr_triggers_dynamic(body, *index, sdbl_exprs, state)
        }
        Expr::Field { base, .. } => expr_triggers_dynamic(body, *base, sdbl_exprs, state),
        Expr::Array(items) => {
            items.iter().any(|&it| expr_triggers_dynamic(body, it, sdbl_exprs, state))
        }
        Expr::Missing | Expr::Literal(_) | Expr::Path(_) => false,
    }
}

fn expr_path_key(body: &Body, idx: ExprIdx) -> Option<PathKey> {
    let mut parts = Vec::new();
    let mut cur = idx;
    loop {
        match body.expr_idx(cur) {
            Expr::Path(name) => {
                parts.push(NormName::intern(name.as_str()));
                parts.reverse();
                return Some(parts);
            }
            Expr::Field { base, field } => {
                parts.push(NormName::intern(field.as_str()));
                cur = *base;
            }
            _ => return None,
        }
    }
}

fn is_query_type_name(name: &str) -> bool {
    matches!(name.fold_lower().as_str(), "запрос" | "query")
}

fn is_text_property(name: &Name) -> bool {
    matches!(name.as_str().fold_lower().as_str(), "текст" | "text")
}

fn is_substitution_name(name: &Name) -> bool {
    matches!(
        name.as_str().fold_lower().as_str(),
        "стрзаменить"
            | "strreplace"
            | "стршаблон"
            | "strtemplate"
            | "подставитьпараметрывстроку"
            | "insertparametersintostring"
    )
}

fn is_substitution_callee(body: &Body, callee: ExprIdx) -> bool {
    match body.expr_idx(callee) {
        Expr::Path(name) | Expr::Field { field: name, .. } => is_substitution_name(name),
        _ => false,
    }
}

fn is_query_new(body: &Body, type_name: Option<&Name>, args: &[ExprIdx]) -> bool {
    match type_name {
        Some(name) => is_query_type_name(name.as_str()),
        None => args.first().is_some_and(|&first| {
            matches!(body.expr_idx(first), Expr::Literal(Literal::String(s)) if is_query_type_name(s))
        }),
    }
}

fn query_constructor_text_arg(
    body: &Body,
    type_name: Option<&Name>,
    args: &[ExprIdx],
) -> Option<ExprIdx> {
    if !is_query_new(body, type_name, args) {
        return None;
    }
    if type_name.is_some() {
        args.first().copied()
    } else {
        args.get(1).copied()
    }
}

fn expr_constructs_query(body: &Body, idx: ExprIdx, query_paths: &FxHashSet<PathKey>) -> bool {
    match body.expr_idx(idx) {
        Expr::New { type_name, args } => is_query_new(body, type_name.as_ref(), args),
        Expr::Path(_) | Expr::Field { .. } => {
            expr_path_key(body, idx).is_some_and(|p| query_paths.contains(&p))
        }
        Expr::Ternary { then_expr, else_expr, .. } => {
            expr_constructs_query(body, *then_expr, query_paths)
                || expr_constructs_query(body, *else_expr, query_paths)
        }
        Expr::Await { expr } => expr_constructs_query(body, *expr, query_paths),
        _ => false,
    }
}

fn is_static_string_piece(body: &Body, idx: ExprIdx) -> bool {
    match body.expr_idx(idx) {
        Expr::Literal(Literal::String(_)) => true,
        Expr::Field { base, field } => {
            matches!(
                body.expr_idx(*base),
                Expr::Path(owner) if matches!(owner.as_str().fold_lower().as_str(), "символы" | "chars")
            ) && matches!(
                field.as_str().fold_lower().as_str(),
                "пс" | "вк" | "таб" | "lf" | "cr" | "tab"
            )
        }
        Expr::BinaryOp { lhs, rhs, op: BinaryOp::Add } => {
            is_static_string_piece(body, *lhs) && is_static_string_piece(body, *rhs)
        }
        _ => false,
    }
}

fn is_dynamic_string_expr(body: &Body, idx: ExprIdx, dynamic_paths: &FxHashSet<PathKey>) -> bool {
    match body.expr_idx(idx) {
        Expr::BinaryOp { lhs, rhs, op: BinaryOp::Add } => {
            !(is_static_string_piece(body, *lhs) && is_static_string_piece(body, *rhs))
        }
        Expr::Call { callee, .. } => is_substitution_callee(body, *callee),
        Expr::MethodCall { method, .. } => is_substitution_name(method),
        Expr::Path(_) | Expr::Field { .. } => {
            expr_path_key(body, idx).is_some_and(|p| dynamic_paths.contains(&p))
        }
        Expr::Ternary { then_expr, else_expr, .. } => {
            is_dynamic_string_expr(body, *then_expr, dynamic_paths)
                || is_dynamic_string_expr(body, *else_expr, dynamic_paths)
        }
        Expr::Await { expr } => is_dynamic_string_expr(body, *expr, dynamic_paths),
        _ => false,
    }
}

/// Whether `idx` evaluates from an SDBL query literal, SDBL variable, or `Query.Text`
/// (never traversing `Ternary` conditions or unrelated members like `З.Выполнить()`).
fn expr_carries_sdbl(
    body: &Body,
    idx: ExprIdx,
    sdbl_exprs: &FxHashSet<ExprIdx>,
    state: &FlowState,
) -> bool {
    if sdbl_exprs.contains(&idx) {
        return true;
    }
    match body.expr_idx(idx) {
        Expr::Path(_) => expr_path_key(body, idx).is_some_and(|p| state.sdbl_paths.contains(&p)),
        Expr::Field { base, field } => {
            (is_text_property(field)
                && expr_path_key(body, *base).is_some_and(|p| state.query_paths.contains(&p)))
                || expr_path_key(body, idx).is_some_and(|p| state.sdbl_paths.contains(&p))
        }
        Expr::BinaryOp { lhs, rhs, op: BinaryOp::Add } => {
            expr_carries_sdbl(body, *lhs, sdbl_exprs, state)
                || expr_carries_sdbl(body, *rhs, sdbl_exprs, state)
        }
        Expr::Ternary { then_expr, else_expr, .. } => {
            expr_carries_sdbl(body, *then_expr, sdbl_exprs, state)
                || expr_carries_sdbl(body, *else_expr, sdbl_exprs, state)
        }
        Expr::Call { callee, args } if is_string_transform_callee(body, *callee) => {
            args.first().is_some_and(|&arg| expr_carries_sdbl(body, arg, sdbl_exprs, state))
        }
        Expr::MethodCall { method, args, .. } if is_string_transform_name(method) => {
            args.first().is_some_and(|&arg| expr_carries_sdbl(body, arg, sdbl_exprs, state))
        }
        Expr::Await { expr } => expr_carries_sdbl(body, *expr, sdbl_exprs, state),
        _ => false,
    }
}

fn is_string_transform_name(name: &Name) -> bool {
    is_substitution_name(name)
        || matches!(
            name.as_str().fold_lower().as_str(),
            "сокрлп"
                | "сокрл"
                | "сокрп"
                | "врег"
                | "нрег"
                | "trimall"
                | "triml"
                | "trimr"
                | "upper"
                | "lower"
        )
}

fn is_string_transform_callee(body: &Body, callee: ExprIdx) -> bool {
    match body.expr_idx(callee) {
        Expr::Path(name) | Expr::Field { field: name, .. } => is_string_transform_name(name),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_dynamic(src: &str) -> bool {
        let parse = parser::parse(src);
        let bodies = crate::ModuleBodies::from_parse(&parse);
        let (key, lower) = bodies.iter_lower_results().next().expect("one method");
        body_has_dynamic_query(lower.body(), bodies.method_env_scope(key))
    }

    #[test]
    fn static_queries_and_ui_strings_are_not_dynamic() {
        for src in [
            r#"Функция А() Возврат "ВЫБРАТЬ 5%2 КАК Остаток"; КонецФункции"#,
            r#"Процедура Б(Имя) Сообщить("Выбрать файл... " + Имя); КонецПроцедуры"#,
            r#"Процедура В(Имя) Док = Новый ТекстовыйДокумент; Док.Текст = "Выбрать " + Имя; КонецПроцедуры"#,
            r#"Функция Г() З = Новый Запрос("ВЫБРАТЬ * ИЗ Справочник.Товары"); Возврат СтрЗаменить(З.Выполнить().Выгрузить()[0].Имя, "а", "б"); КонецФункции"#,
            r#"Функция Д() З = Новый Запрос("ВЫБРАТЬ * ИЗ Справочник.Товары"); Возврат СтрЗаменить(?(ПустаяСтрока(З.Текст), "", З.Выполнить().Выгрузить()[0].Имя), "а", "б"); КонецФункции"#,
            r#"Функция Е() З = Новый Запрос; З.Текст = "ВЫБРАТЬ * ИЗ Справочник.Товары" + Символы.ПС + "ГДЕ 1=1"; Возврат З; КонецФункции"#,
            r#"Функция Ж(ТекстЗапроса) Возврат Новый Запрос(ТекстЗапроса); КонецФункции"#,
            "Процедура З(Поля)\n#Если Сервер И Не Сервер Тогда\n    З = Новый Запрос(\"ВЫБРАТЬ \" + Поля);\n#КонецЕсли\nКонецПроцедуры",
            r#"Процедура И(Флаг, Имя) Если Флаг Тогда Объект = Новый Запрос("ВЫБРАТЬ * ИЗ Справочник.Товары"); Объект.Выполнить(); Иначе Объект = Новый СообщениеПользователю; Объект.Текст = "Привет, " + Имя; Объект.Сообщить(); КонецЕсли; КонецПроцедуры"#,
            r#"Процедура К() Т = "ВЫБРАТЬ * ИЗ Справочник.Товары"; Сообщение = "Текст: " + Т; КонецПроцедуры"#,
        ] {
            assert!(!has_dynamic(src), "must be static:\n{src}");
        }
    }

    #[test]
    fn dynamic_query_constructions_are_detected() {
        for src in [
            r#"Функция А(Источник) Возврат Новый Запрос("ВЫБРАТЬ * " + Источник); КонецФункции"#,
            r#"Функция Б(Поля, Флаг, Готовый) З = Новый Запрос; Если Флаг Тогда З = Готовый; Иначе З.Текст = "ВЫБРАТЬ " + Поля; КонецЕсли; Возврат З; КонецФункции"#,
            r#"Функция В(Флаг, Запас) Т = "ВЫБРАТЬ * ИЗ Справочник.Товары"; Т = СтрЗаменить(?(Флаг, Т, Запас), "Товары", "Goods"); Возврат Новый Запрос(Т); КонецФункции"#,
            r#"Функция Г(Флаг, Запас) Т = "ВЫБРАТЬ * ИЗ Справочник.Товары"; Возврат СтрЗаменить(?(Флаг, Т, Запас), "Товары", "Goods"); КонецФункции"#,
            r#"Функция Д() З = Новый Запрос("ВЫБРАТЬ * ИЗ Справочник.Товары"); З = ?(Истина, Новый Запрос(СтрЗаменить(З.Текст, "Товары", "Goods")), З); Возврат З; КонецФункции"#,
            r#"Функция Е(Источник) З = Новый Запрос; З.Текст = "ВЫБРАТЬ Т.* " + Источник; Возврат З; КонецФункции"#,
            r#"Функция Ж() Т = "ВЫБРАТЬ * ИЗ Справочник.Товары"; Т = Т + " ГДЕ 1=1"; Возврат Т; КонецФункции"#,
            r#"Функция З(Флаг) Возврат Новый Запрос("ВЫБРАТЬ * " + ?(Флаг, "ИЗ Справочник.Товары", "ИЗ Справочник.Goods")); КонецФункции"#,
            r#"Функция И(Поля) Контекст.Запрос = Новый Запрос; Контекст.Запрос.Текст = "ВЫБРАТЬ " + Поля; Возврат Контекст.Запрос; КонецФункции"#,
            r#"Функция К(Флаг, Запас) З = Новый Запрос("ВЫБРАТЬ * ИЗ Справочник.Товары"); Возврат СтрЗаменить(?(Флаг, З.Текст, Запас), "Товары", "Goods"); КонецФункции"#,
        ] {
            assert!(has_dynamic(src), "must be dynamic:\n{src}");
        }
    }
}
