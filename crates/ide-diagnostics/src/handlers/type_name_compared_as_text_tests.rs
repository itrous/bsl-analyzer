use crate::test_utils::{check_cfe_at_with_db, range_to_line_col};
use crate::DiagnosticCode;

const MESSAGE: &str = "Сравнение с текстом имени типа: текст зависит от языка интерфейса, сравнивать типы следует через Тип()";

fn text_of(body: &str) -> String {
    format!("Процедура Проба(Значение)\n{body}\nКонецПроцедуры\n")
}

fn run(body: &str) -> Vec<crate::Diagnostic> {
    run_module(&text_of(body))
}

fn run_module(source: &str) -> Vec<crate::Diagnostic> {
    run_with_config(source, crate::DiagnosticsConfig::all_enabled())
}

fn run_with_config(source: &str, config: crate::DiagnosticsConfig) -> Vec<crate::Diagnostic> {
    // A standalone file has an unknown implicit receiver. Use a known module so that
    // the resolver can actually prove which calls belong to the platform.
    let mut findings = check_cfe_at_with_db(
        "CommonModules/Caller/Ext/Module.bsl",
        source,
        test_fixture::CfeFixtureBuilder::new("").build(),
        &[],
        config,
        |_| {},
        |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
    );
    findings.retain(|d| d.code == DiagnosticCode::TypeNameComparedAsText);
    findings.sort_by_key(|d| d.range.start());
    findings
}

fn anchored_text<'a>(text: &'a str, d: &crate::Diagnostic) -> &'a str {
    let start: usize = d.range.start().into();
    let end: usize = d.range.end().into();
    &text[start..end]
}

#[test]
fn the_rule_reports_nothing_unless_enabled() {
    let text =
        text_of("    Если Строка(ТипЗнч(Элемент)) = \"Табличное поле\" Тогда\n    КонецЕсли;");
    let d = run_with_config(&text, crate::DiagnosticsConfig::default());
    assert!(d.is_empty(), "{d:?}");
    let mut enabled = crate::DiagnosticsConfig::default();
    enabled.enabled.push(DiagnosticCode::TypeNameComparedAsText);
    let d = run_with_config(&text, enabled);
    assert_eq!(d.len(), 1, "{d:?}");
}

#[test]
fn a_finding_carries_the_configured_severity_tags_and_no_fixes() {
    let body = "    Фраза = \"Д\";\n    Если Строка(ТипЗнч(Объект)) = Фраза Тогда\n    КонецЕсли;";
    let text = text_of(body);
    let mut enabled = crate::DiagnosticsConfig::default();
    enabled.enabled.push(DiagnosticCode::TypeNameComparedAsText);
    let d = run_with_config(&text, enabled.clone());
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!(d[0].code, DiagnosticCode::TypeNameComparedAsText);
    assert_eq!(d[0].message, MESSAGE);
    assert_eq!(d[0].severity, enabled.severity(DiagnosticCode::TypeNameComparedAsText));
    assert_eq!(d[0].tags, enabled.tags(DiagnosticCode::TypeNameComparedAsText));
    assert!(d[0].fixes.is_empty(), "{:?}", d[0]);

    let mut overridden = enabled;
    overridden.metadata_overrides.insert(
        DiagnosticCode::TypeNameComparedAsText,
        crate::MetadataOverride {
            lsp_severity: Some("Critical".to_string()),
            tags: Some(vec![crate::metadata::MetadataTag::Deprecated]),
            ..Default::default()
        },
    );
    let d = run_with_config(&text, overridden.clone());
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!(d[0].severity, overridden.severity(DiagnosticCode::TypeNameComparedAsText));
    assert_eq!(d[0].severity, crate::Severity::Critical, "{:?}", d[0]);
    assert_eq!(d[0].tags, overridden.tags(DiagnosticCode::TypeNameComparedAsText));
    assert_eq!(d[0].tags, vec![crate::DiagnosticTag::Deprecated], "{:?}", d[0]);
}

// ---- the flagged shape -------------------------------------------------------------------

#[test]
fn string_of_type_of_compared_with_a_literal_is_flagged_on_the_string_call() {
    let body = "    Если Строка(ТипЗнч(Элемент)) = \"Табличное поле\" Тогда\n    КонецЕсли;";
    let d = run(body);
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!(d[0].message, MESSAGE);
    let (start_line, start_col, _, end_col) = range_to_line_col(&text_of(body), d[0].range);
    assert_eq!((start_line, start_col, end_col), (1, 9, 32), "{:?}", d[0]);
}

#[test]
fn both_operand_orders_and_both_operators_are_flagged_on_the_call() {
    for condition in [
        "Строка(ТипЗнч(Элемент)) = \"Табличное поле\"",
        "\"Табличное поле\" = Строка(ТипЗнч(Элемент))",
        "Строка(ТипЗнч(Элемент)) <> \"Табличное поле\"",
        "\"Табличное поле\" <> Строка(ТипЗнч(Элемент))",
    ] {
        let body = format!("    Если {condition} Тогда\n    КонецЕсли;");
        let d = run(&body);
        assert_eq!(d.len(), 1, "{condition}: {d:?}");
        assert_eq!(anchored_text(&text_of(&body), &d[0]), "Строка(ТипЗнч(Элемент))", "{condition}");
    }
}

#[test]
fn type_name_through_a_local_is_flagged_on_the_comparison() {
    let body = "    Имя = Строка(ТипЗнч(Объект));\n    Если Имя = \"Внешняя обработка объект\" Тогда\n    КонецЕсли;";
    let d = run(body);
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!(
        anchored_text(&text_of(body), &d[0]),
        "Имя = \"Внешняя обработка объект\"",
        "{:?}",
        d[0]
    );
}

#[test]
fn text_preserving_wrappers_around_the_name_are_flagged_on_the_call() {
    let d = run("    Если НРег(Строка(ТипЗнч(Объект))) = \"документ\" Тогда\n    КонецЕсли;");
    assert_eq!(d.len(), 1, "{d:?}");
    let d =
        run("    Если ВРег(СокрЛП(Строка(ТипЗнч(Объект)))) = \"ДОКУМЕНТ\" Тогда\n    КонецЕсли;");
    assert_eq!(d.len(), 1, "{d:?}");
}

#[test]
fn wrapper_around_a_local_is_flagged_on_the_wrapper_call() {
    let body = "    Имя = Строка(ТипЗнч(Объект));\n    Если СокрЛП(Имя) = \"Внешняя обработка объект\" Тогда\n    КонецЕсли;";
    let d = run(body);
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!(anchored_text(&text_of(body), &d[0]), "СокрЛП(Имя)", "{:?}", d[0]);
}

#[test]
fn english_spellings_of_the_comparison_are_flagged_the_same_way() {
    let d = run("    If String(TypeOf(Object)) = \"Document\" Then\n    EndIf;");
    assert_eq!(d.len(), 1, "{d:?}");
    let d = run("    If Upper(TrimAll(String(TypeOf(Object)))) = \"DOCUMENT\" Then\n    EndIf;");
    assert_eq!(d.len(), 1, "{d:?}");
}

#[test]
fn each_comparison_is_reported_once() {
    let d = run(
        "    Если Строка(ТипЗнч(А)) = \"X\" Или Строка(ТипЗнч(Б)) = \"Y\" Тогда\n    КонецЕсли;",
    );
    assert_eq!(d.len(), 2, "{d:?}");
    assert_ne!(d[0].range, d[1].range);
}

#[test]
fn a_literal_through_a_local_is_flagged_in_a_method_and_in_module_code() {
    let method =
        "    Фраза = \"Д\";\n    Если Строка(ТипЗнч(Объект)) = Фраза Тогда\n    КонецЕсли;";
    let d = run(method);
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!(anchored_text(&text_of(method), &d[0]), "Строка(ТипЗнч(Объект))", "{:?}", d[0]);

    let module_code = "О = 1;\nФраза = \"Д\";\nЕсли Строка(ТипЗнч(О)) = Фраза Тогда\nКонецЕсли;\n";
    let d = run_module(module_code);
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!(anchored_text(module_code, &d[0]), "Строка(ТипЗнч(О))", "{:?}", d[0]);
}

#[test]
fn a_literal_through_a_copy_of_a_local_is_flagged_on_the_call() {
    let body = "    Фраза = \"Д\";\n    Копия = Фраза;\n    Если Строка(ТипЗнч(Объект)) = Копия Тогда\n    КонецЕсли;";
    let d = run(body);
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!(anchored_text(&text_of(body), &d[0]), "Строка(ТипЗнч(Объект))", "{:?}", d[0]);
}

#[test]
fn a_literal_assigned_different_strings_in_two_branches_is_flagged() {
    let body = "    Если Значение Тогда\n        Фраза = \"Документ\";\n    Иначе\n        Фраза = \"Справочник\";\n    КонецЕсли;\n    Если Строка(ТипЗнч(Объект)) = Фраза Тогда\n    КонецЕсли;";
    let d = run(body);
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!(d[0].message, MESSAGE);
}

#[test]
fn a_length_read_of_the_literal_before_the_comparison_leaves_it_proven() {
    let body = "    Фраза = \"Д\";\n    Длина = СтрДлина(Фраза);\n    Если Строка(ТипЗнч(Объект)) = Фраза Тогда\n    КонецЕсли;";
    let d = run(body);
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!(anchored_text(&text_of(body), &d[0]), "Строка(ТипЗнч(Объект))", "{:?}", d[0]);
}

#[test]
fn a_write_of_the_literal_after_the_read_leaves_it_proven() {
    let body = "    Фраза = \"Д\";\n    Если Строка(ТипЗнч(Объект)) = Фраза Тогда\n    КонецЕсли;\n    ВвестиСтроку(Фраза);";
    let d = run(body);
    assert_eq!(d.len(), 1, "{d:?}");
}

#[test]
fn a_write_of_the_literal_after_a_return_in_another_branch_leaves_it_proven() {
    let body = "    Фраза = \"Д\";\n    Если Значение Тогда\n        Возврат;\n        ВвестиСтроку(Фраза);\n    КонецЕсли;\n    Если Строка(ТипЗнч(Объект)) = Фраза Тогда\n    КонецЕсли;";
    let d = run(body);
    assert_eq!(d.len(), 1, "{d:?}");
}

#[test]
fn a_literal_before_a_try_block_survives_the_read_in_the_handler() {
    let body = "    Фраза = \"Д\";\n    Попытка\n        Ф();\n    Исключение\n        Если Строка(ТипЗнч(Объект)) = Фраза Тогда\n        КонецЕсли;\n    КонецПопытки;";
    let d = run(body);
    assert_eq!(d.len(), 1, "{d:?}");
}

#[test]
fn a_local_literal_is_flagged_on_the_call_in_both_orders_and_both_operators() {
    for condition in [
        "Строка(ТипЗнч(Объект)) = Фраза",
        "Фраза = Строка(ТипЗнч(Объект))",
        "Строка(ТипЗнч(Объект)) <> Фраза",
        "Фраза <> Строка(ТипЗнч(Объект))",
    ] {
        let body = format!("    Фраза = \"Д\";\n    Если {condition} Тогда\n    КонецЕсли;");
        let d = run(&body);
        assert_eq!(d.len(), 1, "{condition}: {d:?}");
        assert_eq!(anchored_text(&text_of(&body), &d[0]), "Строка(ТипЗнч(Объект))", "{condition}");
    }
}

#[test]
fn two_locals_comparing_a_type_name_with_a_literal_are_flagged_on_the_comparison() {
    let body = "    Имя = Строка(ТипЗнч(Объект));\n    Фраза = \"Д\";\n    Если Фраза <> Имя Тогда\n    КонецЕсли;";
    let d = run(body);
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!(d[0].message, MESSAGE);
    assert_eq!(anchored_text(&text_of(body), &d[0]), "Фраза <> Имя", "{:?}", d[0]);
}

/// The walk starts every root fresh: the chain deeper than the walk limit in the same body
/// does not corrupt the short proof that reaches the same literal through its head.
#[test]
fn after_a_deep_chain_a_short_path_to_the_same_literal_is_still_proven() {
    let mut body = String::from("    П0 = \"Д\";\n");
    for step in 1..=20 {
        body.push_str(&format!("    П{step} = П{};\n", step - 1));
    }
    body.push_str("Если Строка(ТипЗнч(Длинный)) = П20 Тогда\nКонецЕсли;\n");
    body.push_str("Если Строка(ТипЗнч(Объект)) = П5 Тогда\nКонецЕсли;");
    let d = run(&body);
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!(anchored_text(&text_of(&body), &d[0]), "Строка(ТипЗнч(Объект))", "{:?}", d[0]);
}

