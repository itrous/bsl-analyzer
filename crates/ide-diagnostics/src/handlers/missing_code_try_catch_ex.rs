use crate::define_metadata;
use crate::metadata::*;
use crate::{BodyContext, Diagnostic, DiagnosticCode};
use hir::catch_class::{classify_catches_in_body, CatchBodyClass, CatchModuleContext};
use hir::BodySourceMap;
use hir::LocalRange;
use hir::{ProjectCatchLog, Stmt, StmtId};
use syntax::{NodeOrToken, SyntaxKind};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::All,
    modules: &[],
    minutes_to_fix: 15,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Badpractice],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "warning",
    clean_code_attribute: CleanCodeAttribute::Intentional,
    parameters: &[
        RuleParameter::boolean("commentAsCode"),
    ],
};

pub fn check_body(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    let code = DiagnosticCode::MissingCodeTryCatchEx;

    if ctx.is_disabled_with_metadata(code) {
        return;
    }

    let comment_as_code = ctx
        .config
        .get_bool(DiagnosticCode::MissingCodeTryCatchEx, "commentAsCode")
        .unwrap_or(false);

    let body = ctx.body();
    let source_map = ctx.source_map();
    let try_stmts: Vec<(StmtId, &[hir::StmtIdx])> = body
        .stmts_iter()
        .filter_map(|(id, stmt)| match stmt {
            Stmt::Try { except, .. } => Some((id, except.as_ref())),
            _ => None,
        })
        .collect();
    if try_stmts.is_empty() {
        return;
    }
    let mut catches = classify_catches_in_body(body, &try_stmts, || {
        Some(CatchModuleContext {
            interface: ctx.module_interface(),
            method: ctx.decl(),
            metadata: Some(ctx.module_metadata()),
        })
    });
    catches.sort_by_key(|(id, _)| source_map.stmt_range(*id).map(|range| range.in_root().start()));
    let observable = if catches
        .iter()
        .any(|(_, class)| matches!(class, CatchBodyClass::Silent | CatchBodyClass::RollbackOnly))
    {
        hir::dataflow::catch_outcome::observable_catch_results(
            body,
            ctx.cfg(),
            ctx.platform_call_effects(),
        )
    } else {
        Default::default()
    };
    let mut candidate_catches = Vec::new();
    for (stmt_id, class) in catches {
        let should_emit = match class {
            CatchBodyClass::Empty => {
                !(comment_as_code && except_clause_has_comments(stmt_id, source_map, ctx))
            }
            CatchBodyClass::Silent | CatchBodyClass::RollbackOnly => !observable.contains(&stmt_id),
            CatchBodyClass::RaisesOnly | CatchBodyClass::LogsOnly | CatchBodyClass::Mixed => false,
        };
        if should_emit {
            candidate_catches.push((stmt_id, class));
        }
    }
    if candidate_catches.is_empty() {
        return;
    }
    let project_log_stmts: Vec<StmtId> = candidate_catches
        .iter()
        .filter_map(|&(stmt_id, class)| {
            matches!(class, CatchBodyClass::Silent | CatchBodyClass::RollbackOnly)
                .then_some(stmt_id)
        })
        .collect();
    let project_logs = if project_log_stmts.is_empty() {
        Default::default()
    } else {
        ctx.catch_handlers_project_log(&project_log_stmts)
    };
    for (stmt_id, class) in candidate_catches {
        let unknown = match project_logs.get(&stmt_id) {
            Some(ProjectCatchLog::Written) => continue,
            Some(ProjectCatchLog::Unknown(name)) => Some(name.clone()),
            Some(ProjectCatchLog::Absent) | None => None,
        };
        emit_at_except_keyword(stmt_id, source_map, code, ctx, acc, class, unknown);
    }
}

fn except_clause_has_comments(
    stmt_id: StmtId,
    source_map: &BodySourceMap,
    ctx: &BodyContext,
) -> bool {
    let Some(stmt_range) = source_map.stmt_range(stmt_id) else { return false };
    let Some(try_node) = ctx
        .root()
        .descendants()
        .find(|n| n.kind() == SyntaxKind::TRY_STMT && n.text_range() == stmt_range.in_root())
    else {
        return false;
    };
    // Область блока задаётся ключевыми словами, а не узлом клаузы: тривия
    // принадлежит общему предку соседних значимых токенов, поэтому
    // комментарий пустого блока лежит уже не внутри `EXCEPT_CLAUSE`, а рядом
    // с ней. Вложенная `Попытка` границу не сдвигает — её `КонецПопытки`
    // лежит внутри своего узла и прямым ребёнком этого не является.
    try_node
        .children_with_tokens()
        .skip_while(|el| el.kind() != SyntaxKind::KW_EXCEPT)
        .take_while(|el| el.kind() != SyntaxKind::KW_END_TRY)
        .any(|el| match el {
            NodeOrToken::Token(token) => token.kind() == SyntaxKind::COMMENT,
            NodeOrToken::Node(node) => node
                .descendants_with_tokens()
                .filter_map(|el| el.into_token())
                .any(|token| token.kind() == SyntaxKind::COMMENT),
        })
}

fn emit_at_except_keyword(
    stmt_id: StmtId,
    source_map: &BodySourceMap,
    code: DiagnosticCode,
    ctx: &BodyContext,
    diagnostics: &mut Vec<Diagnostic<LocalRange>>,
    class: CatchBodyClass,
    unknown_call: Option<String>,
) {
    let message = match (class, unknown_call) {
        (CatchBodyClass::Silent, Some(name)) => format!(
            "Журналирование ошибки не подтверждено: что делает `{name}`, определить не удалось. \
             Добавьте `ВызватьИсключение` или вызов журналирования"
        ),
        (CatchBodyClass::RollbackOnly, Some(name)) => format!(
            "Журналирование ошибки не подтверждено: блок откатывает транзакцию, но что делает `{name}`, определить не удалось. \
             Добавьте логирование или `ВызватьИсключение`"
        ),
        (CatchBodyClass::Silent, None) => "Блок исключения молча подавляет ошибку: добавьте \
             `ВызватьИсключение` или вызов журналирования"
            .to_string(),
        (CatchBodyClass::RollbackOnly, None) => "Блок исключения только откатывает транзакцию, \
             но не фиксирует ошибку: добавьте логирование или `ВызватьИсключение`"
            .to_string(),
        _ => "Отсутствует код в блоке исключения".to_string(),
    };

    let range = source_map
        .stmt_range(stmt_id)
        .and_then(|stmt_range| {
            let try_node = ctx.root().descendants().find(|n| {
                n.kind() == SyntaxKind::TRY_STMT && n.text_range() == stmt_range.in_root()
            })?;
            try_node
                .children_with_tokens()
                .filter_map(|el| el.into_token())
                .find(|tok| tok.kind() == SyntaxKind::KW_EXCEPT)
                .map(|tok| ctx.token_range(&tok))
        })
        .or_else(|| source_map.stmt_range(stmt_id));

    if let Some(range) = range {
        diagnostics.push(Diagnostic {
            code,
            message,
            severity: ctx.severity(code),
            range,
            tags: ctx.tags(code),
            fixes: vec![],
        });
    }
}

