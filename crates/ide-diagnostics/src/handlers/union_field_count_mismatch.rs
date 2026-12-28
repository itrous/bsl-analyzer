use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsConfig, DiagnosticsContext};
use hir::IdConversion;
use rustc_hash::{FxHashMap, FxHashSet};
use sdbl_hir::{self, Name};
use stdx::case::CaseExt;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Blocker,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 5,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Error, MetadataTag::Sql],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub(crate) fn dispatch(
    config: &DiagnosticsConfig,
    diag: &sdbl_hir::SdblDiagnostic,
    mapper: &crate::sdbl_utils::SdblPositionMapper,
    query_text: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    if let sdbl_hir::SdblDiagnostic::UnionFieldCountMismatch { expected, actual, range, .. } = diag
    {
        let code = DiagnosticCode::UnionFieldCountMismatch;
        diagnostics.push(Diagnostic {
            code,
            message: sdbl_hir::union_field_count_mismatch_message(*expected, *actual),
            severity: config.severity(code),
            range: mapper.map_range(*range, query_text),
            tags: config.tags(code),
            fixes: vec![],
        });
    }
}

/// Whether `body` holds one of `parameters` as a string literal of its own (outside `query_expr`
/// and any `+` concatenation feeding it), ampersand included:
/// `СтрЗаменить(Текст, "&Поля", Поля)`, `Замены.Вставить("&Поля", Поля)`.
/// A parameter is given its value by the bare name, so such a string marks a place in a template,
/// and a list of fields may come where one column was counted. Returns `false` when the literal is
/// already executed unmodified before any rewrite or escape.
// shortcut: scans any string literal `"&Name"` in the same body without per-query dataflow binding
// (needed for map-stored replacements like `Замены.Вставить`); upgrade to flow analysis if real
// methods with multiple queries hit missed mismatches.
pub(crate) fn has_a_placeholder(
    bodies: &hir::ModuleBodies,
    sdbl_id: hir::SdblExprId,
    parameters: &[Name],
) -> bool {
    if parameters.is_empty() {
        return false;
    }
    let (Some(body), is_module_code) = (match sdbl_id.owner {
        hir::DefWithBodyId::Method(local_id) => (bodies.body(local_id), false),
        hir::DefWithBodyId::ModuleCode => (bodies.module_code(), true),
    }) else {
        return false;
    };
    let query_expr = sdbl_id.expr_id;
    let (concat_root, concat_pieces) = own_concat_exprs(body, query_expr);
    if is_executed_unmodified(bodies, body, concat_root, is_module_code) {
        return false;
    }
    let marks = |text: &str, parameter: &Name| {
        text.trim_start_matches(|c: char| c == ',' || c.is_whitespace())
            .strip_prefix('&')
            .and_then(|text| text.strip_prefix(parameter.as_str()))
            .is_some_and(|rest| rest.chars().all(|c| c == ',' || c.is_whitespace()))
    };
    body.exprs_iter().any(|(expr_id, expr)| {
        if expr_id == query_expr || concat_pieces.contains(&expr_id) {
            return false;
        }
        let hir::Expr::Literal(hir::Literal::String(text)) = expr else {
            return false;
        };
        parameters.iter().any(|parameter| marks(text, parameter))
    })
}

fn own_concat_exprs(
    body: &hir::Body,
    query_expr: hir::ExprId,
) -> (hir::ExprId, FxHashSet<hir::ExprId>) {
    let mut add_parents: FxHashMap<hir::ExprId, hir::ExprId> = FxHashMap::default();
    for (expr_id, expr) in body.exprs_iter() {
        if let hir::Expr::BinaryOp { lhs, rhs, op: hir::BinaryOp::Add } = expr {
            add_parents.insert(hir::ExprId::from_idx(*lhs), expr_id);
            add_parents.insert(hir::ExprId::from_idx(*rhs), expr_id);
        }
    }
    let mut root = query_expr;
    while let Some(&parent) = add_parents.get(&root) {
        root = parent;
    }
    if root == query_expr {
        return (query_expr, FxHashSet::default());
    }
    let mut result = FxHashSet::default();
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        if !result.insert(id) {
            continue;
        }
        if let hir::Expr::BinaryOp { lhs, rhs, op: hir::BinaryOp::Add } = body.expr(id) {
            stack.push(hir::ExprId::from_idx(*lhs));
            stack.push(hir::ExprId::from_idx(*rhs));
        }
    }
    (root, result)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExecScan {
    Continue,
    Executed,
    Stop,
}