// ---- not flagged -------------------------------------------------------------------------

#[test]
fn a_parameter_compared_with_a_literal_is_not_flagged() {
    let d = run("    Если Значение = \"Табличное поле\" Тогда\n    КонецЕсли;");
    assert!(d.is_empty(), "{d:?}");
}

#[test]
fn a_module_variable_compared_with_a_literal_is_not_flagged() {
    let d = run_module(
        "Перем Имя;\n\nПроцедура Проба()\n    Если Имя = \"Табличное поле\" Тогда\n    КонецЕсли;\nКонецПроцедуры\n",
    );
    assert!(d.is_empty(), "{d:?}");
}

#[test]
fn a_module_variable_assigned_in_one_branch_is_not_flagged() {
    let d = run_module(
        "Перем Имя;\n\nПроцедура Проба(Объект, Условие)\n    Если Условие Тогда\n        Имя = Строка(ТипЗнч(Объект));\n    КонецЕсли;\n    Если Имя = \"Табличное поле\" Тогда\n    КонецЕсли;\nКонецПроцедуры\n",
    );
    assert!(d.is_empty(), "{d:?}");
}

#[test]
fn a_local_assigned_the_type_name_in_every_branch_is_flagged() {
    let d = run_module(
        "Процедура Проба(Объект, Условие)\n    Если Условие Тогда\n        Имя = Строка(ТипЗнч(Объект));\n    Иначе\n        Имя = Строка(ТипЗнч(Объект));\n    КонецЕсли;\n    Если Имя = \"Табличное поле\" Тогда\n    КонецЕсли;\nКонецПроцедуры\n",
    );
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!(d[0].message, MESSAGE);
}

#[test]
fn a_plain_literal_compared_with_a_literal_is_not_flagged() {
    let d = run("    Если \"Табличное поле\" = \"Табличное поле\" Тогда\n    КонецЕсли;");
    assert!(d.is_empty(), "{d:?}");
}

#[test]
fn a_type_name_text_compared_with_a_non_literal_is_not_flagged() {
    let d = run("    Если Строка(ТипЗнч(А)) = Строка(ТипЗнч(Б)) Тогда\n    КонецЕсли;");
    assert!(d.is_empty(), "{d:?}");
    let d = run("    Если Строка(ТипЗнч(А)) = Значение Тогда\n    КонецЕсли;");
    assert!(d.is_empty(), "{d:?}");
    let d = run("    Если Строка(ТипЗнч(А)) = Фраза Тогда\n    КонецЕсли;");
    assert!(d.is_empty(), "{d:?}");
}

#[test]
fn a_write_through_a_call_proven_by_reference_is_not_flagged() {
    let body = "    Имя = Строка(ТипЗнч(Объект));\n    ВвестиСтроку(Имя);\n    Если Имя = \"Документ\" Тогда\n    КонецЕсли;";
    let d = run(body);
    assert!(d.is_empty(), "{d:?}");
}

#[test]
fn a_value_a_call_may_have_rewritten_without_attestation_is_not_flagged() {
    // The call's passing direction is not attested, so it may have written something else into
    // the local: the walk meets the assignment's type-name text with `RewriteDirectionUnknown`,
    // and an unproven value is not reported.
    let body = "    Имя = Строка(ТипЗнч(Объект));\n    НеизвестнаяПроцедура(Имя);\n    Если Имя = \"Документ\" Тогда\n    КонецЕсли;";
    let d = run(body);
    assert!(d.is_empty(), "{d:?}");
}

/// Order matters: the write happens AFTER the comparison, so the value compared is the one the
/// assignment gave, and the finding stands. The control is the same write one statement
/// earlier, which does silence it.
#[test]
fn a_write_through_a_by_reference_call_after_the_read_does_not_silence_the_finding() {
    let after = "    Имя = Строка(ТипЗнч(Объект));\n    Если Имя = \"Документ\" Тогда\n    КонецЕсли;\n    ВвестиСтроку(Имя);";
    let d = run(after);
    assert_eq!(d.len(), 1, "a write after the read leaves the read proven: {d:?}");

    let before = "    Имя = Строка(ТипЗнч(Объект));\n    ВвестиСтроку(Имя);\n    Если Имя = \"Документ\" Тогда\n    КонецЕсли;";
    let d = run(before);
    assert!(d.is_empty(), "the same write before the read does silence it: {d:?}");
}

/// `Выполнить` may write any local, so it silences a read ordered after it - and only that one.
#[test]
fn execute_before_the_read_silences_the_finding_and_after_it_does_not() {
    let before = "    Имя = Строка(ТипЗнч(Объект));\n    Выполнить(\"Имя = 1\");\n    Если Имя = \"Документ\" Тогда\n    КонецЕсли;";
    let d = run(before);
    assert!(d.is_empty(), "{d:?}");

    let after = "    Имя = Строка(ТипЗнч(Объект));\n    Если Имя = \"Документ\" Тогда\n    КонецЕсли;\n    Выполнить(\"Имя = 1\");";
    let d = run(after);
    assert_eq!(d.len(), 1, "{d:?}");
}

/// Nothing executes the call, so nothing can be written there.
#[test]
fn a_write_through_a_by_reference_call_in_dead_code_does_not_silence_the_finding() {
    let body = "    Имя = Строка(ТипЗнч(Объект));\n    Если Значение Тогда\n        Возврат;\n        ВвестиСтроку(Имя);\n    КонецЕсли;\n    Если Имя = \"Документ\" Тогда\n    КонецЕсли;";
    let d = run(body);
    assert_eq!(d.len(), 1, "{d:?}");
}

/// The handler is entered only when something protected raised. A plain assignment cannot
/// raise, so after `Имя = "обычный текст"` nothing can send control to the handler, and the
/// type name assigned before it never reaches the comparison there. A call after the assignment
/// can raise while `Имя` still holds that name, but the assignment's own call can also raise
/// before the write, and that path leaves the name unknown: the comparison is not a proven type
/// name either way. The dataflow test pins that the write reaches only when something after it
/// can raise.
#[test]
fn a_write_followed_only_by_plain_assignments_does_not_reach_the_handler() {
    let safe_tail = "    Попытка\n        Имя = Строка(ТипЗнч(Объект));\n        Имя = \"обычный текст\";\n    Исключение\n        Если Имя = \"Документ\" Тогда\n        КонецЕсли;\n    КонецПопытки;";
    let d = run(safe_tail);
    assert!(d.is_empty(), "{d:?}");

    let raising_tail = "    Попытка\n        Имя = Строка(ТипЗнч(Объект));\n        Ф();\n    Исключение\n        Если Имя = \"Документ\" Тогда\n        КонецЕсли;\n    КонецПопытки;";
    let d = run(raising_tail);
    assert!(d.is_empty(), "{d:?}");

    // The type name was assigned before the region. A call can raise before the plain
    // assignment, so the handler may compare that name; the plain assignment cannot raise
    // and does not hide it.
    let before = "    Имя = Строка(ТипЗнч(Объект));\n    Попытка\n        Ф();\n        Имя = \"обычный текст\";\n    Исключение\n        Если Имя = \"Документ\" Тогда\n        КонецЕсли;\n    КонецПопытки;";
    let d = run(before);
    assert_eq!(d.len(), 1, "{d:?}");
}

/// A call that writes back through its argument, followed by a statement that can raise: the
/// handler may be entered after the write, so the value it compares is not proven to be the
/// type name. The control without the by-reference call keeps the finding.
#[test]
fn a_by_reference_write_before_a_raising_statement_reaches_the_handler() {
    let written = "    Имя = Строка(ТипЗнч(Объект));\n    Попытка\n        ВвестиСтроку(Имя);\n        Ф();\n    Исключение\n        Если Имя = \"Документ\" Тогда\n        КонецЕсли;\n    КонецПопытки;";
    let d = run(written);
    assert!(d.is_empty(), "{d:?}");

    let not_written = "    Имя = Строка(ТипЗнч(Объект));\n    Попытка\n        Ф();\n    Исключение\n        Если Имя = \"Документ\" Тогда\n        КонецЕсли;\n    КонецПопытки;";
    let d = run(not_written);
    assert_eq!(d.len(), 1, "{d:?}");
}

#[test]
fn a_local_assigned_a_type_name_and_something_else_is_not_flagged() {
    let d = run("    Имя = Строка(ТипЗнч(Объект));\n    Имя = \"Документ\";\n    Если Имя = \"Документ\" Тогда\n    КонецЕсли;");
    assert!(d.is_empty(), "{d:?}");
}

#[test]
fn exception_text_with_the_type_name_is_not_flagged() {
    let d = run("    ВызватьИсключение \"тип: \" + Строка(ТипЗнч(Значение));");
    assert!(d.is_empty(), "{d:?}");
}

#[test]
fn type_name_that_is_only_concatenated_or_stored_is_not_flagged() {
    let d = run("    Ключ = Строка(ТипЗнч(Значение)) + \":\";");
    assert!(d.is_empty(), "{d:?}");
    let d = run("    Имя = Строка(ТипЗнч(Значение));\n    Сообщить(Имя);\n    Возврат Имя;");
    assert!(d.is_empty(), "{d:?}");
}

#[test]
fn plain_string_comparison_without_a_type_name_is_not_flagged() {
    let d = run("    Если Строка(Значение) = \"Табличное поле\" Тогда\n    КонецЕсли;");
    assert!(d.is_empty(), "{d:?}");
    let d = run("    Если ТипЗнч(Значение) = Тип(\"Строка\") Тогда\n    КонецЕсли;");
    assert!(d.is_empty(), "{d:?}");
}

#[test]
fn a_literal_assigned_in_one_branch_only_is_not_flagged() {
    let body = "    Если Значение Тогда\n        Фраза = \"Д\";\n    КонецЕсли;\n    Если Строка(ТипЗнч(Объект)) = Фраза Тогда\n    КонецЕсли;";
    let d = run(body);
    assert!(d.is_empty(), "{d:?}");
}

/// One branch assigning anything but a string literal - a parameter, a number, a type name,
/// an unknown call - leaves the value unproven, in either branch order.
#[test]
fn a_literal_mixed_with_other_values_in_two_branches_is_not_flagged() {
    for (first, second) in [
        ("Значение", "\"Д\""),
        ("\"Д\"", "Значение"),
        ("1", "\"Д\""),
        ("\"Д\"", "1"),
        ("Строка(ТипЗнч(Объект))", "\"Д\""),
        ("\"Д\"", "Строка(ТипЗнч(Объект))"),
        ("НеизвестнаяФункция()", "\"Д\""),
        ("\"Д\"", "НеизвестнаяФункция()"),
    ] {
        let body = format!(
            "    Если Значение Тогда\n        Фраза = {first};\n    Иначе\n        Фраза = {second};\n    КонецЕсли;\n    Если Строка(ТипЗнч(Объект)) = Фраза Тогда\n    КонецЕсли;"
        );
        let d = run(&body);
        assert!(d.is_empty(), "{first} / {second}: {d:?}");
    }
}

#[test]
fn a_literal_through_a_module_variable_is_not_flagged() {
    let d = run_module(
        "Перем Фраза;\n\nПроцедура Проба(Объект, Условие)\n    Если Условие Тогда\n        Фраза = \"Д\";\n    Иначе\n        Фраза = \"Д\";\n    КонецЕсли;\n    Если Строка(ТипЗнч(Объект)) = Фраза Тогда\n    КонецЕсли;\nКонецПроцедуры\n",
    );
    assert!(d.is_empty(), "{d:?}");
}

/// The walk deliberately stops at the back edge rather than solving the recurrence.
#[test]
fn a_literal_self_assignment_in_a_loop_is_not_flagged() {
    let body = "    Фраза = \"Д\";\n    Пока Значение Цикл\n        Фраза = Фраза;\n    КонецЦикла;\n    Если Строка(ТипЗнч(Объект)) = Фраза Тогда\n    КонецЕсли;";
    let d = run(body);
    assert!(d.is_empty(), "{d:?}");
}

#[test]
fn a_literal_chain_deeper_than_the_walk_limit_is_not_flagged() {
    let mut body = String::from("    П0 = \"Д\";\n");
    for step in 1..=20 {
        body.push_str(&format!("    П{step} = П{};\n", step - 1));
    }
    body.push_str("    Если Строка(ТипЗнч(Объект)) = П20 Тогда\n    КонецЕсли;");
    let d = run(&body);
    assert!(d.is_empty(), "{d:?}");
}

