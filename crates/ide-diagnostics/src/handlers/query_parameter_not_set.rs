use hir::{Body, Expr, ExprIdx, IdConversion, Literal, SourceMapAt, Stmt};
use rustc_hash::{FxHashMap, FxHashSet};
use stdx::case::{eq_ignore_case, fold_lower_per_char};
use syntax::{SyntaxKind, SyntaxNode, TextRange, TextSize};

use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 5,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Sql, MetadataTag::Error],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "warning",
};

/// A query parameter that certainly has no value at an execution of the query.
///
/// Reports only when the body shows the whole life of the `Запрос` object: a local name
/// created once, given one literal text, and otherwise used only to set parameters by literal
/// names, to set the temporary tables manager and to execute. Any other use of the name keeps
/// the query silent, since it may change the parameters or the text.
pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let code = DiagnosticCode::QueryParameterNotSet;
    if ctx.is_disabled_with_metadata(code) {
        return Vec::new();
    }

    let queries = ctx.all_sdbl_in_file();
    if queries.is_empty() {
        return Vec::new();
    }
    let bodies = ctx.module_bodies();
    let module_vars: FxHashSet<String> =
        bodies.module_vars().iter().map(|var| fold_lower_per_char(&var.name)).collect();
    let source = ctx.file_text();
    let mut objects: FxHashMap<hir::DefWithBodyId, FxHashMap<hir::ExprId, QueryObject>> =
        FxHashMap::default();
    let mut root = None;

    let mut diagnostics = Vec::new();
    for (id, info) in queries.iter() {
        // Braces belong to the report builder's extension of the query language.
        if info.incomplete || info.query_text.contains('{') {
            continue;
        }
        let Some(ast) = info.query_ast.as_ref().filter(|ast| !ast.has_errors()) else {
            continue;
        };
        let parameters = parameters(&ast.syntax_node());
        if parameters.is_empty() {
            continue;
        }

        let by_text = objects.entry(id.owner).or_insert_with(|| {
            let placed = match id.owner {
                hir::DefWithBodyId::Method(key) => bodies.body(key).zip(bodies.source_map(key)),
                hir::DefWithBodyId::ModuleCode => {
                    bodies.module_code_result().map(|code| (code.body(), code.source_map()))
                }
            };
            placed.map(|(body, map)| query_objects(body, map, &module_vars)).unwrap_or_default()
        });
        let Some(object) = by_text.get(&id.expr_id) else {
            continue;
        };

        let mut unset = parameters.into_iter().filter(|(name, _)| object.is_unset(name)).peekable();
        if unset.peek().is_none() {
            continue;
        }
        let root = root.get_or_insert_with(|| ctx.parse().syntax_node());
        if in_method_with_raw_insert(root, info.bsl_literal_range) {
            continue;
        }
        let mapper = crate::sdbl_utils::SdblPositionMapper::from_query_info_without_line_index(
            info, &source,
        );
        diagnostics.extend(unset.map(|(name, range)| Diagnostic {
            code,
            message: match ctx.locale() {
                base_db::Locale::Ru => {
                    format!("Параметру запроса '&{name}' не задано значение до выполнения запроса")
                }
                base_db::Locale::En => {
                    format!("Query parameter '&{name}' has no value when the query is executed")
                }
            },
            severity: ctx.config.severity(code),
            range: mapper.map_range(range, &info.query_text),
            tags: ctx.config.tags(code),
            fixes: vec![],
        }));
    }
    diagnostics
}

/// The parameters of a query text, each at its first place.
fn parameters(query: &SyntaxNode) -> Vec<(String, TextRange)> {
    let mut seen = FxHashSet::default();
    query
        .descendants()
        .filter(|node| node.kind() == SyntaxKind::SDBL_PARAMETER)
        .filter_map(|node| {
            let token = node
                .children_with_tokens()
                .filter_map(|child| child.into_token())
                .find(|token| !token.kind().is_trivia())?;
            let name = token.text().strip_prefix('&').filter(|name| !name.is_empty())?;
            seen.insert(fold_lower_per_char(name)).then(|| (name.to_string(), token.text_range()))
        })
        .collect()
}

/// `#Вставка` is kept as raw text, so a parameter set inside it is not in the body.
fn in_method_with_raw_insert(root: &SyntaxNode, literal: TextRange) -> bool {
    let element = root.covering_element(literal);
    let node = element.as_node().cloned().or_else(|| element.parent());
    let owner = node
        .into_iter()
        .flat_map(|node| node.ancestors())
        .find(|node| matches!(node.kind(), SyntaxKind::PROCEDURE_DEF | SyntaxKind::FUNCTION_DEF));
    owner
        .unwrap_or_else(|| root.clone())
        .descendants()
        .any(|node| node.kind() == SyntaxKind::PRE_INSERT_DIR)
}