/// Whether `text_expr` is assigned straight to a query object (`q = Новый Запрос(text_expr)` or
/// `q.Текст = text_expr`) and executed (`Выполнить` / `Execute` / batch variants) in the same
/// straight-line block before any rewrite, overwrite, or escape of `q`.
fn is_executed_unmodified(
    bodies: &hir::ModuleBodies,
    body: &hir::Body,
    text_expr: hir::ExprId,
    is_module_code: bool,
) -> bool {
    let Some((assign_stmt, owner)) = find_query_assignment(body, text_expr) else {
        return false;
    };
    let owner_is_module_var =
        is_module_code || bodies.module_vars().iter().any(|v| v.name.fold_lower() == owner[0]);
    let Some(following) = find_following_stmts(body, body.body_stmts_typed(), assign_stmt) else {
        return false;
    };
    for &stmt_idx in following {
        match scan_stmt_for_exec(body, stmt_idx, &owner, owner_is_module_var) {
            ExecScan::Executed => return true,
            ExecScan::Stop => return false,
            ExecScan::Continue => {}
        }
    }
    false
}

fn find_query_assignment(
    body: &hir::Body,
    text_expr: hir::ExprId,
) -> Option<(hir::StmtId, Vec<String>)> {
    for (stmt_id, stmt) in body.stmts_iter() {
        let hir::Stmt::Assign { target, value } = stmt else { continue };
        if hir::ExprId::from_idx(*value) == text_expr {
            if let Some(mut path) = expr_path(body, *target) {
                if path.len() >= 2
                    && matches!(path.last().map(String::as_str), Some("текст" | "text"))
                {
                    path.pop();
                    return Some((stmt_id, path));
                }
            }
        }
        if let hir::Expr::New { type_name: Some(name), args } = body.expr_idx(*value) {
            if matches!(name.as_str().fold_lower().as_str(), "запрос" | "query")
                && args.first().is_some_and(|arg| hir::ExprId::from_idx(*arg) == text_expr)
            {
                if let Some(path) = expr_path(body, *target) {
                    return Some((stmt_id, path));
                }
            }
        }
    }
    None
}

fn find_following_stmts<'a>(
    body: &'a hir::Body,
    stmts: &'a [hir::StmtIdx],
    target: hir::StmtId,
) -> Option<&'a [hir::StmtIdx]> {
    for (i, &stmt_idx) in stmts.iter().enumerate() {
        if hir::StmtId::from_idx(stmt_idx) == target {
            return Some(&stmts[i + 1..]);
        }
        match body.stmt_idx(stmt_idx) {
            hir::Stmt::If(if_stmt) => {
                if let Some(rest) = find_following_stmts(body, &if_stmt.then_branch, target) {
                    return Some(rest);
                }
                for (_, branch) in &if_stmt.elsif_branches {
                    if let Some(rest) = find_following_stmts(body, branch, target) {
                        return Some(rest);
                    }
                }
                if let Some(else_branch) = &if_stmt.else_branch {
                    if let Some(rest) = find_following_stmts(body, else_branch, target) {
                        return Some(rest);
                    }
                }
            }
            hir::Stmt::PreprocIf(pre) => {
                for branch in pre.branches() {
                    if let Some(rest) = find_following_stmts(body, branch.stmts, target) {
                        return Some(rest);
                    }
                }
            }
            hir::Stmt::While { body: inner, .. }
            | hir::Stmt::For { body: inner, .. }
            | hir::Stmt::ForEach { body: inner, .. } => {
                if let Some(rest) = find_following_stmts(body, inner, target) {
                    return Some(rest);
                }
            }
            hir::Stmt::Try { body: try_body, except } => {
                if let Some(rest) = find_following_stmts(body, try_body, target) {
                    return Some(rest);
                }
                if let Some(rest) = find_following_stmts(body, except, target) {
                    return Some(rest);
                }
            }
            _ => {}
        }
    }
    None
}