#[test]
fn a_by_reference_write_of_the_literal_before_the_read_is_not_flagged() {
    let body = "    Фраза = \"Д\";\n    ВвестиСтроку(Фраза);\n    Если Строка(ТипЗнч(Объект)) = Фраза Тогда\n    КонецЕсли;";
    let d = run(body);
    assert!(d.is_empty(), "{d:?}");
}

#[test]
fn an_unattested_call_with_the_literal_before_the_read_is_not_flagged() {
    let body = "    Фраза = \"Д\";\n    НеизвестнаяПроцедура(Фраза);\n    Если Строка(ТипЗнч(Объект)) = Фраза Тогда\n    КонецЕсли;";
    let d = run(body);
    assert!(d.is_empty(), "{d:?}");
}

/// `Выполнить` may write any local, so a literal read after it is not proven - and only that
/// read: the same comparison before `Выполнить` keeps the finding.
#[test]
fn execute_silences_only_the_literal_reads_ordered_after_it() {
    let before = "    Фраза = \"Д\";\n    Выполнить(\"Фраза = 1\");\n    Если Строка(ТипЗнч(Объект)) = Фраза Тогда\n    КонецЕсли;";
    let d = run(before);
    assert!(d.is_empty(), "{d:?}");

    let after = "    Фраза = \"Д\";\n    Если Строка(ТипЗнч(Объект)) = Фраза Тогда\n    КонецЕсли;\n    Выполнить(\"Фраза = 1\");";
    let d = run(after);
    assert_eq!(d.len(), 1, "{d:?}");
}

/// The handler may be entered after the by-reference write, so the value it compares is not
/// proven to be the literal.
#[test]
fn a_by_reference_write_of_the_literal_before_a_raising_statement_reaches_the_handler() {
    let written = "    Фраза = \"Д\";\n    Попытка\n        ВвестиСтроку(Фраза);\n        Ф();\n    Исключение\n        Если Строка(ТипЗнч(Объект)) = Фраза Тогда\n        КонецЕсли;\n    КонецПопытки;";
    let d = run(written);
    assert!(d.is_empty(), "{d:?}");
}

/// Inference can still supply the builtin signature even though a module method wins.
#[test]
fn a_shadowed_length_call_may_have_written_the_literal_and_silences_it() {
    let shadowed = "Функция СтрДлина(Стр)\n    Возврат 1;\nКонецФункции\n\nПроцедура Проба(Объект)\n    Фраза = \"Д\";\n    Длина = СтрДлина(Фраза);\n    Если Строка(ТипЗнч(Объект)) = Фраза Тогда\n    КонецЕсли;\nКонецПроцедуры\n";
    let d = run_module(shadowed);
    assert!(d.is_empty(), "{d:?}");
}

/// The by-reference call sits in the same statement as the read, so it may have written the
/// local before the comparison reads it; the platform `СтрДлина` in the same slot attests
/// its parameter and keeps the finding.
#[test]
fn a_write_on_the_same_step_as_the_read_silences_the_literal() {
    let written = "    Фраза = \"Д\";\n    Если Строка(ТипЗнч(ВвестиСтроку(Фраза))) = Фраза Тогда\n    КонецЕсли;";
    let d = run(written);
    assert!(d.is_empty(), "{d:?}");

    let only_read = "    Фраза = \"Д\";\n    Если Строка(ТипЗнч(СтрДлина(Фраза))) = Фраза Тогда\n    КонецЕсли;";
    let d = run(only_read);
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!(
        anchored_text(&text_of(only_read), &d[0]),
        "Строка(ТипЗнч(СтрДлина(Фраза)))",
        "{:?}",
        d[0]
    );
}

#[test]
fn an_ordering_comparison_with_a_literal_is_not_flagged() {
    let body = "    Если Строка(ТипЗнч(Объект)) > \"Д\" Тогда\n    КонецЕсли;";
    let d = run(body);
    assert!(d.is_empty(), "{d:?}");

    let body = "    Фраза = \"Д\";\n    Если Строка(ТипЗнч(Объект)) > Фраза Тогда\n    КонецЕсли;";
    let d = run(body);
    assert!(d.is_empty(), "{d:?}");
}

/// A module function shadowing a platform name is not the platform call: its result proves
/// nothing about type names, and the comparison stays unreported.
#[test]
fn shadowed_string_and_type_of_prove_nothing() {
    let shadowed_string = "Функция Строка(Знч)\n    Возврат \"\";\nКонецФункции\n\nПроцедура Проба(Объект)\n    Если Строка(ТипЗнч(Объект)) = \"Документ\" Тогда\n    КонецЕсли;\nКонецПроцедуры\n";
    let d = run_module(shadowed_string);
    assert!(d.is_empty(), "{d:?}");

    let shadowed_type_of = "Функция ТипЗнч(Знч)\n    Возврат Неопределено;\nКонецФункции\n\nПроцедура Проба(Объект)\n    Если Строка(ТипЗнч(Объект)) = \"Документ\" Тогда\n    КонецЕсли;\nКонецПроцедуры\n";
    let d = run_module(shadowed_type_of);
    assert!(d.is_empty(), "{d:?}");
}

const NAME: &str = "Строка(ТипЗнч(Значение))";

fn assert_anchors(body: &str, expected: &[&str]) {
    let source = text_of(body);
    let findings = run_module(&source);
    let anchors: Vec<_> = findings.iter().map(|d| anchored_text(&source, d)).collect();
    assert_eq!(anchors, expected, "{body}");
}

#[test]
fn localized_literal_source_and_anchors() {
    for literal in ["НСтр(\"ru='Д'\")", "NStr(\"en='D'\", \"en\")"] {
        for op in ["=", "<>"] {
            for (lhs, rhs) in [(NAME, literal), (literal, NAME)] {
                assert_anchors(&format!("Если {lhs} {op} {rhs} Тогда КонецЕсли;"), &[NAME]);
            }
        }
    }
    for init in [
        "Фраза = НСтр(\"ru='Д'\");",
        "Если Значение Тогда Фраза = НСтр(\"ru='Д'\"); Иначе Фраза = \"Д\"; КонецЕсли;",
    ] {
        assert_anchors(&format!("{init}\nЕсли {NAME} = Фраза Тогда КонецЕсли;"), &[NAME]);
    }
    for other in [
        "НСтр(Описание)",
        "НСтр(Значение, \"ru\")",
        "НСтр(, \"ru\")",
        "НСтр(\"ru=\" + \"'Д'\")",
        "ВРег(\"д\")",
    ] {
        assert_anchors(
            &format!("Описание = \"ru='Д'\";\nЕсли {NAME} = {other} Тогда КонецЕсли;"),
            &[],
        );
    }
}

#[test]
fn directed_search_inputs() {
    let init = format!("Имя = {NAME}; Фраза = \"Д\";\nЕсли Значение Тогда Смесь = Имя; Иначе Смесь = Фраза; КонецЕсли;");
    for (call, suffix) in [
        ("Найти(Имя, Фраза)", "> 0"),
        ("СтрНачинаетсяС(Имя, Фраза)", ""),
        ("StrEndsWith(Имя, NStr(\"en='D'\"))", ""),
    ] {
        assert_anchors(&format!("{init}\nЕсли {call} {suffix} Тогда КонецЕсли;"), &[call]);
    }
    for condition in [
        "Найти(Фраза, Имя) > 0",
        "Найти(Фраза, Фраза) > 0",
        "Найти(Смесь, Фраза) > 0",
        "СтрНачинаетсяС(Имя, Смесь)",
        "СтрЗаканчиваетсяНа(Имя, Значение)",
        "СтрДлина(Имя) > 0",
        "Объект.Найти(Имя, Фраза) > 0",
    ] {
        assert_anchors(&format!("{init}\nЕсли {condition} Тогда КонецЕсли;"), &[]);
    }
}

#[test]
fn search_requires_unshadowed_calls_including_descriptor_sources() {
    let call = "СтрНачинаетсяС(Строка(Т), \"Д\")";
    for init in [
        "Т = ТипЗнч(Значение);",
        "Начало = ТипЗнч(Значение); Т = Начало;",
        "Если Значение Тогда Т = ТипЗнч(Значение); Иначе Т = TypeOf(Значение); КонецЕсли;",
    ] {
        let body = format!("СтрНачинаетсяС = 1;\n{init}\nЕсли {call} Тогда КонецЕсли;");
        assert_anchors(&body, &[call]);
        for signature in ["СтрНачинаетсяС(А, Б)", "Строка(А)", "ТипЗнч(А)"]
        {
            let source =
                format!("Функция {signature}\nВозврат \"Д\";\nКонецФункции\n{}", text_of(&body));
            assert!(run_module(&source).is_empty(), "{source}");
        }
    }
    let module = format!("Если СтрНачинаетсяС({NAME}, \"Д\") Тогда КонецЕсли;");
    assert_eq!(run_module(&module).len(), 1);
}

#[test]
fn variadic_copies_preserve_the_literal_at_later_positions() {
    for call in [
        r#"СтрШаблон("%1 %2", 1, Фраза)"#,
        r#"StrTemplate("%1 %2", 1, Фраза)"#,
        r#"Мин("А", "Б", Фраза)"#,
        r#"Max("А", "Б", Фраза)"#,
    ] {
        assert_anchors(
            &format!(
                r#"Фраза = "Число"; Текст = {call}; Если Строка(ТипЗнч(1)) = Фраза Тогда КонецЕсли;"#
            ),
            &["Строка(ТипЗнч(1))"],
        );
    }
}

#[test]
fn numeric_search_comparisons() {
    for search in ["Найти", "Find"] {
        let call = format!("{search}({NAME}, \"Д\")");
        for op in ["=", "<>", "<", "<=", ">", ">="] {
            for condition in [format!("{call} {op} 17"), format!("1 {op} {call}")] {
                assert_anchors(&format!("Если {condition} Тогда КонецЕсли;"), &[&call]);
            }
        }
        for body in [
            format!("Поз = {call};"),
            format!("Поз = {call}; Если Поз > 0 Тогда КонецЕсли;"),
            format!("Поз = {call}; Если Поз = 0 Тогда КонецЕсли;"),
            format!("Если {call} + 1 > 0 Тогда КонецЕсли;"),
            format!("Порог = 0; Если {call} = Порог Тогда КонецЕсли;"),
            format!("Если {call} = \"0\" Тогда КонецЕсли;"),
        ] {
            assert_anchors(&body, &[]);
        }
    }
}

#[test]
fn predicate_call_anchors() {
    for search in ["СтрНачинаетсяС", "StrStartsWith", "СтрЗаканчиваетсяНа", "StrEndsWith"]
    {
        let call = format!("{search}({NAME}, \"Д\")");
        for body in [
            format!("Если {call} Тогда КонецЕсли;"),
            format!("Если Не {call} Тогда КонецЕсли;"),
            format!("Ответ = {call};"),
            format!("Если {call} = Истина Тогда КонецЕсли;"),
        ] {
            assert_anchors(&body, &[&call]);
        }
    }
    let first = format!("StrStartsWith({NAME}, \"Д\")");
    let second = format!("StrEndsWith({NAME}, \"Д\")");
    assert_anchors(&format!("Если {first} Или {second} Тогда КонецЕсли;"), &[&first, &second]);
    assert_anchors(
        &format!("Если StrStartsWith(\"Д\", \"Д\") Или {second} Тогда КонецЕсли;"),
        &[&second],
    );
}

#[test]
fn find_in_the_type_name_against_zero_is_flagged() {
    let d = run("    Если Найти(Строка(ТипЗнч(ЭтотОбъект)), \"Внешняя обработка\") > 0 Тогда\n    КонецЕсли;");
    assert_eq!(d.len(), 1, "{d:?}");
    let d = run("    Если Найти(Строка(ТипЗнч(ЭтотОбъект)), \"Отчет\") = 0 Тогда\n    КонецЕсли;");
    assert_eq!(d.len(), 1, "{d:?}");
}

#[test]
fn find_against_any_number_literal_is_flagged() {
    let d = run("    Если Найти(Строка(ТипЗнч(ЭтотОбъект)), \"Внешняя обработка объект:\") = 1 Тогда\n    КонецЕсли;");
    assert_eq!(d.len(), 1, "{d:?}");
    let d = run("    Если 0 < Найти(Строка(ТипЗнч(ЭтотОбъект)), \"Отчет\") Тогда\n    КонецЕсли;");
    assert_eq!(d.len(), 1, "{d:?}");
    let d = run("    Если Найти(Строка(ТипЗнч(ЭтотОбъект)), \"Отчет\") >= 1 Тогда\n    КонецЕсли;");
    assert_eq!(d.len(), 1, "{d:?}");
}