/// What one body does with one name holding a `Запрос`.
#[derive(Default)]
struct QueryObject {
    created: usize,
    texts: Vec<hir::ExprId>,
    /// Parameters given a value, with the place of the call.
    given: Vec<(String, TextSize)>,
    /// Executions, with whether the order of the text may differ from the order of execution.
    executions: Vec<(TextSize, bool)>,
}

impl QueryObject {
    fn is_unset(&self, parameter: &str) -> bool {
        let mut set_at = self
            .given
            .iter()
            .filter(|(name, _)| eq_ignore_case(name, parameter))
            .map(|&(_, at)| at)
            .peekable();
        if set_at.peek().is_none() {
            return true;
        }
        let first_set = set_at.min();
        self.executions.iter().any(|&(at, reordered)| !reordered && first_set > Some(at))
    }
}

/// The queries of `body` whose whole life is visible in it, by the literal of their text.
fn query_objects(
    body: &Body,
    map: SourceMapAt<'_>,
    module_vars: &FxHashSet<String>,
) -> FxHashMap<hir::ExprId, QueryObject> {
    let mut objects: FxHashMap<String, QueryObject> = FxHashMap::default();
    if body.is_lowering_incomplete() || body.has_torn_conditionals() {
        return FxHashMap::default();
    }

    let mut foreign = module_vars.clone();
    foreign.extend(body.params().map(|id| fold_lower_per_char(body.binding(id).name.as_str())));
    let mut understood: FxHashSet<ExprIdx> = FxHashSet::default();
    let mut loops: Vec<TextRange> = Vec::new();
    let mut has_goto = false;

    for (stmt_id, stmt) in body.stmts_iter() {
        match stmt {
            // Code from a string may use any variable of the body.
            Stmt::Execute { .. } => return FxHashMap::default(),
            Stmt::Goto(_) => has_goto = true,
            Stmt::While { .. } => loops.extend(map.stmt_range(stmt_id)),
            Stmt::For { var, .. } | Stmt::ForEach { var, .. } => {
                loops.extend(map.stmt_range(stmt_id));
                foreign.insert(fold_lower_per_char(body.binding_idx(*var).name.as_str()));
            }
            Stmt::Assign { target, value } => match body.expr_idx(*target) {
                Expr::Path(name) => {
                    let Some(text) = created_query(body, *value) else { continue };
                    understood.insert(*target);
                    let object = objects.entry(fold_lower_per_char(name.as_str())).or_default();
                    object.created += 1;
                    object.texts.extend(text);
                }
                Expr::Field { base, field } if is_any_of(field, &["Текст", "Text"]) => {
                    let Expr::Path(name) = body.expr_idx(*base) else { continue };
                    understood.insert(*base);
                    let object = objects.entry(fold_lower_per_char(name.as_str())).or_default();
                    object.texts.push(hir::ExprId::from_idx(*value));
                }
                _ => {}
            },
            _ => {}
        }
    }
    objects.retain(|name, object| {
        object.created == 1 && object.texts.len() == 1 && !foreign.contains(name)
    });
    if objects.is_empty() {
        return FxHashMap::default();
    }

    for (expr_id, expr) in body.exprs_iter() {
        let (receiver, method, args) = match expr {
            Expr::MethodCall { receiver, method, args } => (*receiver, method, args),
            Expr::Call { callee, args } => match body.expr_idx(*callee) {
                Expr::Field { base, field } => (*base, field, args),
                Expr::Path(name) if is_any_of(name, &["Вычислить", "Eval"]) => {
                    return FxHashMap::default();
                }
                _ => continue,
            },
            Expr::Field { base, field }
                if is_any_of(field, &["МенеджерВременныхТаблиц", "TempTablesManager"]) =>
            {
                understood.insert(*base);
                continue;
            }
            _ => continue,
        };
        let Expr::Path(name) = body.expr_idx(receiver) else { continue };
        let Some(object) = objects.get_mut(&fold_lower_per_char(name.as_str())) else { continue };
        let Some(range) = map.expr_range(expr_id) else { continue };
        if is_any_of(method, &["УстановитьПараметр", "SetParameter"]) {
            let parameter = args.first().map(|&arg| body.expr_idx(arg));
            let Some(Expr::Literal(Literal::String(parameter))) = parameter else { continue };
            object.given.push((parameter.trim().to_string(), range.start()));
        } else if is_any_of(method, &["Выполнить", "Execute", "ВыполнитьПакет", "ExecuteBatch"])
        {
            let reordered = has_goto || loops.iter().any(|stmt| stmt.contains_range(range));
            object.executions.push((range.start(), reordered));
        } else {
            continue;
        }
        understood.insert(receiver);
    }

    for (expr_id, expr) in body.exprs_iter() {
        if let Expr::Path(name) = expr {
            if !understood.contains(&expr_id.to_idx()) {
                objects.remove(&fold_lower_per_char(name.as_str()));
            }
        }
    }
    objects
        .into_values()
        .filter(|object| !object.executions.is_empty())
        .map(|object| (object.texts[0], object))
        .collect()
}