fn expr_path(body: &hir::Body, expr_idx: hir::ExprIdx) -> Option<Vec<String>> {
    match body.expr_idx(expr_idx) {
        hir::Expr::Path(name) => Some(vec![name.as_str().fold_lower()]),
        hir::Expr::Field { base, field } => {
            let mut path = expr_path(body, *base)?;
            path.push(field.as_str().fold_lower());
            Some(path)
        }
        _ => None,
    }
}

fn is_owner_text(path: &[String], owner: &[String]) -> bool {
    path.len() == owner.len() + 1
        && path[..owner.len()] == *owner
        && matches!(path[owner.len()].as_str(), "текст" | "text")
}

fn touches_owner(path: &[String], owner: &[String]) -> bool {
    path == owner || (path.len() < owner.len() && owner.starts_with(path))
}

fn escapes_owner(path: &[String], owner: &[String]) -> bool {
    touches_owner(path, owner) || (path.starts_with(owner) && !is_owner_text(path, owner))
}

fn scan_stmt_for_exec(
    body: &hir::Body,
    stmt_idx: hir::StmtIdx,
    owner: &[String],
    owner_is_module_var: bool,
) -> ExecScan {
    match body.stmt_idx(stmt_idx) {
        hir::Stmt::Assign { target, value } => {
            match scan_expr_for_exec(body, *value, owner, owner_is_module_var) {
                ExecScan::Continue => {}
                outcome => return outcome,
            }
            if let Some(path) = expr_path(body, *target) {
                if touches_owner(&path, owner) || path.starts_with(owner) {
                    ExecScan::Stop
                } else {
                    ExecScan::Continue
                }
            } else {
                scan_expr_for_exec(body, *target, owner, owner_is_module_var)
            }
        }
        hir::Stmt::Expr(expr) | hir::Stmt::Return { value: Some(expr) } => {
            scan_expr_for_exec(body, *expr, owner, owner_is_module_var)
        }
        hir::Stmt::If(if_stmt) => {
            match scan_expr_for_exec(body, if_stmt.condition, owner, owner_is_module_var) {
                ExecScan::Executed => ExecScan::Executed,
                _ => ExecScan::Stop,
            }
        }
        hir::Stmt::While { condition, .. } => {
            match scan_expr_for_exec(body, *condition, owner, owner_is_module_var) {
                ExecScan::Executed => ExecScan::Executed,
                _ => ExecScan::Stop,
            }
        }
        hir::Stmt::For { from, to, .. } => {
            match scan_expr_for_exec(body, *from, owner, owner_is_module_var) {
                ExecScan::Executed => return ExecScan::Executed,
                ExecScan::Stop => return ExecScan::Stop,
                ExecScan::Continue => {}
            }
            match scan_expr_for_exec(body, *to, owner, owner_is_module_var) {
                ExecScan::Executed => ExecScan::Executed,
                _ => ExecScan::Stop,
            }
        }
        hir::Stmt::ForEach { collection, .. } => {
            match scan_expr_for_exec(body, *collection, owner, owner_is_module_var) {
                ExecScan::Executed => ExecScan::Executed,
                _ => ExecScan::Stop,
            }
        }
        hir::Stmt::VarDecl { .. } | hir::Stmt::Label(_) | hir::Stmt::Return { value: None } => {
            ExecScan::Continue
        }
        hir::Stmt::PreprocIf(_)
        | hir::Stmt::Try { .. }
        | hir::Stmt::Raise { .. }
        | hir::Stmt::Break
        | hir::Stmt::Continue
        | hir::Stmt::Goto(_)
        | hir::Stmt::Execute { .. }
        | hir::Stmt::AddHandler { .. }
        | hir::Stmt::RemoveHandler { .. } => ExecScan::Stop,
    }
}