#[test]
fn starts_with_and_ends_with_a_literal_are_flagged() {
    let d =
        run("    Если СтрНачинаетсяС(Строка(ТипЗнч(Объект)), \"Документ\") Тогда\n    КонецЕсли;");
    assert_eq!(d.len(), 1, "{d:?}");
    let d = run(
        "    Если СтрЗаканчиваетсяНа(Строка(ТипЗнч(Объект)), \"Ссылка\") Тогда\n    КонецЕсли;",
    );
    assert_eq!(d.len(), 1, "{d:?}");
}

#[test]
fn english_find_and_starts_with_are_flagged() {
    let d = run("    If Find(String(TypeOf(Object)), \"Report\") > 0 Then\n    EndIf;");
    assert_eq!(d.len(), 1, "{d:?}");
    let d = run("    If StrStartsWith(String(TypeOf(Object)), \"Doc\") Then\n    EndIf;");
    assert_eq!(d.len(), 1, "{d:?}");
}

#[test]
fn type_name_compared_with_a_localized_literal_is_flagged() {
    let d = run("    Если Строка(ТипЗнч(Объект)) = НСтр(\"ru='Документ'\") Тогда\n    КонецЕсли;");
    assert_eq!(d.len(), 1, "{d:?}");
}

#[test]
fn paired_bodies_respect_base_shadowing_at_publication() {
    let call = "StrStartsWith(String(TypeOf(1)), \"D\")";
    for effective in [false, true] {
        let source = if effective {
            format!(
                "&ИзменениеИКонтроль(\"Test\")\nПроцедура Changed() Экспорт\n\
                #Вставка\nОтвет = {call};\n#КонецВставки\nКонецПроцедуры"
            )
        } else {
            format!("&После(\"Test\")\nПроцедура Changed()\nОтвет = {call};\nКонецПроцедуры")
        };
        for shadow in ["", "Функция StrStartsWith(A, B)\nВозврат Ложь;\nКонецФункции"]
        {
            let mut f = test_fixture::CfeFixtureBuilder::new("");
            f.add_base_module(
                "Caller",
                &format!("Процедура Test() Экспорт\nКонецПроцедуры\n{shadow}"),
            )
            .add_extension("Own", "");
            let d = check_cfe_at_with_db(
                "CommonModules/Caller/Ext/Module.bsl",
                &source,
                f.build(),
                &[],
                crate::DiagnosticsConfig::all_enabled(),
                |_| {},
                |db, ctx| {
                    assert!(ide_db::weaving_target(db, ctx.file_id).is_some());
                    if effective {
                        assert!(ide_db::effective_target(db, ctx.file_id).is_some());
                    }
                    crate::file_diagnostics(db, ctx.file_id, ctx.config)
                },
            );
            let anchors: Vec<_> = d
                .iter()
                .filter(|x| x.code == DiagnosticCode::TypeNameComparedAsText)
                .map(|d| anchored_text(&source, d))
                .collect();
            assert_eq!(
                anchors,
                if shadow.is_empty() { vec![call] } else { vec![] },
                "effective={effective} shadow={shadow}"
            );
        }
    }
}

#[test]
fn an_element_assignment_does_not_define_the_container() {
    assert_anchors(
        &format!(
            "Данные = Новый Массив(1); Данные[0] = \"Д\";\n\
            Если {NAME} = Данные Тогда КонецЕсли;"
        ),
        &[],
    );
    assert_anchors(
        &format!(
            "Данные = Новый Массив(1, 1); Данные[0][0] = {NAME}; Копия = Данные;\n\
            Если Копия = \"Д\" Тогда КонецЕсли;"
        ),
        &[],
    );
}

#[test]
fn an_implicit_object_attribute_can_be_overwritten_through_the_receiver() {
    let configuration = r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
        <Configuration uuid="00000000-0000-0000-0000-000000000000">
            <Properties><Name>Test</Name></Properties>
            <ChildObjects><Catalog>Товары</Catalog></ChildObjects>
        </Configuration></MetaDataObject>"#;
    let catalog = r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10"
        xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:xs="http://www.w3.org/2001/XMLSchema">
        <Catalog uuid="7e1c0000-0000-0000-0000-000000000001">
            <Properties><Name>Товары</Name></Properties>
            <ChildObjects><Attribute uuid="7e1c0000-0000-0000-0000-000000000003">
                <Properties><Name>Текст</Name><Type><v8:Type>xs:string</v8:Type></Type></Properties>
            </Attribute></ChildObjects>
        </Catalog></MetaDataObject>"#;
    let path = "Catalogs/Товары/Ext/ObjectModule.bsl";
    let src = r#"Процедура Проба()
    Текст = "Д";
    ЭтотОбъект.Текст = Строка(ТипЗнч(1));
    Если Строка(ТипЗнч(2)) = Текст Тогда КонецЕсли;
    Если Строка(ТипЗнч(3)) = "Д" Тогда КонецЕсли;
КонецПроцедуры"#;
    for src in [
        src.to_owned(),
        src.replace("Проба()", "Проба()\n#Если ВнешнееСоединение Тогда\nПерем Текст;\n#КонецЕсли"),
    ] {
        let src = src.as_str();
        let d = crate::test_utils::check_config_files(
            &[("Configuration.xml", configuration), ("Catalogs/Товары.xml", catalog), (path, src)],
            path,
        );
        let anchors: Vec<_> = d
            .iter()
            .filter(|x| x.code == DiagnosticCode::TypeNameComparedAsText)
            .map(|x| anchored_text(src, x))
            .collect();
        assert_eq!(anchors, ["Строка(ТипЗнч(3))"]);
    }
}

#[test]
fn repeated_local_comparisons_in_one_basic_block() {
    let body = format!("А = 1; Б = 2;\n{}Сообщить(1);", "Флаг = (А = Б);\n".repeat(2000));
    assert!(run(&body).is_empty());
}

#[test]
fn numeric_equalities_never_request_value_walks() {
    let comparisons = "Флаг = (А = 0);\n".repeat(2000);
    for (extra, expected) in [("", None), ("Сообщить(А);", Some(Vec::new()))] {
        let source = format!("А = 1;\n{comparisons}{extra}");
        check_cfe_at_with_db(
            "Ext/ManagedApplicationModule.bsl",
            &source,
            test_fixture::CfeFixtureBuilder::new("").build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |_| {},
            |_, ctx| {
                let bodies = ctx.module_bodies();
                let body = bodies.module_code().unwrap();
                assert_eq!(super::type_name_compared_as_text::comparison_operands(body), expected);
                vec![]
            },
        );
    }
}

#[test]
fn application_exports_are_not_owned_by_the_calling_body() {
    let fixture = test_fixture::CfeFixtureBuilder::new("").build();
    let path = fixture.root().join("Ext/ManagedApplicationModule.bsl");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        "Перем глФраза Экспорт;\nПроцедура СменитьФразу() Экспорт\n\
        глФраза = Строка(ТипЗнч(1));\nКонецПроцедуры",
    )
    .unwrap();
    let src = r#"Процедура Проба() Экспорт
    глФраза = "Д";
    Фраза = "Д";
    СменитьФразу();
    Если Строка(ТипЗнч(2)) = глФраза Тогда КонецЕсли;
    Если Строка(ТипЗнч(3)) = Фраза Тогда КонецЕсли;
КонецПроцедуры"#;
    let findings = crate::test_utils::check_with_cfe(src, fixture);
    let anchors: Vec<_> = findings
        .iter()
        .filter(|x| x.code == DiagnosticCode::TypeNameComparedAsText)
        .map(|x| anchored_text(src, x))
        .collect();
    assert_eq!(anchors, ["Строка(ТипЗнч(3))"]);
}

#[test]
fn a_builtin_name_does_not_own_an_implicit_form_local() {
    for name in ["СтрДлина", "StrLen"] {
        let src = format!(
            r#"&НаКлиенте
Процедура Проба()
    {name} = "Число";
    Если Строка(ТипЗнч(1)) = {name} Тогда КонецЕсли;
КонецПроцедуры"#
        );
        let xml = format!(
            r#"<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.10">
<Attributes><Attribute name="{name}" id="1"/></Attributes></Form>"#
        );
        let findings = crate::test_utils::check_form_with_common_modules(&src, &[]);
        assert_eq!(
            findings.iter().filter(|x| x.code == DiagnosticCode::TypeNameComparedAsText).count(),
            1,
            "{name}"
        );
        let findings = crate::test_utils::check_form_with_form_xml(&src, &xml);
        assert!(
            !findings.iter().any(|x| x.code == DiagnosticCode::TypeNameComparedAsText),
            "{name}"
        );
    }
}

#[test]
fn managed_form_context_preserves_implicit_locals_but_not_members() {
    for directive in ["НаКлиенте", "НаСервере"] {
        let src = format!(
            r#"&{directive}
Процедура Проба()
    ТекстДляПроверки = Строка(ТипЗнч(1));
    Если ТекстДляПроверки = "Число" Тогда КонецЕсли;
    Фраза = "Число";
    Дескриптор = ТипЗнч(1);
    Если Строка(Дескриптор) = Фраза Тогда КонецЕсли;
КонецПроцедуры"#
        );
        let count = |d: Vec<crate::Diagnostic>| {
            d.iter().filter(|x| x.code == DiagnosticCode::TypeNameComparedAsText).count()
        };
        assert_eq!(count(crate::test_utils::check_form_with_common_modules(&src, &[])), 2, "{src}");
        let members = src.replace("ТекстДляПроверки", "Заголовок");
        let xml = r#"<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.10">
<Attributes><Attribute name="Фраза" id="1"/></Attributes></Form>"#;
        assert_eq!(
            count(crate::test_utils::check_form_with_form_xml(&members, xml)),
            0,
            "{members}"
        );
    }
}

#[test]
fn contextless_form_methods_prove_their_implicit_locals() {
    for directive in ["НаСервереБезКонтекста", "НаКлиентеНаСервереБезКонтекста"]
    {
        let src = format!(
            r#"&{directive}
Процедура Проба()
    ТекстДляПроверки = Строка(ТипЗнч(1));
    Если ТекстДляПроверки = "Число" Тогда КонецЕсли;
    Если Строка(ТипЗнч(2)) = "Число" Тогда КонецЕсли;
КонецПроцедуры"#
        );
        let findings = crate::test_utils::check_form_with_form_xml(
            &src,
            r#"<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.10"><Properties><Name>ФормаЭлемента</Name></Properties></Form>"#,
        );
        let count =
            findings.iter().filter(|x| x.code == DiagnosticCode::TypeNameComparedAsText).count();
        assert_eq!(count, 2, "{directive}");
    }
}

fn managed_application_count(src: &str) -> usize {
    check_cfe_at_with_db(
        "Ext/ManagedApplicationModule.bsl",
        src,
        test_fixture::CfeFixtureBuilder::new("").build(),
        &[],
        crate::DiagnosticsConfig::all_enabled(),
        |_| {},
        |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
    )
    .iter()
    .filter(|x| x.code == DiagnosticCode::TypeNameComparedAsText)
    .count()
}

#[test]
fn an_inactive_declaration_cannot_hide_a_module_variable() {
    let src = r#"Перем Фраза;
Процедура Сменить()
    Фраза = Строка(ТипЗнч(1));
КонецПроцедуры
Процедура Проба()
#Если Сервер Тогда
    Перем Фраза;
#КонецЕсли
    Фраза = "Д";
    Сменить();
    Если Строка(ТипЗнч(2)) = Фраза Тогда КонецЕсли;
КонецПроцедуры"#;
    assert_eq!(managed_application_count(src), 0);
    assert_eq!(managed_application_count(&src.replace("Сервер", "Клиент")), 1);
    assert_eq!(paired_application_count(src), 0);
    assert_eq!(paired_application_count(&src.replace("Сервер", "Клиент")), 1);
}

fn paired_application_count(src: &str) -> usize {
    let path = "Ext/ManagedApplicationModule.bsl";
    let mut fixture = test_fixture::CfeFixtureBuilder::new("");
    fixture.add_extension("Own", "");
    let findings = check_cfe_at_with_db(
        path,
        src,
        fixture.build(),
        &[],
        crate::DiagnosticsConfig::all_enabled(),
        |f| {
            let p = f.root().join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "Процедура База()\nКонецПроцедуры").unwrap();
        },
        |db, ctx| {
            assert!(ide_db::weaving_target(db, ctx.file_id).is_some());
            crate::file_diagnostics(db, ctx.file_id, ctx.config)
        },
    );
    findings.iter().filter(|d| d.code == DiagnosticCode::TypeNameComparedAsText).count()
}