#[cfg(test)]
mod tests {
    use super::check_body;
    use crate::test_utils::{
        check_body_diagnostic, check_body_diagnostic_with_config, check_diagnostics_snapshot_for,
        format_diags,
    };
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use expect_test::expect;

    fn check(code: &str, expected: expect_test::Expect) {
        check_diagnostics_snapshot_for(code, DiagnosticCode::MissingCodeTryCatchEx, expected);
    }

    fn configured_diagnostics(code: &str) -> Vec<crate::Diagnostic> {
        crate::test_utils::check_with_cfe(code, test_fixture::CfeFixtureBuilder::new("").build())
            .into_iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::MissingCodeTryCatchEx)
            .collect()
    }

    #[test]
    fn catch_returns_require_proven_exception_or_observable_state() {
        for (caught, expected) in [
            ("Return;", 1),
            ("Return Undefined;", 1),
            ("Return False;", 1),
            ("Return 0;", 1),
            ("Return \"failed\";", 1),
            ("Return Other;", 1),
            ("Failure = Undefined;\nReturn Failure;", 1),
            ("Failure = False;\nReturn Failure;", 1),
            ("Failure = Other;\nReturn Failure;", 1),
            ("Return ErrorDescription();", 0),
            ("Возврат ОписаниеОшибки();", 0),
            ("Return ErrorInfo();", 0),
            ("Возврат ИнформацияОбОшибке();", 0),
            ("Return ErrorInfo().Description;", 0),
            ("Failure = ErrorDescription();\nReturn Failure;", 0),
            ("Result.Failure = ErrorDescription();\nReturn Result;", 0),
            ("Result.Failure = ErrorDescription();\nResult.Other = 1;\nReturn Result;", 0),
            ("Result.Failure = ErrorDescription();\nReturn Other;", 0),
            ("Result.Failure = ErrorDescription();\nResult.Failure = False;\nReturn Result;", 1),
            ("Failure = ErrorDescription();\nFailure = Undefined;\nReturn Failure;", 1),
            ("Count = Count + 1;\nReturn Undefined;", 0),
            ("Count = Count * 2;\nReturn Undefined;", 0),
            ("Count = Count / 2;\nReturn Undefined;", 0),
            ("Count = -Count;\nReturn Undefined;", 0),
            ("Count = 1 - Count;\nReturn Undefined;", 0),
            ("Count = Count - Other;\nReturn Undefined;", 0),
            ("Count = Count * 1;\nReturn Count;", 1),
            ("Count = Count / 1;\nReturn Count;", 1),
            ("Count = +Count;\nReturn Count;", 1),
            ("Count = Count + 1;\nReturn Other;", 0),
            ("Count = 1;\nReturn Undefined;", 1),
            ("Count = Count + 0;\nReturn Count;", 1),
            ("Count = Count + 1;\nCount = 0;\nReturn Count;", 1),
        ] {
            let code = format!(
                "Function Test(Val Other, Result, Count)\nTry\nWork();\nExcept\n{caught}\nEndTry;\nEndFunction"
            );
            let diagnostics = configured_diagnostics(&code);
            assert_eq!(diagnostics.len(), expected, "{code}\n{diagnostics:#?}");
        }
    }

    #[test]
    fn exception_sources_are_bound_to_the_current_handler() {
        let code = include_str!("fixtures/catch_return_provenance.bsl");
        let diagnostics = configured_diagnostics(code);
        let lines: Vec<_> = diagnostics
            .iter()
            .map(|diagnostic| code[..u32::from(diagnostic.range.start()) as usize].lines().count())
            .collect();
        assert_eq!(lines, [4, 20], "{diagnostics:#?}");
    }

    #[test]
    fn wrapping_an_inner_exception_does_not_expose_the_outer_exception() {
        let code = r#"Function Test()
    Try
        Work();
    Except
        Try
            Work();
        Except
            Return New Structure("Failure", ErrorDescription());
        EndTry;
    EndTry;
EndFunction"#;
        let diagnostics = configured_diagnostics(code);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    }

    #[test]
    fn shadowed_exception_sources_do_not_prove_a_return() {
        for source in ["ErrorDescription", "ОписаниеОшибки", "ErrorInfo", "ИнформацияОбОшибке"]
        {
            let code = format!(
                "Function {source}()\nReturn Undefined;\nEndFunction\nFunction Test()\nTry\nWork();\nExcept\nReturn {source}();\nEndTry;\nEndFunction"
            );
            let diagnostics = configured_diagnostics(&code);
            assert_eq!(diagnostics.len(), 1, "{code}\n{diagnostics:#?}");
        }
    }

    #[test]
    fn observable_exception_results_do_not_emit() {
        let code = include_str!("fixtures/observable_catch_results.bsl");
        let diagnostics = configured_diagnostics(code);
        assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    }

    #[test]
    fn unindexed_platform_calls_do_not_prove_exception_observation() {
        let code = include_str!("fixtures/observable_catch_results.bsl");
        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(diagnostics.len(), 3, "{diagnostics:#?}");
    }

    #[test]
    fn unobserved_exception_results_still_emit() {
        let code = include_str!("fixtures/unobserved_catch_results.bsl");
        assert_eq!(configured_diagnostics(code).len(), 3);
    }

    #[test]
    fn discarded_exception_results_still_emit() {
        let code = include_str!("fixtures/discarded_catch_results.bsl");
        let diagnostics = configured_diagnostics(code);
        assert_eq!(diagnostics.len(), 10, "{diagnostics:#?}");
    }

    #[test]
    fn shadowed_formatters_do_not_prove_exception_observation() {
        let code = include_str!("fixtures/shadowed_catch_formatters.bsl");
        let diagnostics = configured_diagnostics(code);
        assert_eq!(diagnostics.len(), 2, "{diagnostics:#?}");
    }

    #[test]
    fn platform_error_formatters_preserve_exception_sources() {
        for (manager, method, source) in [
            ("ОбработкаОшибок.", "КраткоеПредставлениеОшибки", "ИнформацияОбОшибке"),
            ("ОбработкаОшибок.", "ПодробноеПредставлениеОшибки", "ИнформацияОбОшибке"),
            ("ErrorProcessing.", "BriefErrorDescription", "ErrorInfo"),
            ("ErrorProcessing.", "DetailErrorDescription", "ErrorInfo"),
            ("", "КраткоеПредставлениеОшибки", "ИнформацияОбОшибке"),
            ("", "ПодробноеПредставлениеОшибки", "ИнформацияОбОшибке"),
            ("", "BriefErrorDescription", "ErrorInfo"),
            ("", "DetailErrorDescription", "ErrorInfo"),
        ] {
            for caught in [
                format!("Return {manager}{method}({source}());"),
                format!("Failure = {source}();\nReturn {manager}{method}(Failure);"),
                format!("Failure = {manager}{method}({source}());\nReturn Failure;"),
            ] {
                let code = format!(
                    "Function Test()\nTry\nWork();\nExcept\n{caught}\nEndTry;\nEndFunction"
                );
                let diagnostics = configured_diagnostics(&code);
                assert!(diagnostics.is_empty(), "{code}\n{diagnostics:#?}");
            }
        }
    }

    #[test]
    fn platform_error_formatters_require_unshadowed_globals() {
        for name in [
            "КраткоеПредставлениеОшибки",
            "ПодробноеПредставлениеОшибки",
            "BriefErrorDescription",
            "DetailErrorDescription",
        ] {
            let code = format!(
                "Function {name}(Info)\nReturn Undefined;\nEndFunction\nFunction Test()\nTry\nWork();\nExcept\nReturn {name}(ErrorInfo());\nEndTry;\nEndFunction"
            );
            let diagnostics = configured_diagnostics(&code);
            assert_eq!(diagnostics.len(), 1, "{code}\n{diagnostics:#?}");
        }
    }

    #[test]
    fn platform_error_formatters_require_a_proven_receiver() {
        for (manager, method) in [
            ("ОбработкаОшибок", "КраткоеПредставлениеОшибки"),
            ("ErrorProcessing", "BriefErrorDescription"),
        ] {
            for (parameter, setup) in
                [(manager, "".to_owned()), ("", format!("{manager} = New Structure;"))]
            {
                let code = format!(
                    "Function Test({parameter})\n{setup}\nTry\nWork();\nExcept\nReturn {manager}.{method}(ErrorInfo());\nEndTry;\nEndFunction"
                );
                let diagnostics = configured_diagnostics(&code);
                assert_eq!(diagnostics.len(), 1, "{code}\n{diagnostics:#?}");
            }

            let code = format!(
                "Function Test()\nTry\nWork();\nExcept\nReturn {manager}.{method}(ErrorInfo());\nEndTry;\nEndFunction"
            );
            let mut fixture = test_fixture::CfeFixtureBuilder::new("");
            fixture.add_base_module(
                manager,
                &format!("Function {method}(Info) Export\nReturn Undefined;\nEndFunction"),
            );
            let diagnostics = crate::test_utils::check_with_cfe(&code, fixture.build());
            let count = diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == DiagnosticCode::MissingCodeTryCatchEx)
                .count();
            assert_eq!(count, 1, "{code}\n{diagnostics:#?}");
        }
    }

    #[test]
    fn platform_calls_propagate_only_the_value_positions() {
        for (setup, caught, after, expected) in [
            ("", "Failure = ErrorDescription();", "Return XMLString(String(Failure));", 0),
            ("", "Ошибка = ОписаниеОшибки();", "Возврат XMLСтрока(Строка(Ошибка));", 0),
            (
                "",
                "Failure = ErrorDescription();",
                "Return New Structure(\"One,Two\", \"constant\", Failure);",
                0,
            ),
            ("", "Failure = New FixedArray(New Array);", "Return New Array(Failure);", 0),
            ("", "Size = 1;", "Return New Array(Size);", 1),
            ("", "Failure = \"Key\";", "Return New Structure(Failure, \"constant\");", 1),
            (
                "Values = New Array;",
                "Failure = ErrorDescription();",
                "Values.Insert(0, Failure);\nReturn StrConcat(Values, \",\");",
                0,
            ),
            (
                "Values = New Array;",
                "Position = 0;",
                "Values.Insert(Position, \"constant\");\nReturn Values.Count();",
                1,
            ),
            ("Values = New Array;", "Values.Add();", "Return Values.Count();", 0),
            (
                "Values = New Array;",
                "Values.Add(ErrorDescription());",
                "Values.Clear();\nReturn Values.Count();",
                1,
            ),
            ("", "Failure = ErrorDescription();", "Values.Add(Failure);\nReturn Values;", 1),
            (
                "If Flag Then\nValues = New Structure;\nElse\nValues = New Array;\nEndIf;",
                "Failure = ErrorDescription();",
                "Values.Add(Failure);\nReturn Values;",
                1,
            ),
        ] {
            let code = format!(
                "Function Test(Values, Flag)\n{setup}\nTry\n Work();\nExcept\n{caught}\nEndTry;\n{after}\nEndFunction"
            );
            let diagnostics = configured_diagnostics(&code);
            assert_eq!(diagnostics.len(), expected, "{code}\n{diagnostics:#?}");
        }
    }

    #[test]
    fn a_counter_transferred_through_an_array_remains_observable() {
        let code = r#"Function Test()
    Values = New Array;
    Count = 0;
    Try
        Work();
    Except
        Count = Count + 1;
    EndTry;
    Values.Add(Count);
    Return Values.Count();
EndFunction"#;
        let diagnostics = configured_diagnostics(code);
        assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    }

    #[test]
    fn array_calls_preserve_the_failure_variable() {
        for (call, result, expected) in [
            ("Values.Add(Failure)", "Failure", 0),
            ("Values.Insert(Index, Failure)", "Failure", 0),
            ("Values.Insert(Index, Failure)", "Index", 1),
            ("UnknownValues.Add(Failure)", "Failure", 1),
            ("Add(Failure)", "Failure", 1),
        ] {
            let code = format!(
                r#"Procedure Add(Failure)
    Failure = "";
EndProcedure

Function Test(UnknownValues)
    Values = New Array;
    Try
        Work();
    Except
        Failure = ErrorDescription();
        Index = 0;
    EndTry;
    {call};
    Return {result};
EndFunction"#
            );
            let diagnostics = configured_diagnostics(&code);
            assert_eq!(diagnostics.len(), expected, "{call}\n{diagnostics:#?}");
        }
    }

    #[test]
    fn known_array_calls_preserve_the_type_of_collection_arguments() {
        for (setup, earlier_call, expected) in [
            ("Holder = New Array;", "Holder.Add(Values);", 0),
            (
                "Holder = New Array;\nOuter = New Array;",
                "Outer.Add(Holder);\nHolder.Insert(0, Values);",
                0,
            ),
            ("", "Holder.Add(Values);", 1),
            (
                "If Flag Then\nHolder = Unknown;\nElse\nHolder = New Array;\nEndIf;",
                "Holder.Add(Values);",
                1,
            ),
            (
                "Holder = New Array;",
                "While Flag Do\nHolder.Add(Values);\nValues.Add(Holder);\nHolder = Unknown;\nEndDo;",
                1,
            ),
            ("", "Change(Values);", 1),
        ] {
            let code = format!(
                r#"Procedure Change(Values)
    Values = Undefined;
EndProcedure

Function Test(Holder, Unknown, Flag)
    Values = New Array;
    {setup}
    {earlier_call}
    Try
        Work();
    Except
        Values.Add(ErrorDescription());
    EndTry;
    Return Values.Count();
EndFunction"#
            );
            let diagnostics = configured_diagnostics(&code);
            assert_eq!(diagnostics.len(), expected, "{setup}\n{earlier_call}\n{diagnostics:#?}");
        }
    }

    /// What the rule says of `call` in a handler of a module that sees the common `modules`.
    fn message_for(call: &str, own: &str, modules: &[(&str, &str)]) -> Option<String> {
        let code = format!(
            "Процедура Выполнить() Экспорт\nПопытка\nДействие();\nИсключение\n{call};\nКонецПопытки;\nКонецПроцедуры\n{own}"
        );
        let mut fixture = test_fixture::CfeFixtureBuilder::new("");
        for (name, text) in modules {
            fixture.add_base_module(name, text);
        }
        let mut found: Vec<_> = crate::test_utils::check_with_cfe(&code, fixture.build())
            .into_iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::MissingCodeTryCatchEx)
            .collect();
        assert!(found.len() <= 1, "{code}\n{found:#?}");
        found.pop().map(|diagnostic| diagnostic.message)
    }

    const WRITES: &str = "ЗаписьЖурналаРегистрации(\"Проект\", , , , Текст)";

    #[test]
    fn a_project_procedure_that_writes_to_the_event_log_is_logging() {
        for body in [
            format!("{WRITES};"),
            "ЖурналРегистрацииКлиент.ДобавитьСообщениеДляЖурналаРегистрации(\"Проект\", \"Ошибка\", Текст);"
                .to_owned(),
            format!("Если Текст <> \"\" Тогда\n{WRITES};\nКонецЕсли;"),
            format!("Попытка\n{WRITES};\nИсключение\nВызватьИсключение;\nКонецПопытки;"),
        ] {
            let own = format!("Процедура Учесть(Текст)\n{body}\nКонецПроцедуры\n");
            assert_eq!(message_for("Учесть(\"сбой\")", &own, &[]), None, "{own}");

            let common = format!("Процедура Учесть(Текст) Экспорт\n{body}\nКонецПроцедуры\n");
            let modules = [("Учет", common.as_str())];
            assert_eq!(message_for("Учет.Учесть(\"сбой\")", "", &modules), None, "{common}");
        }
    }

    #[test]
    fn a_chain_of_project_procedures_is_followed() {
        let last = format!("Процедура Записать(Текст) Экспорт\n{WRITES};\nКонецПроцедуры\n");
        let first = "Процедура Учесть(Текст) Экспорт\nУчесть(Текст);\nСлужебный.Записать(Текст);\nКонецПроцедуры\n";
        let modules = [("Учет", first), ("Служебный", last.as_str())];
        assert_eq!(message_for("Учет.Учесть(\"сбой\")", "", &modules), None);
    }

    #[test]
    fn a_project_procedure_without_a_log_of_its_own_stays_silent() {
        for own in [
            "Процедура Учесть(Текст)\nСбои = Текст;\nКонецПроцедуры\n".to_owned(),
            "Процедура Учесть(Текст)\nУчесть(Текст);\nКонецПроцедуры\n".to_owned(),
            // It logs its own failure, not the one it was called for.
            format!(
                "Процедура Учесть(Текст)\nПопытка\nСбои = Текст;\nИсключение\n{WRITES};\nКонецПопытки;\nКонецПроцедуры\n"
            ),
            // The project's own procedure took the platform name.
            format!(
                "Процедура Учесть(Текст)\n{WRITES};\nКонецПроцедуры\nПроцедура ЗаписьЖурналаРегистрации(А, Б, В, Г, Д)\nКонецПроцедуры\n"
            ),
        ] {
            let message = message_for("Учесть(\"сбой\")", &own, &[]).expect(&own);
            assert!(message.contains("молча"), "{own}\n{message}");
        }
    }

    #[test]
    fn an_unknown_procedure_is_named_as_unproven() {
        let modules = [("Учет", "Процедура Прочее() Экспорт\nКонецПроцедуры\n")];
        for (call, name) in
            [("Учесть(\"сбой\")", "`Учесть`"), ("Учет.Учесть(\"сбой\")", "`Учет.Учесть`")]
        {
            let message = message_for(call, "", &modules).expect(call);
            assert!(message.contains("не подтверждено"), "{message}");
            assert!(message.contains(name), "{message}");
        }
        let message = message_for("ОчиститьСообщения()", "", &modules).expect("no logging");
        assert!(message.contains("молча"), "{message}");
    }

    #[test]
    fn dead_rejected_shadowed_and_cross_language_log_writes_do_not_silence() {
        let dead_preproc = format!(
            "Процедура Учесть(Текст)\n#Если Сервер И Не Сервер Тогда\n{WRITES};\n#КонецЕсли\nКонецПроцедуры\n"
        );
        let msg = message_for("Учесть(\"сбой\")", &dead_preproc, &[]).expect("dead preproc");
        assert!(msg.contains("молча"), "{msg}");

        let after_return =
            format!("Процедура Учесть(Текст)\nВозврат;\n{WRITES};\nКонецПроцедуры\n");
        let msg = message_for("Учесть(\"сбой\")", &after_return, &[]).expect("after return");
        assert!(msg.contains("молча"), "{msg}");

        let valid_wrapper = format!("Процедура Учесть(Текст)\n{WRITES};\nКонецПроцедуры\n");
        let msg = message_for("Учесть(\"сбой\", 2)", &valid_wrapper, &[])
            .expect("rejected arity must not count as logging");
        assert!(msg.contains("молча"), "{msg}");

        let shadowed_lib = "Перем ЖурналРегистрацииКлиент;\n\
            Процедура Учесть(Текст)\n\
            ЖурналРегистрацииКлиент.ДобавитьСообщениеДляЖурналаРегистрации(\"Проект\", \"Ошибка\", Текст);\n\
            КонецПроцедуры\n";
        let msg = message_for("Учесть(\"сбой\")", shadowed_lib, &[]).expect("shadowed library");
        assert!(msg.contains("молча"), "{msg}");

        let cross_lang = "Процедура Учесть(Текст)\n\
            EventLog.ДобавитьСообщениеДляЖурналаРегистрации(\"Проект\", \"Ошибка\", Текст);\n\
            КонецПроцедуры\n";
        let msg = message_for("Учесть(\"сбой\")", cross_lang, &[]).expect("cross-language");
        assert!(msg.contains("молча"), "{msg}");
    }

    #[test]
    fn rollback_handler_and_nested_wrapper_preserve_unknown_procedure_name() {
        let rollback = message_for("ОтменитьТранзакцию();\nУчесть(\"сбой\")", "", &[])
            .expect("rollback with unknown call");
        assert!(rollback.contains("не подтверждено"), "{rollback}");
        assert!(rollback.contains("`Учесть`"), "{rollback}");

        let chained = "Процедура Учесть(Текст)\nПередатьСбой(Текст);\nКонецПроцедуры\n";
        let nested = message_for("Учесть(\"сбой\")", chained, &[])
            .expect("wrapper calling unknown procedure");
        assert!(nested.contains("не подтверждено"), "{nested}");
        assert!(nested.contains("`ПередатьСбой`"), "{nested}");
    }

    #[test]
    fn mutual_recursion_with_logging_peer_does_not_poison_cache() {
        let own = format!(
            "Процедура Альфа(Текст)\nБета(Текст);\n{WRITES};\nКонецПроцедуры\n\
             Процедура Бета(Текст)\nАльфа(Текст);\nКонецПроцедуры\n"
        );
        assert_eq!(message_for("Альфа(\"сбой\");\nБета(\"сбой\")", &own, &[]), None);
        assert_eq!(message_for("Бета(\"сбой\")", &own, &[]), None);
    }

    #[test]
    fn write_reachable_only_through_dead_preproc_branch_is_not_logging() {
        let own = format!(
            "Процедура Учесть(Текст)\n\
             #Если Сервер И Не Сервер Тогда\n\
             Х = 1;\n\
             #Иначе\n\
             Возврат;\n\
             #КонецЕсли\n\
             {WRITES};\n\
             КонецПроцедуры\n"
        );
        let msg = message_for("Учесть(\"сбой\")", &own, &[])
            .expect("write after return in the only live preproc branch must not prove logging");
        assert!(msg.contains("молча подавляет"), "{msg}");
    }

    #[test]
    fn non_export_qualified_method_is_not_counted_as_logging() {
        let module = format!("Процедура Учесть(Текст)\n{WRITES};\nКонецПроцедуры\n");
        let foreign = message_for("Учет.Учесть(\"сбой\")", "", &[("Учет", module.as_str())])
            .expect("non-export common-module call cannot execute");
        assert!(foreign.contains("молча подавляет"), "{foreign}");

        let form_src = format!(
            "&НаКлиенте\nПроцедура Выполнить()\nПопытка\nДействие();\nИсключение\n\
             ЭтотОбъект.Учесть(\"сбой\");\nКонецПопытки;\nКонецПроцедуры\n\
             &НаКлиенте\nПроцедура Учесть(Текст)\n{WRITES};\nКонецПроцедуры\n"
        );
        let form_diags = crate::test_utils::check_cfe_at_with_unreadable(
            "Documents/Док/Forms/ФормаДокумента/Ext/Form/Module.bsl",
            &form_src,
            test_fixture::CfeFixtureBuilder::new("").build(),
            &[],
            crate::diagnostics,
        );
        let form_msgs: Vec<_> = form_diags
            .iter()
            .filter(|d| d.code == DiagnosticCode::MissingCodeTryCatchEx)
            .map(|d| d.message.as_str())
            .collect();
        assert_eq!(
            form_msgs.len(),
            1,
            "non-export FormModule ThisObject call must emit: {form_msgs:?}"
        );
        assert!(form_msgs[0].contains("молча подавляет"), "{form_msgs:?}");
    }

    #[test]
    fn multiple_handlers_in_one_body_share_project_log_proof() {
        let code = format!(
            "Процедура Выполнить() Экспорт\n{}КонецПроцедуры\nПроцедура Учесть(Текст)\n{WRITES};\nКонецПроцедуры\n",
            "Попытка\nДействие();\nИсключение\nУчесть(\"сбой\");\nКонецПопытки;\n".repeat(8)
        );
        assert!(configured_diagnostics(&code).is_empty());
    }

    #[test]
    fn closed_recursive_subgraph_is_memoized_and_preserves_budget() {
        let mut prefix = String::new();
        for i in 0..6 {
            let j = i + 1;
            prefix.push_str(&format!("Процедура Шаг{i}()\nШаг{j}();\nШаг{j}();\nКонецПроцедуры\n"));
        }

        let self_recursive = format!(
            "{prefix}Процедура Шаг6(Флаг = Истина)\nЕсли Флаг Тогда\nШаг6(Ложь);\nКонецЕсли;\nКонецПроцедуры\n\
             Процедура Учесть(Текст)\n{WRITES};\nКонецПроцедуры\n"
        );
        assert_eq!(message_for("Шаг0();\nУчесть(\"сбой\")", &self_recursive, &[]), None);

        let mutual_recursive = format!(
            "{prefix}Процедура Шаг6()\nЕсли Год(ТекущаяДата()) < 2000 Тогда\nШаг0();\nКонецЕсли;\nКонецПроцедуры\n\
             Процедура Учесть(Текст)\n{WRITES};\nКонецПроцедуры\n"
        );
        assert_eq!(message_for("Шаг0();\nУчесть(\"сбой\")", &mutual_recursive, &[]), None);
    }

    #[test]
    fn incompatible_caller_and_callee_compilations_do_not_merge() {
        let src = format!(
            "Процедура Проверить()\nПопытка\nХ = 1 / 0;\nИсключение\n\
             #Если ВнешнееСоединение Тогда\nУчесть(\"сбой\");\n#КонецЕсли\n\
             КонецПопытки;\nКонецПроцедуры\n\
             Процедура Учесть(Текст)\n#Если ВнешнееСоединение Тогда\nВозврат;\n#КонецЕсли\n\
             {WRITES};\nКонецПроцедуры\n"
        );
        let ds = crate::test_utils::check_cfe_at_with_unreadable(
            "Ext/SessionModule.bsl",
            &src,
            test_fixture::CfeFixtureBuilder::new("").build(),
            &[],
            crate::diagnostics,
        );
        let count = ds.iter().filter(|d| d.code == DiagnosticCode::MissingCodeTryCatchEx).count();
        assert_eq!(count, 1, "caller under ExternalConnection must not inherit Server write");
    }

    #[test]
    fn write_after_tautology_preproc_return_in_standalone_file_is_not_logging() {
        let src = format!(
            "Процедура Проверить()\nПопытка\nХ = 1 / 0;\nИсключение\n\
             Учесть(\"сбой\");\nКонецПопытки;\nКонецПроцедуры\n\
             Процедура Учесть(Текст)\n#Если Сервер Или Не Сервер Тогда\nВозврат;\n#КонецЕсли\n\
             {WRITES};\nКонецПроцедуры\n"
        );
        let ds =
            crate::test_utils::check_diagnostics_for(&src, DiagnosticCode::MissingCodeTryCatchEx);
        assert_eq!(
            ds.len(),
            1,
            "tautology preproc return must block following write in standalone file"
        );
    }

    #[test]
    fn raises_only_does_not_emit() {
        let code = r#"Процедура ОтправитьВыгрузку(Файл)
	Попытка
		Транспорт.Передать(Файл);
	Исключение
		ВызватьИсключение;
	КонецПопытки;
КонецПроцедуры
"#;
        check(code, expect![[r#""#]]);
    }

    #[test]
    fn logs_only_does_not_emit() {
        let code = r#"Процедура ОтправитьВыгрузку(Файл)
	Попытка
		Транспорт.Передать(Файл);
	Исключение
		Сообщить(ОписаниеОшибки());
	КонецПопытки;
КонецПроцедуры
"#;
        check(code, expect![[r#""#]]);
    }

    #[test]
    fn test_logs_only_write_log_event_snapshot() {
        let code = r#"Процедура ОтправитьВыгрузку(Файл)
	Попытка
		Транспорт.Передать(Файл);
	Исключение
		ЗаписьЖурналаРегистрации("Выгрузка", УровеньЖурналаРегистрации.Ошибка, , , ОписаниеОшибки());
	КонецПопытки;
КонецПроцедуры
"#;
        check(code, expect![[r#""#]]);
    }

    #[test]
    fn issue_table_logging_calls_do_not_emit_in_either_language() {
        for (try_, except_, end_try) in
            [("Try", "Except", "EndTry"), ("Попытка", "Исключение", "КонецПопытки")]
        {
            for call in [
                "WriteErrorToLog(E, T)",
                "WriteErrorToEventLog(E, T)",
                "LogError(E, T)",
                "EventLogClient.AddMessageForEventLog(E, \"Error\", T)",
                "WriteLogEvent(\"E\", EventLogLevel.Error, , , T)",
                "ЗаписатьОшибкуВЖурнал(E, T)",
                "ЖурналРегистрацииКлиент.ДобавитьСообщениеДляЖурналаРегистрации(E, \"Ошибка\", T)",
            ] {
                let code = format!(
                    "Procedure P(E, T) Export\n\t{try_}\n\t\tA = 1 / 0;\n\t{except_}\n\t\t{call};\n\t{end_try};\nEndProcedure\n"
                );
                check(&code, expect![[r#""#]]);
            }
        }
    }

    #[test]
    fn log_inside_a_word_does_not_hide_the_swallow() {
        for call in ["AddToCatalog(E, T)", "ShowDialog(E, T)"] {
            let code = format!(
                "Procedure P(E, T) Export\n\tTry\n\t\tA = 1 / 0;\n\tExcept\n\t\t{call};\n\tEndTry;\nEndProcedure\n"
            );
            let diagnostics = check_body_diagnostic(&code, check_body);
            assert_eq!(diagnostics.len(), 1, "`{call}` must leave the swallow flagged");
        }
    }

    #[test]
    fn mixed_does_not_emit() {
        let code = r#"Процедура ОтправитьВыгрузку(Файл)
	Попытка
		Транспорт.Передать(Файл);
	Исключение
		Сообщить(ОписаниеОшибки());
		ВызватьИсключение;
	КонецПопытки;
КонецПроцедуры
"#;
        check(code, expect![[r#""#]]);
    }

    #[test]
    fn silent_swallow_emits() {
        let code = r#"Процедура ОтправитьВыгрузку(Файл)
	Попытка
		Транспорт.Передать(Файл);
	Исключение
		Файл.Пометить(Ложь);
	КонецПопытки;
КонецПроцедуры
"#;
        check(
            code,
            expect![[r#"
            MissingCodeTryCatchEx @ 4:2..4:12
              message: Блок исключения молча подавляет ошибку: добавьте `ВызватьИсключение` или вызов журналирования
              severity: Warning"#]],
        );

        let diagnostics = check_body_diagnostic(code, check_body);
        assert!(
            diagnostics[0].message.contains("молча"),
            "Silent message should mention the swallow, got: {}",
            diagnostics[0].message
        );
    }

    #[test]
    fn rollback_only_emits_with_rollback_message() {
        let code = r#"Процедура ЗаписатьОстатки(Набор)
	НачатьТранзакцию();
	Попытка
		Набор.Записать();
		ЗафиксироватьТранзакцию();
	Исключение
		ОтменитьТранзакцию();
	КонецПопытки;
КонецПроцедуры
"#;
        check(
            code,
            expect![[r#"
            MissingCodeTryCatchEx @ 6:2..6:12
              message: Блок исключения только откатывает транзакцию, но не фиксирует ошибку: добавьте логирование или `ВызватьИсключение`
              severity: Warning"#]],
        );

        let diagnostics = check_body_diagnostic(code, check_body);
        assert!(
            diagnostics[0].message.contains("откатывает"),
            "Rollback message should mention rollback, got: {}",
            diagnostics[0].message
        );
    }

    #[test]
    fn rollback_plus_log_does_not_emit() {
        let code = r#"Процедура ЗаписатьОстатки(Набор)
	НачатьТранзакцию();
	Попытка
		Набор.Записать();
		ЗафиксироватьТранзакцию();
	Исключение
		ОтменитьТранзакцию();
		Сообщить(ОписаниеОшибки());
	КонецПопытки;
КонецПроцедуры
"#;
        check(code, expect![[r#""#]]);
    }

    #[test]
    fn empty_and_comment_only_blocks_emit() {
        let code = r#"Процедура ПрочитатьКурсы()
	Попытка
		Курсы = Сервис.Курсы();
	Исключение

	КонецПопытки;
КонецПроцедуры

Функция КурсДоллара()
	Попытка
		Возврат Сервис.Курс("USD");
	Исключение
		// сервис бывает недоступен по ночам
	КонецПопытки;
	Возврат 0;
КонецФункции

Процедура ОбновитьКурсы()
	Попытка
		Сервис.Обновить();
	Исключение
		// сначала пишем причину, затем пробрасываем

		ВызватьИсключение;
	КонецПопытки;
КонецПроцедуры
"#;
        check(
            code,
            expect![[r#"
            MissingCodeTryCatchEx @ 4:2..4:12
              message: Отсутствует код в блоке исключения
              severity: Warning
            MissingCodeTryCatchEx @ 12:2..12:12
              message: Отсутствует код в блоке исключения
              severity: Warning"#]],
        );
    }

    #[test]
    fn test_comment_as_code() {
        let code = r#"Процедура ПрочитатьКурсы()
	Попытка
		Курсы = Сервис.Курсы();
	Исключение

	КонецПопытки;
КонецПроцедуры

Функция КурсДоллара()
	Попытка
		Возврат Сервис.Курс("USD");
	Исключение
		// сервис бывает недоступен по ночам
	КонецПопытки;
	Возврат 0;
КонецФункции
"#;
        let mut config = DiagnosticsConfig::default();
        config.parameters.insert(
            DiagnosticCode::MissingCodeTryCatchEx,
            serde_json::json!({"commentAsCode": true}),
        );

        let diagnostics = check_body_diagnostic_with_config(code, config, check_body);
        expect![[r#"
            MissingCodeTryCatchEx @ 4:2..4:12
              message: Отсутствует код в блоке исключения
              severity: Warning"#]]
        .assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn nested_try_without_reraise_keeps_outer_silent() {
        // A raise inside the nested try would be caught by the nested handler, and that
        // handler is empty: nothing in the outer handler logs or rethrows.
        let code = r#"Процедура ПрочитатьКурсы()
	Попытка
		Курсы = Сервис.Курсы();
	Исключение
		Попытка
			Курсы = Кэш.Курсы();
		Исключение

		КонецПопытки;
	КонецПопытки;
КонецПроцедуры
"#;
        check(
            code,
            expect![[r#"
            MissingCodeTryCatchEx @ 4:2..4:12
              message: Блок исключения молча подавляет ошибку: добавьте `ВызватьИсключение` или вызов журналирования
              severity: Warning
            MissingCodeTryCatchEx @ 7:3..7:13
              message: Отсутствует код в блоке исключения
              severity: Warning"#]],
        );
    }

    #[test]
    fn conditional_reraise_does_not_emit() {
        // Suppressing one known error and rethrowing everything else is a
        // legitimate handler; the Raise lives on a nested path.
        let code = r#"Процедура ПрочитатьКурсы()
	Попытка
		Курсы = Сервис.Курсы();
	Исключение
		Если Не СтрНайти(ОписаниеОшибки(), "таймаут") > 0 Тогда
			ВызватьИсключение;
		КонецЕсли;
	КонецПопытки;
КонецПроцедуры
"#;
        check(code, expect![[r#""#]]);
    }

    #[test]
    fn conditional_swallow_still_emits() {
        let code = r#"Процедура ПрочитатьКурсы()
	Попытка
		Курсы = Сервис.Курсы();
	Исключение
		Если Курсы = Неопределено Тогда
			Курсы = Новый Соответствие;
		КонецЕсли;
	КонецПопытки;
КонецПроцедуры
"#;
        check(
            code,
            expect![[r#"
            MissingCodeTryCatchEx @ 4:2..4:12
              message: Блок исключения молча подавляет ошибку: добавьте `ВызватьИсключение` или вызов журналирования
              severity: Warning"#]],
        );
    }

    #[test]
    fn test_module_level_raises_only_snapshot() {
        let code = r#"Попытка
	ИнициализироватьКурсы();
Исключение
	ВызватьИсключение;
КонецПопытки;
"#;
        check(code, expect![[r#""#]]);
    }

    #[test]
    fn local_event_wrapper_does_not_emit() {
        let code = r#"Процедура РазобратьСписок(Файл)
	Попытка
		Транспорт.Передать(Файл);
	Исключение
		ЗаписатьСобытиеПодсистемы("Список не разобран: " + ПодробноеПредставлениеОшибки(ИнформацияОбОшибке()),
			УровеньЖурналаРегистрации.Ошибка);
		Возврат;
	КонецПопытки;
КонецПроцедуры
"#;
        check(code, expect![[r#""#]]);
    }

    #[test]
    fn message_to_user_requires_exporting_library_module() {
        let code = r#"Процедура Тест()
	М = ОбщегоНазначения.ОбщийМодуль("ОбщегоНазначения");
	Попытка
		Действие();
	Исключение
		ОбщегоНазначения.СообщитьПользователю("сбой");
	КонецПопытки;
	Попытка
		Действие();
	Исключение
		М.СообщитьПользователю("сбой");
	КонецПопытки;
	Попытка
		Действие();
	Исключение
		CommonUseClient.MessageToUser("fail");
	КонецПопытки;
	Попытка
		Действие();
	Исключение
		СообщитьПользователю("сбой");
	КонецПопытки;
	Попытка
		Действие();
	Исключение
		Корзина.СообщитьПользователю("сбой");
	КонецПопытки;
	Попытка
		Действие();
	Исключение
		ОбщегоНазначения.MessageToUser("fail");
	КонецПопытки;
КонецПроцедуры
"#;
        check(
            code,
            expect![[r#"
            MissingCodeTryCatchEx @ 20:2..20:12
              message: Журналирование ошибки не подтверждено: что делает `СообщитьПользователю`, определить не удалось. Добавьте `ВызватьИсключение` или вызов журналирования
              severity: Warning
            MissingCodeTryCatchEx @ 25:2..25:12
              message: Блок исключения молча подавляет ошибку: добавьте `ВызватьИсключение` или вызов журналирования
              severity: Warning
            MissingCodeTryCatchEx @ 30:2..30:12
              message: Блок исключения молча подавляет ошибку: добавьте `ВызватьИсключение` или вызов журналирования
              severity: Warning"#]],
        );
    }

    #[test]
    fn message_to_user_respects_module_vars_and_method_preproc_scope() {
        let code = r#"Var Common;
Procedure FirstTest()
    Try
        Work();
    Except
        Common.CommonModule("Common").MessageToUser("failure");
    EndTry;
EndProcedure
#If Server Then
Procedure SecondTest()
#If ThinClient Then
    CommonUse = ClientHelper;
#EndIf
    Try
        Work();
    Except
        CommonUse.MessageToUser("failure");
    EndTry;
EndProcedure
#EndIf
"#;
        check(
            code,
            expect![[r#"
            MissingCodeTryCatchEx @ 5:5..5:11
              message: Блок исключения молча подавляет ошибку: добавьте `ВызватьИсключение` или вызов журналирования
              severity: Warning"#]],
        );
    }

    #[test]
    fn module_var_bound_to_library_module_is_killed_by_call_in_try() {
        let code = r#"Перем М;
Процедура Помощник()
    М = Новый Структура;
КонецПроцедуры
Процедура Тест()
    М = ОбщегоНазначения.ОбщийМодуль("ОбщегоНазначения");
    Попытка
        Помощник();
        Действие();
    Исключение
        М.СообщитьПользователю(ОписаниеОшибки());
    КонецПопытки;
КонецПроцедуры
"#;
        check(
            code,
            expect![[r#"
            MissingCodeTryCatchEx @ 10:5..10:15
              message: Блок исключения молча подавляет ошибку: добавьте `ВызватьИсключение` или вызов журналирования
              severity: Warning"#]],
        );
    }

    #[test]
    fn standalone_caller_and_thin_client_server_crossing_respect_mobile_modes() {
        let standalone = format!(
            "Процедура Проверить()\n\
             Попытка\n\
             Х = 1 / 0;\n\
             Исключение\n\
             Учесть(\"сбой\");\n\
             КонецПопытки;\n\
             КонецПроцедуры\n\
             Процедура Учесть(Текст)\n\
             #Если Сервер Тогда\n\
             Х = 1;\n\
             #КонецЕсли\n\
             {WRITES};\n\
             КонецПроцедуры"
        );
        assert!(crate::test_utils::check_diagnostics_for(
            &standalone,
            DiagnosticCode::MissingCodeTryCatchEx,
        )
        .is_empty());

        let thin_to_mobile_srv = format!(
            "#Если ТонкийКлиент Тогда\n\
             &НаКлиенте\n\
             Процедура Проверить()\n\
             Попытка\n\
             Х = 1 / 0;\n\
             Исключение\n\
             Учесть(\"сбой\");\n\
             КонецПопытки;\n\
             КонецПроцедуры\n\
             #КонецЕсли\n\
             &НаСервере\n\
             Процедура Учесть(Текст)\n\
             #Если МобильноеПриложениеСервер Тогда\n\
             {WRITES};\n\
             #КонецЕсли\n\
             КонецПроцедуры"
        );
        let ds = crate::test_utils::check_cfe_at_with_unreadable(
            "Documents/Док/Forms/ФормаДокумента/Ext/Form/Module.bsl",
            &thin_to_mobile_srv,
            test_fixture::CfeFixtureBuilder::new("").build(),
            &[],
            crate::diagnostics,
        );
        assert_eq!(
            ds.iter().filter(|d| d.code == DiagnosticCode::MissingCodeTryCatchEx).count(),
            1
        );

        let mobile_only_standalone = format!(
            "#Если МобильноеПриложениеКлиент Тогда\n\
             Процедура Проверить()\n\
             Попытка\n\
             Х = 1 / 0;\n\
             Исключение\n\
             Учесть(\"сбой\");\n\
             КонецПопытки;\n\
             КонецПроцедуры\n\
             #КонецЕсли\n\
             Процедура Учесть(Текст)\n\
             #Если Сервер Тогда\n\
             {WRITES};\n\
             #КонецЕсли\n\
             КонецПроцедуры"
        );
        assert_eq!(
            crate::test_utils::check_diagnostics_for(
                &mobile_only_standalone,
                DiagnosticCode::MissingCodeTryCatchEx,
            )
            .len(),
            1
        );

        let elsif_mobile_client = format!(
            "Процедура Проверить()\n\
             Попытка\n\
             Х = 1 / 0;\n\
             Исключение\n\
             #Если Клиент Тогда\n\
             Учесть(\"сбой\");\n\
             #КонецЕсли\n\
             КонецПопытки;\n\
             КонецПроцедуры\n\
             Процедура Учесть(Текст)\n\
             #Если ТонкийКлиент Или ВебКлиент Или МобильныйКлиент Или ТолстыйКлиентОбычноеПриложение Или ТолстыйКлиентУправляемоеПриложение Тогда\n\
             Возврат;\n\
             #ИначеЕсли Сервер Тогда\n\
             {WRITES};\n\
             #КонецЕсли\n\
             КонецПроцедуры"
        );
        assert_eq!(
            crate::test_utils::check_diagnostics_for(
                &elsif_mobile_client,
                DiagnosticCode::MissingCodeTryCatchEx,
            )
            .len(),
            1
        );
    }
}