fn as_method_call(
    body: &hir::Body,
    expr_idx: hir::ExprIdx,
) -> Option<(hir::ExprIdx, &hir::Name, &[hir::ExprIdx])> {
    match body.expr_idx(expr_idx) {
        hir::Expr::MethodCall { receiver, method, args } => Some((*receiver, method, args)),
        hir::Expr::Call { callee, args } => match body.expr_idx(*callee) {
            hir::Expr::Field { base, field } => Some((*base, field, args)),
            _ => None,
        },
        _ => None,
    }
}

fn scan_expr_for_exec(
    body: &hir::Body,
    expr_idx: hir::ExprIdx,
    owner: &[String],
    owner_is_module_var: bool,
) -> ExecScan {
    if let Some((receiver, method, args)) = as_method_call(body, expr_idx) {
        if expr_path(body, receiver).as_deref() == Some(owner) {
            for &arg in args {
                match scan_expr_for_exec(body, arg, owner, owner_is_module_var) {
                    ExecScan::Continue => {}
                    outcome => return outcome,
                }
            }
            return match method.as_str().fold_lower().as_str() {
                "выполнить"
                | "execute"
                | "выполнитьпакет"
                | "executebatch"
                | "выполнитьпакетспромежуточнымиданными"
                | "executebatchwithintermediatedata" => ExecScan::Executed,
                "установитьпараметр" | "setparameter" => ExecScan::Continue,
                _ => ExecScan::Stop,
            };
        }
        match scan_expr_for_exec(body, receiver, owner, owner_is_module_var) {
            ExecScan::Continue => {}
            outcome => return outcome,
        }
        for &arg in args {
            match scan_expr_for_exec(body, arg, owner, owner_is_module_var) {
                ExecScan::Continue => {}
                outcome => return outcome,
            }
        }
        return if owner_is_module_var
            && expr_path(body, receiver).is_some_and(|p| {
                p.len() == 1 && matches!(p[0].as_str(), "этотобъект" | "thisobject")
            }) {
            ExecScan::Stop
        } else {
            ExecScan::Continue
        };
    }
    if let Some(path) = expr_path(body, expr_idx) {
        return if escapes_owner(&path, owner) { ExecScan::Stop } else { ExecScan::Continue };
    }
    match body.expr_idx(expr_idx) {
        hir::Expr::BinaryOp { lhs, rhs, .. } => {
            match scan_expr_for_exec(body, *lhs, owner, owner_is_module_var) {
                ExecScan::Continue => scan_expr_for_exec(body, *rhs, owner, owner_is_module_var),
                outcome => outcome,
            }
        }
        hir::Expr::UnaryOp { expr, .. } | hir::Expr::Await { expr } => {
            scan_expr_for_exec(body, *expr, owner, owner_is_module_var)
        }
        hir::Expr::Ternary { condition, .. } => {
            match scan_expr_for_exec(body, *condition, owner, owner_is_module_var) {
                ExecScan::Executed => ExecScan::Executed,
                _ => ExecScan::Stop,
            }
        }
        hir::Expr::Call { callee, args } => {
            match scan_expr_for_exec(body, *callee, owner, owner_is_module_var) {
                ExecScan::Continue => {}
                outcome => return outcome,
            }
            for &arg in args {
                match scan_expr_for_exec(body, arg, owner, owner_is_module_var) {
                    ExecScan::Continue => {}
                    outcome => return outcome,
                }
            }
            if owner_is_module_var {
                ExecScan::Stop
            } else {
                ExecScan::Continue
            }
        }
        hir::Expr::Index { base, index } => {
            match scan_expr_for_exec(body, *base, owner, owner_is_module_var) {
                ExecScan::Continue => scan_expr_for_exec(body, *index, owner, owner_is_module_var),
                outcome => outcome,
            }
        }
        hir::Expr::Field { base, .. } => {
            scan_expr_for_exec(body, *base, owner, owner_is_module_var)
        }
        hir::Expr::New { args, .. } | hir::Expr::Array(args) => {
            for &arg in args {
                match scan_expr_for_exec(body, arg, owner, owner_is_module_var) {
                    ExecScan::Continue => {}
                    outcome => return outcome,
                }
            }
            ExecScan::Continue
        }
        hir::Expr::MethodCall { .. }
        | hir::Expr::Literal(_)
        | hir::Expr::Missing
        | hir::Expr::Path(_) => ExecScan::Continue,
    }
}

pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    crate::sdbl_utils::collect_sdbl_via_dispatch(
        ctx,
        DiagnosticCode::UnionFieldCountMismatch,
        dispatch,
    )
}

#[cfg(test)]
mod tests {
    use crate::standalone_query::validate_query_text;
    use crate::test_utils::format_diags;
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use expect_test::{expect, Expect};

    /// The count of a plain select list is a fact of the query text, so the rule is checked here
    /// without a resolver on purpose.
    fn check(query: &str, expected: Expect) {
        let config = DiagnosticsConfig::all_enabled();
        let diagnostics: Vec<_> = validate_query_text(&config, None, query)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::UnionFieldCountMismatch)
            .collect();
        expected.assert_eq(&format_diags(query, &diagnostics));
    }

    #[test]
    fn positive_second_part_has_fewer_fields() {
        check(
            "ВЫБРАТЬ
	Б.Наименование КАК Наименование,
	Б.ПометкаУдаления КАК ПометкаУдаления
ИЗ
	Справочник.ИнформационныеБазы КАК Б
ОБЪЕДИНИТЬ ВСЕ
ВЫБРАТЬ
	Т.Наименование КАК Наименование
ИЗ
	Справочник.ИнформационныеБазы КАК Т",
            expect![[r#"
                UnionFieldCountMismatch @ 8:2..8:33
                  message: Разное количество полей в объединяемых запросах: в первом запросе 2, в этом 1
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn negative_equal_counts() {
        check(
            "ВЫБРАТЬ
	Б.Наименование КАК Наименование,
	Б.ПометкаУдаления КАК ПометкаУдаления
ИЗ
	Справочник.ИнформационныеБазы КАК Б
ОБЪЕДИНИТЬ ВСЕ
ВЫБРАТЬ
	Т.Наименование КАК Наименование,
	Т.ПометкаУдаления КАК ПометкаУдаления
ИЗ
	Справочник.ИнформационныеБазы КАК Т",
            expect![[""]],
        );
    }

    #[test]
    fn negative_asterisk_over_an_unenumerable_source_is_silent() {
        check(
            "ВЫБРАТЬ
	Б.*
ИЗ
	Справочник.ИнформационныеБазы КАК Б
ОБЪЕДИНИТЬ ВСЕ
ВЫБРАТЬ
	Т.Наименование КАК Наименование
ИЗ
	Справочник.ИнформационныеБазы КАК Т",
            expect![[""]],
        );
    }

    #[test]
    fn positive_only_the_mismatching_part_of_three_is_reported() {
        check(
            "ВЫБРАТЬ А.Код КАК Код ИЗ Справочник.Валюты КАК А
ОБЪЕДИНИТЬ ВСЕ
ВЫБРАТЬ Б.Код КАК Код ИЗ Справочник.Валюты КАК Б
ОБЪЕДИНИТЬ ВСЕ
ВЫБРАТЬ Г.Код КАК Код, Г.Наименование КАК Наименование ИЗ Справочник.Валюты КАК Г",
            expect![[r#"
                UnionFieldCountMismatch @ 5:9..5:55
                  message: Разное количество полей в объединяемых запросах: в первом запросе 1, в этом 2
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn positive_union_inside_a_derived_table() {
        check(
            "ВЫБРАТЬ Т.Код КАК Код ИЗ (
ВЫБРАТЬ А.Код КАК Код, А.Наименование КАК Наименование ИЗ Справочник.Валюты КАК А
ОБЪЕДИНИТЬ ВСЕ
ВЫБРАТЬ Б.Код КАК Код ИЗ Справочник.Валюты КАК Б) КАК Т",
            expect![[r#"
                UnionFieldCountMismatch @ 4:9..4:22
                  message: Разное количество полей в объединяемых запросах: в первом запросе 2, в этом 1
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn positive_union_inside_in_subquery() {
        check(
            "ВЫБРАТЬ Т.Код КАК Код ИЗ Справочник.Валюты КАК Т
ГДЕ Т.Код В (ВЫБРАТЬ А.Код ИЗ Справочник.Валюты КАК А
ОБЪЕДИНИТЬ ВСЕ
ВЫБРАТЬ Б.Код, Б.Наименование ИЗ Справочник.Валюты КАК Б)",
            expect![[r#"
                UnionFieldCountMismatch @ 4:9..4:30
                  message: Разное количество полей в объединяемых запросах: в первом запросе 1, в этом 2
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn asterisk_over_a_derived_table_is_counted_through_its_select_list() {
        check(
            "ВЫБРАТЬ Т.* ИЗ (ВЫБРАТЬ А.Код КАК Код, А.Наименование КАК Наименование ИЗ Справочник.Валюты КАК А) КАК Т
ОБЪЕДИНИТЬ ВСЕ
ВЫБРАТЬ Б.Код КАК Код ИЗ Справочник.Валюты КАК Б",
            expect![[r#"
                UnionFieldCountMismatch @ 3:9..3:22
                  message: Разное количество полей в объединяемых запросах: в первом запросе 2, в этом 1
                  severity: Blocker"#]],
        );
        check(
            "ВЫБРАТЬ Т.* ИЗ (ВЫБРАТЬ А.Код КАК Код, А.Наименование КАК Наименование ИЗ Справочник.Валюты КАК А) КАК Т
ОБЪЕДИНИТЬ ВСЕ
ВЫБРАТЬ Б.Код КАК Код, Б.Наименование КАК Наименование ИЗ Справочник.Валюты КАК Б",
            expect![[""]],
        );
    }

    #[test]
    fn a_syntax_error_silences_the_count() {
        check(
            "ВЫБРАТЬ А.Код КАК Код, А.Наименование КАК Наименование ИЗ Справочник.Валюты КАК А
ОБЪЕДИНИТЬ ВСЕ
ВЫБРАТЬ Б.Код КАК Код ИЗ Справочник.Валюты КАК Б ГДЕ ((",
            expect![[""]],
        );
    }

    #[test]
    fn negative_comma_source_with_unlowered_join_asterisk_is_silent() {
        check(
            "SELECT * FROM (SELECT 1 AS X) AS A, (SELECT 2 AS Y) AS B INNER JOIN (SELECT 3 AS Z) AS C ON B.Y = C.Z
UNION ALL
SELECT 1 AS X, 2 AS Y, 3 AS Z",
            expect![[""]],
        );
    }

    #[test]
    fn positive_union_mismatch_in_virtual_table_param_is_reported() {
        let query = "ВЫБРАТЬ О.Товар ИЗ РегистрНакопления.Товары.Остатки(&Дата, Товар В (ВЫБРАТЬ С.Ссылка ИЗ Справочник.Номенклатура КАК С ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ Н.Ссылка, Н.Код ИЗ Справочник.Номенклатура КАК Н)) КАК О";
        let found: Vec<_> = validate_query_text(&DiagnosticsConfig::all_enabled(), None, query)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::UnionFieldCountMismatch)
            .collect();
        assert_eq!(found.len(), 1, "{found:?}");
    }

    #[test]
    fn negative_synthetic_query_parse_error_silences_union_mismatch() {
        let ds = validate_query_text(
            &DiagnosticsConfig::all_enabled(),
            None,
            "SELECT (SELECT 1 AS X) AS X, 2 AS Y UNION ALL SELECT 3 AS X",
        );
        assert!(ds.iter().any(|d| d.code == DiagnosticCode::QueryParseError));
        assert!(!ds.iter().any(|d| d.code == DiagnosticCode::UnionFieldCountMismatch));
    }
}