#[test]
fn only_environments_reaching_the_read_contribute_to_the_proof() {
    for comparison in [
        "Если Строка(ТипЗнч(1)) = Фраза Тогда КонецЕсли;",
        "Результат = СтрНачинаетсяС(Строка(ТипЗнч(1)), Фраза);",
        "Если Лев(Строка(ТипЗнч(1)), 5) = Фраза Тогда КонецЕсли;",
        "Результат = Найти(Строка(ТипЗнч(1)), Фраза) > 0;",
    ] {
        for (action, expected) in
            [("Возврат;", 1), ("ВызватьИсключение 1;", 1), ("Фраза = Вход;", 0)]
        {
            let src = format!(
                r#"Процедура Проба(Вход)
    Перем Фраза;
    Фраза = "Число";
#Если ТонкийКлиент Тогда
    {action}
#КонецЕсли
    {comparison}
КонецПроцедуры"#
            );
            assert_eq!(managed_application_count(&src), expected, "{src}");
        }
    }
}

#[test]
fn unreachable_loop_reads_neither_veto_nor_prove_a_prefix() {
    for (other, expected) in [("", 1), ("Продолжить;", 0), ("Имя = Вход;", 0)] {
        let src = format!(
            r#"Процедура Проба(Вход)
    Имя = Строка(ТипЗнч(Вход));
    Пока Вход Цикл
#Если ТонкийКлиент Тогда
        Прервать;
#Иначе
        {other}
#КонецЕсли
        Если Лев(Имя, 1) = "Д" Тогда КонецЕсли;
    КонецЦикла;
КонецПроцедуры"#
        );
        assert_eq!(managed_application_count(&src), expected, "{src}");
    }
}

#[test]
fn a_static_self_receiver_preserves_the_method_parameter_direction() {
    for (param, expected) in [("Знач Арг", 1), ("Арг", 0)] {
        for receiver in ["", "ЭтотОбъект.", "ЭтаФорма.", "ThisObject.", "ThisForm."]
        {
            let src = format!(
                r#"&НаКлиенте
Процедура ПринятьКопию({param}) Экспорт
    Арг = 1;
КонецПроцедуры
&НаКлиенте
Процедура Проба()
    Перем Фраза;
    Фраза = "Число";
    {receiver}ПринятьКопию(Фраза);
    Если Строка(ТипЗнч(1)) = Фраза Тогда КонецЕсли;
КонецПроцедуры"#
            );
            let d = crate::test_utils::check_form_with_common_modules(&src, &[]);
            assert_eq!(
                d.iter().filter(|x| x.code == DiagnosticCode::TypeNameComparedAsText).count(),
                expected,
                "{src}"
            );
        }
    }
}

