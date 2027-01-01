use hir::LocalRange;
use rustc_hash::FxHashSet;
use stdx::case::fold_lower_per_char;
use syntax::{SyntaxKind, SyntaxNode, TextRange};

use crate::define_metadata;
use crate::metadata::*;
use crate::sdbl_utils::{build_line_index_shared, SdblPositionMapper};
use crate::{BodyContext, Diagnostic, DiagnosticCode};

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

/// A query parameter that certainly has no value at a reachable execution of the query.
///
/// Reports only when `hir-ty` proves the query literal is executed on a local unshared `Запрос`
/// object whose parameter bindings along the body's CFG do not cover `&Name`.
pub fn check_body(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    let code = DiagnosticCode::QueryParameterNotSet;
    if ctx.is_disabled_with_metadata(code) {
        return;
    }

    let body = ctx.body();
    if body.sdbl_exprs().next().is_none() {
        return;
    }
    let facts = ctx.executed_query_parameter_facts();
    if facts.is_empty() {
        return;
    }

    let mut source_index: Option<(String, Vec<usize>)> = None;
    for (expr_id, literal_range, query) in body.sdbl_exprs() {
        let Some(fact) = facts.get(&expr_id) else {
            continue;
        };
        if query.incomplete {
            continue;
        }
        let Some(ast) = query.query_ast.as_ref().filter(|ast| !ast.has_errors()) else {
            continue;
        };
        let syntax = ast.syntax_node();
        // Braces outside strings and comments belong to the report builder's extension of SDBL.
        if has_query_extension(&syntax) {
            continue;
        }
        let parameters = parameters(&syntax);
        if parameters.is_empty() {
            continue;
        }
        let mut unset =
            parameters.into_iter().filter(|(name, _)| !fact.is_parameter_covered(name)).peekable();
        if unset.peek().is_none() {
            continue;
        }

        let (body_source, line_starts) = source_index.get_or_insert_with(|| {
            let text = ctx.root().text().to_string();
            let starts = build_line_index_shared(&text);
            (text, starts)
        });
        let mapper = SdblPositionMapper::from_body_query(
            literal_range.in_root(),
            query,
            body_source,
            line_starts,
        );
        acc.extend(unset.map(|(name, range)| Diagnostic {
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
            range: LocalRange::of_detached_node(mapper.map_range(range, &query.query_text)),
            tags: ctx.config.tags(code),
            fixes: vec![],
        }));
    }
}