/// `Новый Запрос` with the text given to the constructor, if any.
fn created_query(body: &Body, value: ExprIdx) -> Option<Option<hir::ExprId>> {
    let Expr::New { type_name: Some(name), args } = body.expr_idx(value) else {
        return None;
    };
    if !is_any_of(name, &["Запрос", "Query"]) {
        return None;
    }
    let text = args.first().filter(|&&arg| !matches!(body.expr_idx(arg), Expr::Missing));
    Some(text.map(|&arg| hir::ExprId::from_idx(arg)))
}

fn is_any_of(name: &hir::Name, candidates: &[&str]) -> bool {
    candidates.iter().any(|candidate| eq_ignore_case(name.as_str(), candidate))
}

#[cfg(test)]
mod tests {
    use crate::test_utils::check_hir_diagnostic;
    use crate::DiagnosticCode;

    /// Line and text of every finding.
    fn check(source: &str) -> Vec<(usize, String)> {
        check_hir_diagnostic(source)
            .into_iter()
            .filter(|diag| diag.code == DiagnosticCode::QueryParameterNotSet)
            .map(|diag| {
                let start = usize::from(diag.range.start());
                let text = source[start..usize::from(diag.range.end())].to_string();
                (source[..start].matches('\n').count() + 1, text)
            })
            .collect()
    }

    fn method(body: &str) -> String {
        format!("Процедура Тест(Флаг, Знач Даты)\n{body}\nКонецПроцедуры\n")
    }

    /// One query with `&Дата` on line 2, then `rest`.
    fn query(rest: &str) -> String {
        method(&format!("Запрос = Новый Запрос(\"ВЫБРАТЬ &Дата КАК Дата\");\n{rest}"))
    }

    fn on_line_2() -> Vec<(usize, String)> {
        vec![(2, "&Дата".to_string())]
    }

    #[test]
    fn a_parameter_without_a_value_is_reported_in_a_method_and_in_module_code() {
        assert_eq!(check(&query("Запрос.Выполнить();")), on_line_2());
        assert_eq!(
            check("Запрос = Новый Запрос(\"ВЫБРАТЬ &Дата КАК Дата\");\nРезультат = Запрос.Выполнить();\n"),
            [(1, "&Дата".to_string())],
        );
        let set = "Запрос.УстановитьПараметр(\"Дата\", Дата(2026, 1, 1));\nЗапрос.Выполнить();";
        assert!(check(&query(set)).is_empty());
        assert!(check(&query("Запрос.УстановитьПараметр(\"ДАТА\", 1);\nЗапрос.Выполнить();"))
            .is_empty());
    }

    #[test]
    fn every_unset_parameter_is_reported_once_at_its_first_place() {
        let source = method(
            "Запрос = Новый Запрос;\n\
             Запрос.Текст =\n\
             \"ВЫБРАТЬ\n\
             |\tТ.Ссылка КАК Ссылка\n\
             |ИЗ\n\
             |\tСправочник.Товары КАК Т\n\
             |ГДЕ\n\
             |\tТ.Код = &Код И Т.Имя <> \"\"&Строка\"\" // &Комментарий\n\
             |\tИ (Т.Вес > &Вес ИЛИ Т.Объем > &вес) И Т.Цена = &Цена\";\n\
             Запрос.УстановитьПараметр(\"Цена\", 1);\n\
             Выборка = Запрос.Выполнить().Выбрать();",
        );
        assert_eq!(check(&source), [(9, "&Код".to_string()), (10, "&Вес".to_string())]);
    }

    #[test]
    fn english_spelling_is_understood() {
        let source = |set: &str| {
            format!(
                "Procedure Test()\nQuery = New Query;\nQuery.Text = \"SELECT &Date AS Date\";\n{set}Query.ExecuteBatch();\nEndProcedure\n"
            )
        };
        assert_eq!(check(&source("")), [(3, "&Date".to_string())]);
        assert!(check(&source("Query.SetParameter(\"Date\", 1);\n")).is_empty());
    }