#[test]
fn a_local_receiver_can_prove_the_same_module_on_every_path() {
    for (assign, expected) in [
        ("Исполнитель = Читатель;", 1),
        ("Первый = Читатель; Исполнитель = Первый;", 1),
        (r#"Исполнитель = Читатель; Данные = Новый Структура("Модуль", Исполнитель);"#, 1),
        (
            r#"Первый = Читатель; Данные = Новый Структура("Модуль", Первый); Исполнитель = Первый;"#,
            1,
        ),
        ("Первый = Читатель; Исполнитель = Читатель; Первый.ПринятьКопию(Исполнитель);", 1),
        ("Если Флаг Тогда Исполнитель = Читатель; Иначе Исполнитель = Читатель; КонецЕсли;", 1),
        ("Исполнитель = Читатель; Сменить(Исполнитель);", 0),
        ("Если Флаг Тогда Исполнитель = Читатель; КонецЕсли;", 0),
    ] {
        let mut f = test_fixture::CfeFixtureBuilder::new("");
        f.add_base_module("Читатель", "Процедура ПринятьКопию(Знач Арг) Экспорт\nКонецПроцедуры");
        let src = format!(
            r#"Процедура Проба(Флаг)
    {assign}
    Фраза = "Число";
    Исполнитель.ПринятьКопию(Фраза);
    Если Строка(ТипЗнч(1)) = Фраза Тогда КонецЕсли;
КонецПроцедуры"#
        );
        let d = crate::test_utils::check_with_cfe(&src, f.build());
        assert_eq!(
            d.iter().filter(|x| x.code == DiagnosticCode::TypeNameComparedAsText).count(),
            expected,
            "{src}"
        );
    }
}

#[test]
fn a_variable_receiver_does_not_attest_a_copy_by_its_last_type() {
    for (first, second) in [("Писатель", "Читатель"), ("Читатель", "Писатель")]
    {
        let mut f = test_fixture::CfeFixtureBuilder::new("");
        f.add_base_module(
            "Писатель",
            "Процедура ОбработатьАргумент(А) Экспорт\nА = Строка(ТипЗнч(1));\nКонецПроцедуры",
        );
        f.add_base_module(
            "Читатель",
            "Процедура ОбработатьАргумент(Знач А) Экспорт\nКонецПроцедуры",
        );
        let src = format!(
            r#"Процедура Проба(Флаг)
    Фраза = "Д";
    Если Флаг Тогда Исполнитель = {first}; Иначе Исполнитель = {second}; КонецЕсли;
    Исполнитель.ОбработатьАргумент(Фраза);
    Если Строка(ТипЗнч(2)) = Фраза Тогда КонецЕсли;
КонецПроцедуры"#
        );
        let d = crate::test_utils::check_with_cfe(&src, f.build());
        assert_eq!(
            d.iter().filter(|x| x.code == DiagnosticCode::TypeNameComparedAsText).count(),
            0,
            "{src}"
        );
    }
}

#[test]
fn client_form_calls_reach_the_server_declaration() {
    for (param, expected) in [("Знач Арг", 1), ("Арг", 0)] {
        let src = format!(
            r#"#Если Сервер Тогда
&НаСервере
Процедура Принять({param})
    Арг = 1;
КонецПроцедуры
#КонецЕсли
&НаКлиенте
Процедура Проба()
    Фраза = "Число";
    Принять(Фраза);
    Если Строка(ТипЗнч(1)) = Фраза Тогда КонецЕсли;
КонецПроцедуры"#
        );
        let d = crate::test_utils::check_form_with_common_modules(&src, &[]);
        assert_eq!(
            d.iter().filter(|x| x.code == DiagnosticCode::TypeNameComparedAsText).count(),
            expected,
            "{src}"
        );
    }
}

#[test]
fn server_calls_do_not_reach_external_connection_implementations() {
    let xml = r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <CommonModule uuid="00000000-0000-0000-0000-000000000102">
        <Properties><Name>Сервис</Name><Server>true</Server><ExternalConnection>true</ExternalConnection><ServerCall>true</ServerCall></Properties>
    </CommonModule></MetaDataObject>"#;
    for directive in ["НаСервере", "НаКлиенте"] {
        let src = format!(
            r#"&{directive}
Процедура Проба()
    Перем Фраза;
    Фраза = "Число";
    Сервис.Принять(Фраза);
    Если Строка(ТипЗнч(1)) = Фраза Тогда КонецЕсли;
КонецПроцедуры"#
        );
        for (condition, expected) in [("ВнешнееСоединение", 1), ("Не ВнешнееСоединение", 0)]
        {
            let target = format!(
                r#"#Если {condition} Тогда
Процедура Принять(Арг) Экспорт
    Арг = 1;
КонецПроцедуры
#Иначе
Процедура Принять(Знач Арг) Экспорт
КонецПроцедуры
#КонецЕсли"#
            );
            let d = crate::test_utils::check_form_with_common_modules(
                &src,
                &[("Сервис", &target, xml)],
            );
            assert_eq!(
                d.iter().filter(|x| x.code == DiagnosticCode::TypeNameComparedAsText).count(),
                expected,
                "{src} {target}"
            );
        }
    }
}

#[test]
fn external_parameter_directions_use_the_target_module_environment() {
    for (condition, expected) in [("Сервер", 1), ("Не Сервер", 0)] {
        let mut f = test_fixture::CfeFixtureBuilder::new("");
        let service = format!(
            r#"#Если {condition} Тогда
Процедура Проверить(Знач Арг) Экспорт
КонецПроцедуры
#Иначе
Процедура Проверить(Арг) Экспорт
    Арг = 1;
КонецПроцедуры
#КонецЕсли"#
        );
        f.add_base_module("СервисПроверки", &service);
        let src = r#"Процедура Проба()
    Фраза = "Д";
    СервисПроверки.Проверить(Фраза);
    Если Строка(ТипЗнч(1)) = Фраза Тогда КонецЕсли;
КонецПроцедуры"#;
        let d = crate::test_utils::check_with_cfe(src, f.build());
        assert_eq!(
            d.iter().filter(|x| x.code == DiagnosticCode::TypeNameComparedAsText).count(),
            expected,
            "{condition}"
        );
    }
}

#[test]
fn a_compiled_safe_tail_hides_the_failed_assignment_from_the_handler() {
    for (tail, expected) in [("Хвост = 1;", 1), ("Хвост = 1 / Делитель;", 0)] {
        let src = format!(
            r#"Процедура Проба(Делитель)
    Перем Фраза;
    Фраза = "Число";
    Попытка
#Если Клиент Тогда
        Фраза = 1 / Делитель;
        {tail}
#КонецЕсли
    Исключение
        Если Строка(ТипЗнч(1)) = Фраза Тогда КонецЕсли;
    КонецПопытки;
КонецПроцедуры"#
        );
        let elsif =
            src.replace("#Если Клиент Тогда", "#Если Сервер Тогда\n#ИначеЕсли Клиент Тогда");
        let with_else = src.replace("#Если Клиент Тогда", "#Если Сервер Тогда\n#Иначе");
        let outside =
            with_else.replace(&format!("{tail}\n#КонецЕсли"), &format!("\n#КонецЕсли\n{tail}"));
        for variant in [src, elsif, with_else, outside] {
            assert_eq!(managed_application_count(&variant), expected, "{variant}");
        }
    }
}

#[test]
fn enclosing_directives_constrain_the_infobase_mode() {
    for (outer, inner, expected) in [
        ("Не Сервер", "Сервер", 0),
        ("Сервер", "Не Сервер", 0),
        ("Сервер", "Сервер", 1),
        ("Не Сервер", "Не Сервер", 1),
    ] {
        let src = format!(
            r#"#Если {outer} Тогда
Процедура Проба()
#Если {inner} Тогда
    Ответ = СтрНачинаетсяС(Строка(ТипЗнч(1)), "Ч");
#КонецЕсли
КонецПроцедуры
#КонецЕсли"#
        );
        assert_eq!(managed_application_count(&src), expected, "{src}");
    }
}

#[test]
fn by_value_variants_cover_both_infobase_modes() {
    for (param, expected) in [("Знач Арг", 1), ("Арг", 0)] {
        let src = format!(
            r#"#Если Сервер Тогда
Процедура Принять({param})
КонецПроцедуры
#Иначе
Процедура Принять(Знач Арг)
КонецПроцедуры
#КонецЕсли
Процедура Проба()
    Перем Фраза;
    Фраза = "Число";
    Принять(Фраза);
    Если Строка(ТипЗнч(1)) = Фраза Тогда КонецЕсли;
КонецПроцедуры"#
        );
        assert_eq!(managed_application_count(&src), expected, "{src}");
        let restricted = src.replace(
            "    Принять(Фраза);",
            "#Если Не Сервер Тогда\n    Принять(Фраза);\n#КонецЕсли",
        );
        assert_eq!(managed_application_count(&restricted), 1, "{restricted}");
    }
}

#[test]
fn manager_calls_preserve_the_exported_parameter_direction() {
    let path = "CommonModules/Проба/Ext/Module.bsl";
    let src = r#"Процедура Тест()
    Перем Фраза;
    Фраза = "Число";
    Справочники.Товары.ПринятьКопию(Фраза);
    Если Строка(ТипЗнч(1)) = Фраза Тогда КонецЕсли;
КонецПроцедуры"#;
    for (param, expected) in [("Знач Арг", 1), ("Арг", 0)] {
        let method = format!(
            r#"#Если Сервер Тогда
Процедура ПринятьКопию({param}) Экспорт
    Арг = 1;
КонецПроцедуры
#Иначе
Процедура ПринятьКопию(Арг) Экспорт
    Арг = 2;
КонецПроцедуры
#КонецЕсли"#
        );
        let files = [
            (
                "Configuration.xml",
                r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
                <Configuration uuid="00000000-0000-0000-0000-000000000001"><Properties><Name>Тест</Name></Properties>
                <ChildObjects><Catalog>Товары</Catalog><CommonModule>Проба</CommonModule></ChildObjects></Configuration></MetaDataObject>"#,
            ),
            (
                "Catalogs/Товары.xml",
                r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
                <Catalog uuid="00000000-0000-0000-0000-000000000002"><Properties><Name>Товары</Name></Properties></Catalog></MetaDataObject>"#,
            ),
            (
                "CommonModules/Проба.xml",
                r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
                <CommonModule uuid="00000000-0000-0000-0000-000000000003"><Properties><Name>Проба</Name><Server>true</Server></Properties></CommonModule></MetaDataObject>"#,
            ),
            (path, src),
            ("Catalogs/Товары/Ext/ManagerModule.bsl", method.as_str()),
        ];
        let local = src.replace("Справочники.Товары.", "Менеджер = Справочники.Товары; Менеджер.");
        for variant in [src, local.as_str()] {
            let mut files = files;
            files.iter_mut().find(|(name, _)| *name == path).unwrap().1 = variant;
            let d = crate::test_utils::check_config_files_with_unreadable(&files, path, &[]);
            assert_eq!(
                d.iter().filter(|x| x.code == DiagnosticCode::TypeNameComparedAsText).count(),
                expected,
                "{param}: {variant}"
            );
        }
    }
}

#[test]
fn calls_within_one_client_use_that_clients_signature() {
    let xml = r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <CommonModule uuid="00000000-0000-0000-0000-000000000103">
        <Properties><Name>Клиентский</Name><Server>false</Server>
        <ClientManagedApplication>true</ClientManagedApplication><ServerCall>false</ServerCall></Properties>
    </CommonModule></MetaDataObject>"#;
    let target = r#"#Если ТонкийКлиент Тогда
Процедура Принять(Знач Арг) Экспорт
КонецПроцедуры
#Иначе
Процедура Принять(Арг) Экспорт
    Арг = 1;
КонецПроцедуры
#КонецЕсли"#;
    for (condition, expected) in [("ТонкийКлиент", 1), ("Клиент", 0)] {
        let src = format!(
            r#"&НаКлиенте
Процедура Проба()
    Перем Фраза;
#Если {condition} Тогда
    Фраза = "Число";
    Клиентский.Принять(Фраза);
    Если Строка(ТипЗнч(1)) = Фраза Тогда КонецЕсли;
#КонецЕсли
КонецПроцедуры"#
        );
        let d =
            crate::test_utils::check_form_with_common_modules(&src, &[("Клиентский", target, xml)]);
        assert_eq!(
            d.iter().filter(|x| x.code == DiagnosticCode::TypeNameComparedAsText).count(),
            expected,
            "{condition}"
        );
    }
}

#[test]
fn server_mode_is_consistent_across_preprocessor_directives() {
    for (condition, expected) in [("Не Сервер", 1), ("Сервер", 0), ("Клиент", 0)]
    {
        let src = format!(
            r#"Процедура Проба(Вход)
    Перем Фраза;
#Если Не Сервер Тогда
    Фраза = "Число";
#Иначе
    Фраза = Вход;
#КонецЕсли
#Если {condition} Тогда
    Если Строка(ТипЗнч(1)) = Фраза Тогда КонецЕсли;
#КонецЕсли
КонецПроцедуры"#
        );
        assert_eq!(managed_application_count(&src), expected, "{src}");
    }
}

#[test]
fn dead_search_does_not_depend_on_the_number_of_compilations() {
    let src = "Процедура Проба()\nВозврат;\nОтвет = СтрНачинаетсяС(Строка(ТипЗнч(1)), \"Ч\");\nКонецПроцедуры";
    let other = src.replace("Возврат;", "#Если ТонкийКлиент Тогда\nА = 1;\n#КонецЕсли\nВозврат;");
    assert_eq!([managed_application_count(src), managed_application_count(&other)], [0, 0]);
}

#[test]
fn effective_form_context_follows_the_spliced_method() {
    check_paired_form_context(None);
}

#[test]
fn weaving_form_context_follows_the_intercepted_method() {
    for hook in ["После", "Перед", "Вместо"] {
        check_paired_form_context(Some(hook));
    }
}

fn check_paired_form_context(hook: Option<&str>) {
    let path = "CommonForms/Форма1/Ext/Form/Module.bsl";
    for (directive, member, expected) in [
        ("НаСервереБезКонтекста", "Заголовок", 1),
        ("НаСервере", "Заголовок", 0),
        ("НаСервере", "Фраза", 0),
        ("НаСервере", "Локальная", 1),
        ("НаСервереБезКонтекста", "Фраза", 1),
    ] {
        let mut f = test_fixture::CfeFixtureBuilder::new("");
        f.add_extension("Own", "");
        let src = match hook {
            Some(hook) => format!(
                r#"&{hook}("Test")
Процедура Changed()
    Заголовок = "Число";
    Если Строка(ТипЗнч(1)) = Заголовок Тогда КонецЕсли;
КонецПроцедуры"#
            ),
            None => format!(
                r#"&{directive}
&ИзменениеИКонтроль("Test")
Процедура Changed()
#Вставка
    Заголовок = "Число";
    Если Строка(ТипЗнч(1)) = Заголовок Тогда КонецЕсли;
#КонецВставки
КонецПроцедуры"#
            ),
        };
        let mut src = src.replace("Заголовок", member);
        if directive == "НаСервере" {
            src = src.replace("    Если", "    ЭтаФорма.Фраза = Строка(ТипЗнч(2));\n    Если");
        }
        let d = check_cfe_at_with_db(
            path,
            &src,
            f.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |f| {
                for (label, root) in f.config_paths() {
                    let p = root.join("CommonForms/Форма1/Ext/Form.xml");
                    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                    let fields = if label.is_some() {
                        "<BaseForm/>"
                    } else {
                        r#"<Attributes><Attribute name="Фраза" id="1"/></Attributes>"#
                    };
                    std::fs::write(p, format!(r#"<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.20">{fields}</Form>"#)).unwrap();
                }
                let p = f.root().join(path);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(p, format!("&{directive}\nПроцедура Test()\nКонецПроцедуры"))
                    .unwrap();
            },
            |db, ctx| {
                if hook.is_some() {
                    assert!(ide_db::weaving_target(db, ctx.file_id).is_some());
                } else {
                    assert!(ide_db::effective_target(db, ctx.file_id).is_some());
                }
                crate::file_diagnostics(db, ctx.file_id, ctx.config)
            },
        );
        assert_eq!(
            d.iter().filter(|x| x.code == DiagnosticCode::TypeNameComparedAsText).count(),
            expected,
            "{directive} {hook:?} {member}"
        );
    }
}

#[test]
fn only_compiled_parameter_directions_can_prove_a_copy() {
    for (first, second, expected) in [("Знач Арг", "Арг", 0), ("Арг", "Знач Арг", 1)]
    {
        let src = format!(
            r#"#Если Не Клиент Тогда
Процедура ПодменитьФразу({first})
КонецПроцедуры
#Иначе
Процедура ПодменитьФразу({second})
    Арг = Строка(ТипЗнч(1));
КонецПроцедуры
#КонецЕсли
Процедура Проба()
    Фраза = "Д";
    ПодменитьФразу(Фраза);
    Если Строка(ТипЗнч(2)) = Фраза Тогда КонецЕсли;
КонецПроцедуры"#
        );
        assert_eq!(managed_application_count(&src), expected, "{src}");
        let mixed = src.replace("Не Клиент", "Не ТонкийКлиент");
        assert_eq!(managed_application_count(&mixed), 0);
        let thin = mixed.replace("    Фраза =", "#Если ТонкийКлиент Тогда\n    Фраза =") + "\n";
        let thin =
            thin.replace("КонецЕсли;\nКонецПроцедуры", "КонецЕсли;\n#КонецЕсли\nКонецПроцедуры");
        assert_eq!(managed_application_count(&thin), expected, "{thin}");
    }
}

#[test]
fn an_excluded_unresolved_jump_cannot_suppress_a_local_proof() {
    let src = r#"Процедура Проба()
#Если Не Клиент Тогда
    Перейти ~НетМетки;
#КонецЕсли
    Фраза = "Д";
    Если Строка(ТипЗнч(1)) = Фраза Тогда КонецЕсли;
КонецПроцедуры"#;
    assert_eq!(managed_application_count(src), 1);
    assert_eq!(managed_application_count(&src.replace("Не Клиент", "Клиент")), 0);
}

#[test]
fn a_torn_leading_operand_is_part_of_the_header() {
    for (start, end, close) in [
        ("Если", "Тогда", "КонецЕсли"),
        ("Если Ложь Тогда ИначеЕсли", "Тогда", "КонецЕсли"),
        ("Пока", "Цикл", "КонецЦикла"),
    ] {
        let src = format!(
            r#"Процедура Проба()
{start}
#Если Не ВнешнееСоединение Тогда
    "Тип: " +
#КонецЕсли
    Строка(ТипЗнч(1)) = НСтр("ru='Число'") {end}
{close};
КонецПроцедуры"#
        );
        assert_eq!(managed_application_count(&src), 0, "{src}");
    }
}

#[test]
fn a_torn_group_starting_outside_the_method_covers_its_first_statements() {
    let src = r#"#Если ВнешнееСоединение Тогда
Процедура Проба()
    Ответ = СтрНачинаетсяС(Строка(ТипЗнч(1)), "Ч");
#Иначе
Процедура Проба()
    Ответ = Ложь;
#КонецЕсли
    Б = 1;
КонецПроцедуры"#;
    assert_eq!(managed_application_count(src), 0);
    let shared = src.replace("Б = 1;", "Если Строка(ТипЗнч(2)) = \"Д\" Тогда КонецЕсли;");
    assert_eq!(managed_application_count(&shared), 1);
}

#[test]
fn a_torn_global_export_can_shadow_a_platform_call() {
    let global = r#"#Если Клиент Тогда
Функция Другая(А, Б) Экспорт
#Иначе
Функция СтрНачинаетсяС(А, Б) Экспорт
#КонецЕсли
Возврат Ложь;
КонецФункции"#;
    let src = text_of(r#"Ответ = СтрНачинаетсяС(Строка(ТипЗнч(1)), "Ч");"#);
    for (export, expected) in [(" Экспорт", 0), ("", 1)] {
        let mut f = test_fixture::CfeFixtureBuilder::new("");
        let module = global.replace(" Экспорт", export);
        f.add_base_module_global("Глобальный", &module);
        let application = test_fixture::CfeFixtureBuilder::new("").build();
        let path = application.root().join("Ext/ManagedApplicationModule.bsl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, module.replace("Клиент", "ВнешнееСоединение")).unwrap();
        for fixture in [f.build(), application] {
            let d = crate::test_utils::check_with_cfe(&src, fixture);
            assert_eq!(
                d.iter().filter(|x| x.code == DiagnosticCode::TypeNameComparedAsText).count(),
                expected,
                "{export}"
            );
        }
    }
}

#[test]
fn an_external_connection_export_does_not_own_a_client_local() {
    let path = "Ext/ManagedApplicationModule.bsl";
    let src = text_of(
        r#"Фраза = "Число";
Если Строка(ТипЗнч(1)) = Фраза Тогда КонецЕсли;"#,
    );
    let files = [
        (
            "Configuration.xml",
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10"><Configuration uuid="00000000-0000-0000-0000-000000000001"><Properties><Name>Test</Name></Properties></Configuration></MetaDataObject>"#,
        ),
        (path, src.as_str()),
        ("Ext/ExternalConnectionModule.bsl", "Перем Фраза Экспорт;"),
    ];
    let counts = [2, 3].map(|n| {
        crate::test_utils::check_config_files(&files[..n], path)
            .iter()
            .filter(|d| d.code == DiagnosticCode::TypeNameComparedAsText)
            .count()
    });
    assert_eq!(counts, [1, 1]);
}

#[test]
fn a_torn_signature_does_not_attest_a_copy() {
    let src = r#"#Если ВнешнееСоединение Тогда
Процедура Подменить(Знач Арг)
#Иначе
Процедура Подменить(Арг)
#КонецЕсли
    Арг = Строка(ТипЗнч(1));
КонецПроцедуры
Процедура Проба()
    Фраза = "Д";
    Подменить(Фраза);
    Если Строка(ТипЗнч(2)) = Фраза Тогда КонецЕсли;
КонецПроцедуры"#;
    assert_eq!(managed_application_count(src), 0);
    assert_eq!(managed_application_count(&src.replace("Подменить(Фраза);", "")), 1);
    let hidden =
        src.replace("Подменить(Знач Арг)", "Другая(Знач Арг)").replace("Подменить", "СтрДлина");
    assert_eq!(managed_application_count(&hidden), 0);
}

#[test]
fn a_torn_signature_can_shadow_a_platform_call() {
    let src = r#"#Если ВнешнееСоединение Тогда
Функция ДругойТест(А, Б)
#Иначе
Функция СтрНачинаетсяС(А, Б)
#КонецЕсли
    Возврат Ложь;
КонецФункции
Процедура Проба()
    Ответ = СтрНачинаетсяС(Строка(ТипЗнч(1)), "Ч");
КонецПроцедуры"#;
    assert_eq!(managed_application_count(src), 0);
    assert_eq!(
        managed_application_count(&src.replace("Функция СтрНачинаетсяС", "Функция Иная")),
        1
    );
}

const NESTED_TORN_CONDITION: &str = r#"Если Ложь
#Если ВнешнееСоединение Тогда
    Или Ложь
#Иначе
    Или Истина
#КонецЕсли
    Или Ложь Тогда
    А = 1;
КонецЕсли;"#;

#[test]
fn a_torn_inner_condition_keeps_the_outer_header() {
    for (start, end, close) in [
        ("Если", "Тогда", "КонецЕсли"),
        ("Если Ложь Тогда ИначеЕсли", "Тогда", "КонецЕсли"),
        ("Пока", "Цикл", "КонецЦикла"),
    ] {
        let src = format!(
            r#"Процедура Проба()
    {start} Строка(ТипЗнч(1)) = "Число" {end}
        {NESTED_TORN_CONDITION}
    {close};
КонецПроцедуры"#
        );
        assert_eq!(managed_application_count(&src), 1, "{src}");
    }
}

#[test]
fn a_torn_condition_does_not_revive_a_dead_search() {
    for (exit, expected) in [("Возврат;", 0), ("ВызватьИсключение 1;", 0), ("", 1)]
    {
        let src = format!(
            r#"Процедура Проба()
    {NESTED_TORN_CONDITION}
    {exit}
    Ответ = СтрНачинаетсяС(Строка(ТипЗнч(1)), "Ч");
КонецПроцедуры"#
        );
        assert_eq!(managed_application_count(&src), expected, "{src}");
    }
}

#[test]
fn a_torn_condition_can_hide_a_rebinding_call() {
    let src = r#"Функция Подменить(Арг)
    Арг = Строка(ТипЗнч(1));
    Возврат Истина;
КонецФункции
Процедура Проба()
    Фраза = "Д";
    Если Ложь
#Если ВнешнееСоединение Тогда
        Или Ложь
#Иначе
        Или Подменить(Фраза)
#КонецЕсли
        Или Ложь Тогда
        А = 1;
    КонецЕсли;
    Если Строка(ТипЗнч(2)) = Фраза Тогда КонецЕсли;
КонецПроцедуры"#;
    assert_eq!(managed_application_count(src), 0);
    let separate = format!("{src}\nПроцедура Другой()\nЕсли Строка(ТипЗнч(1)) = \"Д\" Тогда КонецЕсли;\nКонецПроцедуры");
    assert_eq!(managed_application_count(&separate), 1);
    let direct = src.replace("= Фраза Тогда", "= \"Д\" Тогда");
    assert_eq!(managed_application_count(&direct), 1);
    let torn_search =
        src.replace("Или Ложь\n#Иначе", "Или СтрНачинаетсяС(Строка(ТипЗнч(1)), \"Ч\")\n#Иначе");
    assert_eq!(managed_application_count(&torn_search), 0);
}

#[test]
fn jumps_use_only_the_label_compiled_in_the_same_environment() {
    for (first, second, expected) in [
        ("Счет = 1;", "Фраза = Строка(ТипЗнч(1));", 0),
        ("Фраза = Строка(ТипЗнч(1));", "Счет = 1;", 1),
    ] {
        let src = format!(
            r#"Процедура Проба()
    Перем Фраза;
    Фраза = "Д";
    Перейти ~Цель;
#Если Не Клиент Тогда
~Цель:
    {first}
#Иначе
~Цель:
    {second}
#КонецЕсли
    Если Строка(ТипЗнч(2)) = Фраза Тогда КонецЕсли;
КонецПроцедуры"#
        );
        assert_eq!(managed_application_count(&src), expected, "{src}");
    }
}

#[test]
fn repeated_comparisons_after_by_value_calls_share_the_same_definition() {
    let body = format!(
        "Фраза = \"Д\";\n{}{}",
        "Длина = СтрДлина(Фраза);\n".repeat(100),
        "Совпало = (Строка(ТипЗнч(Значение)) = Фраза);\n".repeat(100)
    );
    assert_eq!(run(&body).len(), 100);
}

#[test]
fn paired_module_respects_the_compilation_environment() {
    for (condition, expected) in [("Не Клиент", 0), ("Клиент", 1)] {
        let src = format!("Процедура Проба()\n#Если {condition} Тогда\nОтвет = СтрНачинаетсяС(Строка(ТипЗнч(1)), \"Д\");\n#КонецЕсли\nКонецПроцедуры");
        assert_eq!(managed_application_count(&src), expected);
        assert_eq!(paired_application_count(&src), expected);
    }
    for condition in ["МобильныйКлиент", "ТолстыйКлиентОбычноеПриложение", "ВебКлиент"]
    {
        let src = format!("Процедура Проба()\n#Если {condition} Тогда\nОтвет = СтрНачинаетсяС(Строка(ТипЗнч(1)), \"Д\");\n#КонецЕсли\nКонецПроцедуры");
        assert_eq!(paired_application_count(&src), managed_application_count(&src), "{condition}");
    }
}

#[test]
fn assignments_and_reads_must_share_a_compilation_environment() {
    for (condition, expected) in [("ТонкийКлиент", 1), ("Не ТонкийКлиент", 0), ("Клиент", 0)]
    {
        let src = format!(
            r#"Процедура Проба(Вход)
Перем Фраза;
#Если ТонкийКлиент Тогда
    Фраза = "Д";
#Иначе
    Фраза = Вход;
#КонецЕсли
#Если {condition} Тогда
    Если Строка(ТипЗнч(1)) = Фраза Тогда КонецЕсли;
#КонецЕсли
КонецПроцедуры"#
        );
        assert_eq!(managed_application_count(&src), expected, "{condition}");
        assert_eq!(paired_application_count(&src), expected, "{condition}");
    }
}

#[test]
fn only_compiled_definitions_reach_a_preprocessor_join() {
    for (condition, server, client, expected) in [
        ("Сервер", "\"А\"", "\"Б\"", 1),
        ("Сервер И Не Сервер", "Вход", "\"Б\"", 1),
        ("Сервер И Не Сервер", "\"А\"", "Вход", 0),
    ] {
        let src = format!(
            r#"Процедура Проба(Вход)
    Перем Фраза;
#Если {condition} Тогда
    Фраза = {server};
#Иначе
    Фраза = {client};
#КонецЕсли
    Если Строка(ТипЗнч(1)) = Фраза Тогда КонецЕсли;
КонецПроцедуры"#
        );
        assert_eq!(managed_application_count(&src), expected, "{src}");
    }
}

#[test]
fn excluded_loop_bindings_and_calls_do_not_reach_a_comparison() {
    for stmt in
        ["Для Каждого Фраза Из Вход Цикл КонецЦикла;", "Изменить(Фраза);", "Выполнить Вход;"]
    {
        let src = format!(
            r#"Процедура Проба(Вход)
    Перем Фраза;
#Если Сервер И Не Сервер Тогда
    {stmt}
#Иначе
    Фраза = "Б";
#КонецЕсли
    Если Строка(ТипЗнч(1)) = Фраза Тогда КонецЕсли;
КонецПроцедуры"#
        );
        assert_eq!(managed_application_count(&src), 1, "{src}");
    }
}

#[test]
fn context_dependent_case_folding_cannot_split_a_write_from_a_read() {
    for (writes, expected) in
        [("οσ = \"Д\"; ΟΣ = Значение;", 0), ("ΟΣ = \"Д\";", 1), ("οσ = \"Д\"; Изменить(ΟΣ);", 0)]
    {
        for name in ["ΟΣ", "οσ"] {
            let src = format!("{writes} Если {NAME} = {name} Тогда КонецЕсли;");
            assert_eq!(run(&src).len(), expected, "{src}");
        }
    }
}

#[test]
fn distinct_implicit_locals_can_share_a_lowercase_spelling() {
    for (first, second) in [("ος", "ΟΣ"), ("ΟΣ", "ος")] {
        assert_anchors(
            &format!(
                "{first} = Значение; {second} = \"Б\"; Если {NAME} = {second} Тогда КонецЕсли;"
            ),
            &[NAME],
        );
    }
}

fn interceptor_count(base: &str, src: &str) -> usize {
    let mut f = test_fixture::CfeFixtureBuilder::new("");
    f.add_base_module("Caller", base).add_extension("Own", "");
    let d = check_cfe_at_with_db(
        "CommonModules/Caller/Ext/Module.bsl",
        src,
        f.build(),
        &[],
        crate::DiagnosticsConfig::all_enabled(),
        |_| {},
        |db, ctx| {
            assert!(ide_db::weaving_target(db, ctx.file_id).is_some());
            crate::file_diagnostics(db, ctx.file_id, ctx.config)
        },
    );
    d.iter().filter(|d| d.code == DiagnosticCode::TypeNameComparedAsText).count()
}

#[test]
fn proceed_result_does_not_attest_a_platform_descriptor() {
    let base = "Функция ТипЗнч(А)\nВозврат \"Д\";\nКонецФункции\n\
        Функция Test() Экспорт\nВозврат ТипЗнч(1);\nКонецФункции";
    let src = r#"&Вместо("Test")
Функция Changed()
    Возврат СтрНачинаетсяС(Строка(ПродолжитьВызов()), "Д");
КонецФункции"#;
    assert_eq!(interceptor_count(base, src), 0);
}

#[test]
fn proceed_uses_the_base_parameter_direction() {
    for (param, args, expected) in [
        ("А", "Фраза", 0),
        ("Знач А", "Фраза", 1),
        ("Б, А", "1, Фраза", 0),
        ("Б, Знач А", "1, Фраза", 1),
    ] {
        let base =
            format!("Процедура Test({param}) Экспорт\nА = Строка(ТипЗнч(1));\nКонецПроцедуры");
        let src = format!(
            r#"&Вместо("Test")
Процедура Changed({param})
    Фраза = "Д";
    ПродолжитьВызов({args});
    Если Строка(ТипЗнч(2)) = Фраза Тогда КонецЕсли;
КонецПроцедуры"#
        );
        assert_eq!(interceptor_count(&base, &src), expected, "{param}");
    }
}

#[test]
fn a_later_loop_binding_does_not_change_module_code_locals() {
    for header in ["Для Фраза = 1 По 2", "Для Каждого Фраза Из Коллекция"]
    {
        let src = format!(
            r#"Фраза = "Д";
Если Строка(ТипЗнч(1)) = Фраза Тогда КонецЕсли;
{header} Цикл
    Если Строка(ТипЗнч(2)) = Фраза Тогда КонецЕсли;
КонецЦикла;"#
        );
        assert_eq!(managed_application_count(&src), 1, "{header}");
    }
}

#[test]
fn a_conditional_module_declaration_is_not_a_local() {
    let src = r#"#Если Клиент Тогда
Перем Фраза;
#КонецЕсли
Процедура Сменить()
    Фраза = Строка(ТипЗнч(1));
КонецПроцедуры
Фраза = "Д";
Сменить();
Если Строка(ТипЗнч(2)) = Фраза Тогда КонецЕсли;"#;
    assert_eq!(managed_application_count(src), 0);
}

#[test]
fn a_by_reference_parameter_can_alias_another_write() {
    for (mode, expected) in [("", 0), ("Знач ", 1)] {
        let src = format!(
            r#"Процедура Проверить({mode}А, Б)
    А = "Д";
    Б = Строка(ТипЗнч(1));
    Если Строка(ТипЗнч(2)) = А Тогда КонецЕсли;
КонецПроцедуры
Процедура ВызватьПроверку() Экспорт
    Х = 1;
    Проверить(Х, Х);
КонецПроцедуры"#
        );
        assert_eq!(run_module(&src).len(), expected, "{src}");
    }
}

#[test]
fn module_variable_named_like_a_builtin_is_not_local() {
    for name in ["Формат", "strLEN", "Фраза"] {
        for (declaration, expected) in [(format!("Перем {name};"), 0), (String::new(), 1)] {
            let src = format!(
                r#"{declaration}
Процедура Сменить(Вход)
    {name} = Вход;
КонецПроцедуры
Процедура Проба(О)
    {name} = "Д";
    Сменить(О);
    Если Строка(ТипЗнч(О)) = {name} Тогда КонецЕсли;
КонецПроцедуры"#
            );
            assert_eq!(managed_application_count(&src), expected, "{src}");
        }
    }
}

#[test]
fn a_shared_tail_must_fit_the_depth_limit_on_both_branches() {
    let mut init = String::from("П0 = \"Д\";\n");
    for i in 1..=15 {
        init.push_str(&format!("П{i} = П{};\n", i - 1));
    }
    let counts = [(1, 15), (15, 1), (1, 14), (14, 1)].map(|(a, b)| {
        run(&format!(
            "{init}Если Значение Тогда Фраза = П{a}; Иначе Фраза = П{b}; КонецЕсли;\n\
            Если {NAME} = Фраза Тогда КонецЕсли;"
        ))
        .len()
    });
    assert_eq!(counts, [0, 0, 1, 1]);
}

#[test]
fn unknown_receiver_does_not_prove_platform_calls() {
    let source = text_of(&format!("Если {NAME} = \"Д\" Тогда КонецЕсли;"));
    let code = DiagnosticCode::TypeNameComparedAsText;
    assert!(crate::test_utils::check_diagnostics_for(&source, code).is_empty());
    assert_eq!(run_module(&source).len(), 1);
}

#[test]
fn a_prefix_is_never_transferred_as_the_whole_name() {
    assert_anchors(r#"П = Лев(Строка(ТипЗнч(1)), 1); Если П = "Ч" Тогда КонецЕсли;"#, &[]);
}

#[test]
fn prefix_is_immediate() {
    let prefix = format!("Лев({NAME}, 1)");
    assert_anchors(&format!("Если \"Д\" <> {prefix} Тогда КонецЕсли;"), &[&prefix]);
    let computed = "Лев(Имя, СтрДлина(Фраза))";
    assert_anchors(
        &format!("Имя = {NAME}; Фраза = \"Д\";\nЕсли {computed} = Фраза Тогда КонецЕсли;"),
        &[computed],
    );
    assert_anchors(&format!("Если {NAME} = \"Д\" Тогда КонецЕсли;"), &[NAME]);
    assert_anchors(&format!("П = {prefix}; Если П = \"Д\" Тогда КонецЕсли;"), &[]);
    for condition in [
        format!("ВРег({prefix}) = \"Д\""),
        format!("Прав({NAME}, 1) = \"Д\""),
        format!("{prefix} > \"Д\""),
        format!("{prefix} = Значение"),
        format!("Лев({prefix}, 1) = \"Д\""),
        format!("Найти({prefix}, \"Д\") > 0"),
        format!("СтрНачинаетсяС({prefix}, \"Д\")"),
        "Лев(\"Д\", 1) = \"Д\"".to_owned(),
    ] {
        assert_anchors(&format!("Если {condition} Тогда КонецЕсли;"), &[]);
    }
}

#[test]
fn type_name_compared_with_a_variable_assigned_only_a_literal_is_flagged() {
    let body = "    Фраза = \"Внешняя обработка объект\";\n    Имя = Строка(ТипЗнч(Объект));\n    Если Лев(Имя, СтрДлина(Фраза)) = Фраза Тогда\n    КонецЕсли;";
    let d = run(body);
    assert_eq!(d.len(), 1, "{d:?}");
}

#[test]
fn a_prefix_of_the_type_name_is_flagged() {
    let d = run("    Если Лев(Строка(ТипЗнч(Объект)), 8) = \"Документ\" Тогда\n    КонецЕсли;");
    assert_eq!(d.len(), 1, "{d:?}");
    let body = "    Имя = Строка(ТипЗнч(Объект));\n    Если Лев(Имя, 24) = \"Внешняя обработка объект\" Тогда\n    КонецЕсли;";
    let d = run(body);
    assert_eq!(d.len(), 1, "{d:?}");
    let d = run("    If Left(String(TypeOf(Object)), 8) = \"Document\" Then\n    EndIf;");
    assert_eq!(d.len(), 1, "{d:?}");
}

#[test]
fn a_torn_global_header_with_shared_export_shadows_a_platform_call() {
    let global = r#"#Если Клиент Тогда
Функция Другая(А, Б)
#Иначе
Функция СтрНачинаетсяС(А, Б)
#КонецЕсли
Экспорт
Возврат Ложь;
КонецФункции"#;
    let src = text_of(r#"Ответ = СтрНачинаетсяС(Строка(ТипЗнч(1)), "Ч");"#);
    let mut f = test_fixture::CfeFixtureBuilder::new("");
    f.add_base_module_global("Глобальный", global);
    let d = crate::test_utils::check_with_cfe(&src, f.build());
    assert_eq!(
        d.iter().filter(|x| x.code == DiagnosticCode::TypeNameComparedAsText).count(),
        0,
        "shared Export after #EndIf exports the omitted alternative too: {d:?}"
    );
}

#[test]
fn dead_try_handler_search_is_consistent_with_and_without_unrelated_return() {
    let without_return = concat!(
        "Процедура Проба(Объект)\n",
        "    Попытка\n",
        "        А = 1;\n",
        "    Исключение\n",
        "        Если СтрНачинаетсяС(Строка(ТипЗнч(Объект)), \"Документ\") Тогда\n",
        "        КонецЕсли;\n",
        "    КонецПопытки;\n",
        "КонецПроцедуры\n",
    );
    let with_return = concat!(
        "Процедура Проба(Объект, Флаг)\n",
        "    Попытка\n",
        "        А = 1;\n",
        "    Исключение\n",
        "        Если СтрНачинаетсяС(Строка(ТипЗнч(Объект)), \"Документ\") Тогда\n",
        "        КонецЕсли;\n",
        "    КонецПопытки;\n",
        "    Если Флаг Тогда\n",
        "        Возврат;\n",
        "    КонецЕсли;\n",
        "КонецПроцедуры\n",
    );
    assert_eq!(
        run_module(without_return).len(),
        run_module(with_return).len(),
        "dead try handler must not depend on an unrelated return elsewhere in the method"
    );
}

#[test]
fn implicit_local_named_like_a_builtin_in_common_module_is_proven() {
    assert_anchors(
        &format!("Формат = \"Документ\";\nЕсли {NAME} = Формат Тогда КонецЕсли;"),
        &[NAME],
    );
}

#[test]
fn combined_forms_and_edge_boundaries() {
    let wrapped_prefix = format!("Лев(ВРег({NAME}), 8)");
    assert_anchors(
        &format!("Если {wrapped_prefix} = НСтр(\"ru='ДОКУМЕНТ'\") Тогда КонецЕсли;"),
        &[&wrapped_prefix],
    );
    assert_anchors(
        &format!("Если НСтр(\"ru='ДОКУМЕНТ'\") <> {wrapped_prefix} Тогда КонецЕсли;"),
        &[&wrapped_prefix],
    );
    assert_anchors(&format!("Если ВРег(НСтр(\"ru='Документ'\")) = {NAME} Тогда КонецЕсли;"), &[]);
    assert_anchors(&format!("Если СтрНайти({NAME}, \"Документ\") > 0 Тогда КонецЕсли;"), &[]);
    let pred = format!("СтрНачинаетсяС({NAME}, \"Д\")");
    assert_anchors(&format!("Если {pred} = \"Истина\" Тогда КонецЕсли;"), &[&pred]);
    assert_anchors(
        &format!("Если Найти({NAME}, \"Д\") > (0) Тогда КонецЕсли;"),
        &[&format!("Найти({NAME}, \"Д\")")],
    );
    assert_anchors(&format!("Если ({NAME}) = (\"Д\") Тогда КонецЕсли;"), &[NAME]);
    assert_anchors(
        &format!("Если Найти({NAME}, \"Д\") > 0 И Найти({NAME}, \"О\") > 0 Тогда КонецЕсли;"),
        &[&format!("Найти({NAME}, \"Д\")"), &format!("Найти({NAME}, \"О\")")],
    );
    assert_anchors(
        &format!("Если Найти({NAME}, \"Д\") = Найти({NAME}, \"О\") Тогда КонецЕсли;"),
        &[],
    );
    assert_anchors(
        "If StrEndsWith(String(TypeOf(Object)), \"Ref\") Then EndIf;",
        &["StrEndsWith(String(TypeOf(Object)), \"Ref\")"],
    );
    assert_anchors(
        "Если Строка(Тип(\"СправочникСсылка.Номенклатура\")) = \"СправочникСсылка.Номенклатура\" Тогда КонецЕсли;",
        &["Строка(Тип(\"СправочникСсылка.Номенклатура\"))"],
    );
    for invalid_call in [
        format!("Если Лев({NAME}) = \"Д\" Тогда КонецЕсли;"),
        format!("Если Лев({NAME}, ) = \"Д\" Тогда КонецЕсли;"),
        "Если Лев(, 8) = \"Д\" Тогда КонецЕсли;".to_owned(),
        format!("Если Найти({NAME}) > 0 Тогда КонецЕсли;"),
        format!("Если Найти({NAME}, ) > 0 Тогда КонецЕсли;"),
        format!("Если СтрНачинаетсяС({NAME}) Тогда КонецЕсли;"),
        format!("Если СтрНачинаетсяС({NAME}, \"Д\", \"лишний\") Тогда КонецЕсли;"),
        format!("Если {NAME} = НСтр(, \"ru\") Тогда КонецЕсли;"),
        format!("Если {NAME} = НСтр(\"ru='Д'\", \"ru\", \"лишний\") Тогда КонецЕсли;"),
    ] {
        assert_anchors(&invalid_call, &[]);
    }
    assert_anchors(
        "Фраза = \"Д\";\nЕсли СтрНачинаетсяС(Строка(ТипЗнч(ВвестиСтроку(Фраза))), Фраза) Тогда КонецЕсли;",
        &[],
    );
    assert_anchors(
        "Фраза = \"Д\";\nЕсли СтрНачинаетсяС(Строка(ТипЗнч(СтрДлина(Фраза))), Фраза) Тогда КонецЕсли;",
        &["СтрНачинаетсяС(Строка(ТипЗнч(СтрДлина(Фраза))), Фраза)"],
    );
    assert_anchors(
        &format!("Имя = {NAME}; Фраза = \"Д\";\nЕсли Лев(Имя, ВвестиСтроку(Фраза)) = Фраза Тогда КонецЕсли;"),
        &[],
    );
    assert_eq!(
        run_module(&format!(
            "Процедура Проба(Знач Фраза, Объект)\n    Фраза = \"Д\";\n    Если {NAME} = Фраза Тогда\n    КонецЕсли;\nКонецПроцедуры\n"
        ))
        .len(),
        1
    );
    assert_eq!(
        run_module(&format!(
            "Процедура Проба(Знач Фраза, Объект, Флаг)\n    Если Флаг Тогда\n        Фраза = \"Д\";\n    КонецЕсли;\n    Если {NAME} = Фраза Тогда\n    КонецЕсли;\nКонецПроцедуры\n"
        ))
        .len(),
        0
    );
}

// ---- the control: the rule file spells no function and no type ----------------------------

/// The rule decides from the value-origin fact, never from the spelling of a name. This reads
/// the rule's own source and fails when a name list is brought back:
///
/// * a line that is not a comment and not the `MESSAGE` constant may contain no Cyrillic letter
///   (a Russian spelling of a function or a type);
/// * such a line may contain no double quote either, except the empty `lsp_severity_override`
///   of the metadata block (a Latin spelling would get past the first check) - so the file
///   holds no string literal other than the message.
///
/// The rule's tests live in this separate file precisely so that the whole rule file can be
/// scanned, with nothing exempt but its comments and its message.
#[test]
fn the_rule_file_spells_no_function_or_type_name() {
    let source = include_str!("type_name_compared_as_text.rs");
    let mut scanned = 0usize;
    for (number, line) in source.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") || trimmed.starts_with("const MESSAGE: &str = \"") {
            continue;
        }
        scanned += 1;
        let at = number + 1;
        assert!(
            !line.chars().any(|c| ('\u{0400}'..='\u{052F}').contains(&c)),
            "line {at} of the rule file has a Cyrillic letter outside the message and comments: {line}"
        );
        if line.contains('"') {
            assert_eq!(
                trimmed, "lsp_severity_override: \"\",",
                "line {at} of the rule file has a string literal other than the message: {line}"
            );
        }
    }
    assert!(scanned > 30, "the scan saw only {scanned} lines: the control reads the wrong file");
    assert!(
        source.lines().any(|l| l.starts_with("const MESSAGE: &str = \"")),
        "the control no longer finds the message constant"
    );
}