/// Whether the parsed SDBL syntax tree contains a `{` query-language extension token outside
/// comments and string literals.
fn has_query_extension(query: &SyntaxNode) -> bool {
    query
        .descendants_with_tokens()
        .filter_map(|el| el.into_token())
        .any(|token| token.kind() == SyntaxKind::L_BRACE)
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

#[cfg(test)]
mod tests {
    use crate::test_utils::check_hir_diagnostic;
    use crate::DiagnosticCode;

    type Findings = Vec<(usize, String)>;

    /// Line and text of every finding.
    fn check(source: &str) -> Findings {
        query_param_findings(source, check_hir_diagnostic(source))
    }

    fn query_param_findings(source: &str, diags: Vec<crate::Diagnostic>) -> Findings {
        diags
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
    fn unconditional_execution_before_set_in_loop_is_reported() {
        assert_eq!(
            check(&query(
                "Для Н = 1 По 2 Цикл\n\tЗапрос.Выполнить();\n\tЗапрос.УстановитьПараметр(\"Дата\", 1);\nКонецЦикла;",
            )),
            on_line_2(),
        );
        let text_in_loop = method(
            "Запрос = Новый Запрос;\n\
             Для Н = 1 По 2 Цикл\n\
             \tЗапрос.Текст = \"ВЫБРАТЬ &Дата КАК Дата\";\n\
             \tЗапрос.Выполнить();\n\
             \tЗапрос.УстановитьПараметр(\"Дата\", 1);\n\
             КонецЦикла;",
        );
        assert_eq!(check(&text_in_loop), [(4, "&Дата".to_string())]);
    }

    #[test]
    fn unreachable_execution_after_return_is_ignored() {
        let rest = "Если Флаг Тогда\nВозврат;\nЗапрос.Выполнить();\nКонецЕсли;\nЗапрос.УстановитьПараметр(\"Дата\", 1);\nЗапрос.Выполнить();";
        assert!(check(&query(rest)).is_empty());
    }

    #[test]
    fn nested_calls_in_set_parameter_arguments_follow_evaluation_order() {
        assert_eq!(
            check(&query("Запрос.УстановитьПараметр(\"Дата\", Запрос.Выполнить());")),
            on_line_2(),
        );
        assert!(check(&query(
            "Запрос.УстановитьПараметр(\"Дата\", Заполнить(Запрос));\nЗапрос.Выполнить();"
        ))
        .is_empty());
    }

    #[test]
    fn try_except_control_flow_is_respected() {
        assert_eq!(
            check(&query(
                "Попытка\n\tЗапрос.Выполнить();\nИсключение\n\tЗапрос.УстановитьПараметр(\"Дата\", 1);\nКонецПопытки;",
            )),
            on_line_2(),
        );
        assert!(check(&query(
            "Попытка\n\tЗапрос.УстановитьПараметр(\"Дата\", 1);\n\tМожетУпасть();\nИсключение\n\tЗапрос.Выполнить();\nКонецПопытки;",
        ))
        .is_empty());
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
    fn reused_query_variable_tracks_parameters_across_texts() {
        let ok = method(
            "Запрос = Новый Запрос(\"ВЫБРАТЬ &А КАК А\");\n\
             Запрос.УстановитьПараметр(\"А\", 1);\n\
             Запрос.Выполнить();\n\
             Запрос.УстановитьПараметр(\"Б\", 2);\n\
             Запрос.Текст = \"ВЫБРАТЬ &Б КАК Б\";\n\
             Запрос.Выполнить();",
        );
        assert!(check(&ok).is_empty());

        let missing = method(
            "Запрос = Новый Запрос(\"ВЫБРАТЬ &А КАК А\");\n\
             Запрос.УстановитьПараметр(\"А\", 1);\n\
             Запрос.Выполнить();\n\
             Запрос.Текст = \"ВЫБРАТЬ &Б КАК Б\";\n\
             Запрос.Выполнить();",
        );
        assert_eq!(check(&missing), [(5, "&Б".to_string())]);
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
    fn braces_in_comments_and_strings_do_not_hide_unset_parameters() {
        assert_eq!(
            check(&method(
                "Запрос = Новый Запрос(\"ВЫБРАТЬ &Дата КАК Дата // {проверка}\");\nЗапрос.Выполнить();",
            )),
            on_line_2(),
        );
        assert_eq!(
            check(&method(
                "Запрос = Новый Запрос(\"ВЫБРАТЬ &Дата КАК Дата, \"\"{проверка}\"\" КАК Метка\");\nЗапрос.Выполнить();",
            )),
            on_line_2(),
        );
        assert!(check(&method(
            "Запрос = Новый Запрос(\"ВЫБРАТЬ &Дата КАК Дата ИЗ Справочник.Товары КАК Т {ГДЕ Т.Ссылка = &Дата}\");\nЗапрос.Выполнить();",
        ))
        .is_empty());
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

    #[test]
    fn raw_insert_in_a_method_does_not_silence_module_code() {
        let source = "&ИзменениеИКонтроль(\"Тест\")\n\
                      Процедура Расш_Тест()\n\
                      #Вставка\n\
                      А = 1;\n\
                      #КонецВставки\n\
                      КонецПроцедуры\n\
                      Запрос = Новый Запрос(\"ВЫБРАТЬ &Дата КАК Дата\");\n\
                      Запрос.Выполнить();\n";
        assert_eq!(check(source), [(7, "&Дата".to_string())]);
    }

    #[test]
    fn short_circuit_and_ternary_skip_unselected_branches() {
        for rest in [
            "Запрос.УстановитьПараметр(\"Дата\", ?(Истина, 1, Запрос.Выполнить()));\nЗапрос.Выполнить();",
            "Запрос.УстановитьПараметр(\"Дата\", ?(НЕ Истина, Запрос.Выполнить(), 1));\nЗапрос.Выполнить();",
            "Если Ложь И Запрос.Выполнить() <> Неопределено Тогда КонецЕсли;\nЗапрос.УстановитьПараметр(\"Дата\", 1);\nЗапрос.Выполнить();",
            "Если Истина ИЛИ Запрос.Выполнить() <> Неопределено Тогда КонецЕсли;\nЗапрос.УстановитьПараметр(\"Дата\", 1);\nЗапрос.Выполнить();",
            "Если ?(Истина, Ложь, Флаг) И ЗначениеЗаполнено(Запрос) Тогда\nЗапрос.Выполнить();\nКонецЕсли;",
            "Попытка\nЕсли Ложь И ЗначениеЗаполнено(Запрос) Тогда\nВозврат;\nКонецЕсли;\nИсключение\nЗапрос.Выполнить();\nКонецПопытки;\nЗапрос.УстановитьПараметр(\"Дата\", 1);\nЗапрос.Выполнить();",
        ] {
            assert!(check(&query(rest)).is_empty(), "{rest}");
        }
    }

    #[test]
    fn empty_for_loop_body_is_unreachable() {
        let rest = "Для Н = 2 По 1 Цикл\n\
                    Запрос.Выполнить();\n\
                    Запрос.УстановитьПараметр(\"Дата\", 1);\n\
                    КонецЦикла;\n\
                    Запрос.УстановитьПараметр(\"Дата\", 1);\n\
                    Запрос.Выполнить();";
        assert!(check(&query(rest)).is_empty());

        let clobbered = method(
            "Перем З;\n\
             З = Новый Запрос(\"ВЫБРАТЬ &Дата КАК Дата\");\n\
             Для З = 2 По 1 Цикл\n\
             Сообщить(З);\n\
             КонецЦикла;\n\
             З.Выполнить();",
        );
        assert!(check(&clobbered).is_empty());
    }

    #[test]
    fn module_variable_case_folding_matches_hir() {
        let source = "Перем \u{039F}\u{03A3};\n\
                      Процедура Тест()\n\
                      \u{03BF}\u{03C3} = Новый Запрос(\"ВЫБРАТЬ &Дата КАК Дата\");\n\
                      Настроить();\n\
                      \u{03BF}\u{03C3}.Выполнить();\n\
                      КонецПроцедуры\n\
                      Процедура Настроить()\n\
                      \u{039F}\u{03A3}.УстановитьПараметр(\"Дата\", 1);\n\
                      КонецПроцедуры\n";
        assert!(check(source).is_empty());
    }

    #[test]
    fn dead_method_under_outer_preproc_is_ignored() {
        let source = "#Если ВебКлиент Тогда\n\
                      Процедура Тест()\n\
                      З = Новый Запрос(\"ВЫБРАТЬ 1 КАК Ч\");\n\
                      З.Текст = \"ВЫБРАТЬ &Дата КАК Дата\";\n\
                      З.Выполнить();\n\
                      КонецПроцедуры\n\
                      #КонецЕсли\n";
        let mut builder = test_fixture::CfeFixtureBuilder::new("");
        builder.add_base_module("Caller", source);
        let diags = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            source,
            builder.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |_| {},
            |_, ctx| crate::diagnostics(ctx),
        );
        let count = diags.iter().filter(|d| d.code == DiagnosticCode::QueryParameterNotSet).count();
        assert_eq!(count, 0, "dead method must stay silent: {diags:?}");

        let mobile_excluded = "#Если Не МобильноеПриложениеСервер Тогда\n\
                               Процедура Тест()\n\
                               Перем З;\n\
                               З = Новый Запрос(\"ВЫБРАТЬ &Дата КАК Дата\");\n\
                               #Если МобильноеПриложениеСервер Тогда\n\
                               З.Выполнить();\n\
                               #КонецЕсли\n\
                               КонецПроцедуры\n\
                               #КонецЕсли\n";
        let mut mobile_builder = test_fixture::CfeFixtureBuilder::new("");
        mobile_builder.add_base_module("Caller", mobile_excluded);
        let mobile_diags = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            mobile_excluded,
            mobile_builder.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |_| {},
            |_, ctx| crate::diagnostics(ctx),
        );
        let mobile_count =
            mobile_diags.iter().filter(|d| d.code == DiagnosticCode::QueryParameterNotSet).count();
        assert_eq!(mobile_count, 0, "mobile-excluded execute must stay silent: {mobile_diags:?}");

        let mobile_only_excluded = "#Если МобильноеПриложениеСервер Тогда\n\
                                    Процедура Тест()\n\
                                    Перем З;\n\
                                    З = Новый Запрос(\"ВЫБРАТЬ &Дата КАК Дата\");\n\
                                    #Если Не МобильноеПриложениеСервер Тогда\n\
                                    З.Выполнить();\n\
                                    #КонецЕсли\n\
                                    КонецПроцедуры\n\
                                    #КонецЕсли\n";
        let mut mobile_only_builder = test_fixture::CfeFixtureBuilder::new("");
        mobile_only_builder.add_base_module("Caller", mobile_only_excluded);
        let mobile_only_diags = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            mobile_only_excluded,
            mobile_only_builder.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |_| {},
            |_, ctx| crate::diagnostics(ctx),
        );
        let mobile_only_count = mobile_only_diags
            .iter()
            .filter(|d| d.code == DiagnosticCode::QueryParameterNotSet)
            .count();
        assert_eq!(
            mobile_only_count, 0,
            "mobile-only owner with negated execute must stay silent: {mobile_only_diags:?}"
        );

        let (_, merged) = check_paired_object_extension(
            "#Если МобильноеПриложениеСервер Тогда\n\
             Процедура Провести() Экспорт\n\
             КонецПроцедуры\n\
             #КонецЕсли\n",
            "&Вместо(\"Провести\")\n\
             Процедура Расш_Провести()\n\
             Перем З;\n\
             З = Новый Запрос(\"ВЫБРАТЬ &Дата КАК Дата\");\n\
             #Если Не МобильноеПриложениеСервер Тогда\n\
             З.Выполнить();\n\
             #КонецЕсли\n\
             КонецПроцедуры\n",
        );
        assert!(merged.is_empty(), "weaving must respect base mobile modes: {merged:?}");
    }

    fn check_paired_object_extension(base_text: &str, ext_text: &str) -> (Findings, Findings) {
        const CALLER: &str = "Documents/Заказ/Ext/ObjectModule.bsl";
        const BASE_DOCUMENT_XML: &str = include_str!(
            "../../../bsl-metadata/fixtures/extension_metadata/base/Documents/Заказ.xml"
        );
        const EXTENSION_DOCUMENT_XML: &str = include_str!(
            "../../../bsl-metadata/fixtures/extension_metadata/extension/Documents/Заказ.xml"
        );
        const BASE_CONFIGURATION: &str = include_str!(
            "../../../bsl-metadata/fixtures/extension_metadata/base/Configuration.xml"
        );
        const EXTENSION_CONFIGURATION: &str = include_str!(
            "../../../bsl-metadata/fixtures/extension_metadata/extension/Configuration.xml"
        );

        let mut builder = test_fixture::CfeFixtureBuilder::new(BASE_CONFIGURATION);
        builder.add_extension("Расш", EXTENSION_CONFIGURATION);
        let mut standalone = Vec::new();
        let merged = crate::test_utils::check_cfe_at_with_db(
            CALLER,
            ext_text,
            builder.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |fixture| {
                let base = fixture.root().join("Documents/Заказ");
                std::fs::create_dir_all(base.join("Ext")).unwrap();
                std::fs::write(fixture.root().join("Documents/Заказ.xml"), BASE_DOCUMENT_XML)
                    .unwrap();
                std::fs::write(base.join("Ext/ObjectModule.bsl"), base_text).unwrap();
                let extension_root = &fixture.extensions()[0].root();
                std::fs::create_dir_all(extension_root.join("Documents")).unwrap();
                std::fs::write(extension_root.join("Documents/Заказ.xml"), EXTENSION_DOCUMENT_XML)
                    .unwrap();
            },
            |db, ctx| {
                assert!(ide_db::weaving_target(db, ctx.file_id).is_some());
                standalone = query_param_findings(ext_text, crate::diagnostics(ctx));
                crate::file_diagnostics(db, ctx.file_id, ctx.config)
            },
        );
        (standalone, query_param_findings(ext_text, merged))
    }

    #[test]
    fn extension_weaving_sees_base_module_variable() {
        let base_text = "Перем З;\n\
                         Процедура Провести() Экспорт\n\
                         КонецПроцедуры\n\
                         Процедура Настроить()\n\
                         З.УстановитьПараметр(\"Дата\", 1);\n\
                         КонецПроцедуры\n";
        let ext_text = "&Вместо(\"Провести\")\n\
                        Процедура Расш_Провести()\n\
                        З = Новый Запрос(\"ВЫБРАТЬ 1 КАК Ч\");\n\
                        З.Текст = \"ВЫБРАТЬ &Дата КАК Дата\";\n\
                        Настроить();\n\
                        З.Выполнить();\n\
                        КонецПроцедуры\n";
        let (standalone, merged) = check_paired_object_extension(base_text, ext_text);
        assert_eq!(standalone, [(4, "&Дата".to_string())]);
        assert!(merged.is_empty(), "base module variable must silence merged: {merged:?}");
    }

    #[test]
    fn extension_weaving_preserves_unspliced_cav_and_skips_dead_methods() {
        let base_text = "Процедура Другая() Экспорт\nКонецПроцедуры\n";
        let ext_text = "&ИзменениеИКонтроль(\"Провести\")\n\
                        Процедура Расш_Провести()\n\
                        Перем З;\n\
                        З = Новый Запрос(\"ВЫБРАТЬ &Дата КАК Дата\");\n\
                        З.Выполнить();\n\
                        КонецПроцедуры\n\
                        #Если Сервер И НЕ Сервер Тогда\n\
                        Процедура Расш_Мертвая()\n\
                        Перем З;\n\
                        З = Новый Запрос(\"ВЫБРАТЬ &Дата КАК Дата\");\n\
                        З.Выполнить();\n\
                        КонецПроцедуры\n\
                        #КонецЕсли\n";
        let (standalone, merged) = check_paired_object_extension(base_text, ext_text);
        assert_eq!(standalone, [(4, "&Дата".to_string())]);
        assert_eq!(merged, [(4, "&Дата".to_string())]);
    }
}