    #[test]
    fn a_value_set_after_the_execution_is_too_late() {
        assert_eq!(
            check(&query("Запрос.Выполнить();\nЗапрос.УстановитьПараметр(\"Дата\", 1);")),
            on_line_2(),
        );
        for rest in [
            "Для Н = 1 По 2 Цикл\nЕсли Н = 2 Тогда Запрос.Выполнить(); КонецЕсли;\nЗапрос.УстановитьПараметр(\"Дата\", 1);\nКонецЦикла;",
            "Перейти ~Начало;\n~Конец:\nЗапрос.Выполнить();\nВозврат;\n~Начало:\nЗапрос.УстановитьПараметр(\"Дата\", 1);\nПерейти ~Конец;",
        ] {
            assert!(check(&query(rest)).is_empty(), "{rest}");
        }
    }

    #[test]
    fn a_value_set_in_one_branch_may_be_there() {
        let rest = "Если Флаг Тогда\nЗапрос.УстановитьПараметр(\"Дата\", 1);\nКонецЕсли;\nЗапрос.Выполнить();";
        assert!(check(&query(rest)).is_empty());
        let rest = "Если Флаг Тогда\nЗапрос.Выполнить();\nКонецЕсли;";
        assert_eq!(check(&query(rest)), on_line_2());
    }

    #[test]
    fn the_temporary_tables_manager_does_not_hide_the_query() {
        let rest =
            "Запрос.МенеджерВременныхТаблиц = Новый МенеджерВременныхТаблиц;\nЗапрос.Выполнить();";
        assert_eq!(check(&query(rest)), on_line_2());
    }

    #[test]
    fn a_query_that_may_change_elsewhere_is_left_alone() {
        for rest in [
            "Заполнить(Запрос);\nЗапрос.Выполнить();",
            "Запрос.Параметры.Вставить(\"Дата\", 1);\nЗапрос.Выполнить();",
            "Запрос.УстановитьПараметр(Даты, 1);\nЗапрос.Выполнить();",
            "Другой = Запрос;\nДругой.УстановитьПараметр(\"Дата\", 1);\nЗапрос.Выполнить();",
            "Запрос.Текст = СтрЗаменить(Запрос.Текст, \"&Дата\", \"1\");\nЗапрос.Выполнить();",
            "Запрос.Текст = \"ВЫБРАТЬ 1 КАК К\";\nЗапрос.Выполнить();",
            "Выполнить(\"Запрос.УстановитьПараметр(\"\"Дата\"\", 1)\");\nЗапрос.Выполнить();",
            "А = Вычислить(\"Заполнить(Запрос)\");\nЗапрос.Выполнить();",
            "Если Флаг Тогда Запрос = Даты; КонецЕсли;\nЗапрос.Выполнить();",
            "Запрос.УстановитьПараметр(\"Прочее\", 1);",
            "Возврат Запрос;",
        ] {
            assert!(check(&query(rest)).is_empty(), "{rest}");
        }
    }

    #[test]
    fn a_name_the_body_does_not_own_is_left_alone() {
        let source = query("Заполнить();\nЗапрос.Выполнить();");
        assert_eq!(check(&source), on_line_2());
        assert!(check(&format!("Перем Запрос;\n\n{source}")).is_empty());
        assert!(check(&source.replace("(Флаг,", "(Запрос,")).is_empty());
    }

    #[test]
    fn a_text_built_at_run_time_is_left_alone() {
        for text in [
            "\"ВЫБРАТЬ &Дата КАК Дата \" + Даты",
            "СтрШаблон(\"ВЫБРАТЬ &Дата КАК Дата ИЗ %1 КАК Т\", Даты)",
            "Даты",
        ] {
            let source = method(&format!(
                "Запрос = Новый Запрос;\nЗапрос.Текст = {text};\nЗапрос.Выполнить();"
            ));
            assert!(check(&source).is_empty(), "{text}");
        }
        let builder = "Построитель = Новый ПостроительЗапроса(\"ВЫБРАТЬ &Дата КАК Дата\");\nПостроитель.Выполнить();";
        assert!(check(&method(builder)).is_empty());
    }

    #[test]
    fn a_method_with_inserted_extension_code_is_left_alone() {
        let source = |marks: [&str; 2]| {
            format!(
                "&ИзменениеИКонтроль(\"Тест\")\nПроцедура Расш_Тест()\nЗапрос = Новый Запрос(\"ВЫБРАТЬ &Дата КАК Дата\");\n{}\nА = 1;\n{}\nЗапрос.Выполнить();\nКонецПроцедуры\n",
                marks[0], marks[1]
            )
        };
        assert_eq!(check(&source(["", ""])), [(3, "&Дата".to_string())]);
        assert!(check(&source(["#Вставка", "#КонецВставки"])).is_empty());
    }
}
