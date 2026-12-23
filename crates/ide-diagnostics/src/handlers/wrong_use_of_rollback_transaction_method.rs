use crate::define_metadata;
use crate::metadata::*;
use crate::BodyContext;
use crate::{Diagnostic, DiagnosticCode};
use hir::{LocalRange, Name};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Critical,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 1,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
    clean_code_attribute: CleanCodeAttribute::Intentional,
};

pub fn from_hir(
    method_name: &str,
    range: LocalRange,
    ctx: &BodyContext,
) -> Option<Diagnostic<LocalRange>> {
    // A module's own method with this name hides the platform one when it compiles at the call.
    if let Some(first) = ctx.interface_method_named(&Name::new(method_name)) {
        if first_ident_range_in(ctx.root(), range).is_some_and(|callee_range| {
            ctx.user_call_modules().get(&callee_range).is_some_and(|&target_module| {
                target_module == ctx.module_id() || target_module == first.id.module
            })
        }) {
            return None;
        }
    }

    crate::simple_hir_diagnostic(
        DiagnosticCode::WrongUseOfRollbackTransactionMethod,
        "Вызов 'ОтменитьТранзакцию'/'RollbackTransaction' должен находиться в блоке обработки исключений первым оператором",
        range,
        ctx,
    )
}

fn first_ident_range_in(root: &syntax::SyntaxNode, range: LocalRange) -> Option<LocalRange> {
    let span = range.in_root();
    let first = root.token_at_offset(span.start()).right_biased()?;
    std::iter::successors(Some(first), |token| token.next_token())
        .take_while(|token| token.text_range().start() < span.end())
        .find(|token| token.kind() == syntax::SyntaxKind::IDENT)
        .map(|token| LocalRange::of_detached_node(token.text_range()))
}

#[cfg(test)]
mod tests {
    use crate::test_utils::*;
    use crate::DiagnosticCode;
    use expect_test::expect;
    #[test]
    fn test_valid_first_in_except() {
        let code = r#"Процедура Тест()
    НачатьТранзакцию();
    Попытка
        ЗаписатьДанные();
        ЗафиксироватьТранзакцию();
    Исключение
        ОтменитьТранзакцию();
        ВызватьИсключение;
    КонецПопытки;
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::WrongUseOfRollbackTransactionMethod,
            expect![[r#""#]],
        );
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn test_not_first_in_except() {
        let code = r#"Процедура Тест()
    НачатьТранзакцию();
    Попытка
        ЗафиксироватьТранзакцию();
    Исключение
        Сообщить("Ошибка");
        ОтменитьТранзакцию();
    КонецПопытки;
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::WrongUseOfRollbackTransactionMethod,
            expect![[r#"
                WrongUseOfRollbackTransactionMethod @ 7:9..7:30
                  message: Вызов 'ОтменитьТранзакцию'/'RollbackTransaction' должен находиться в блоке обработки исключений первым оператором
                  severity: Critical"#]],
        );
    }

    #[test]
    fn test_any_executable_statement_before_rollback() {
        for before in [
            // The example of the rule's own documentation.
            r#"ЗаписьЖурналаРегистрации("Ошибка", УровеньЖурналаРегистрации.Ошибка,,, Текст);"#,
            "Текст = ИнформацияОбОшибке();",
            "ОбщегоНазначения.Записать(Текст);",
            "Если Отказ Тогда Возврат; КонецЕсли;",
        ] {
            let code = format!(
                r#"Процедура Тест()
    Попытка
        ЗафиксироватьТранзакцию();
    Исключение
        {before}
        ОтменитьТранзакцию();
    КонецПопытки;
КонецПроцедуры"#
            );

            check_diagnostics_snapshot_for(
                &code,
                DiagnosticCode::WrongUseOfRollbackTransactionMethod,
                expect![[r#"
                    WrongUseOfRollbackTransactionMethod @ 6:9..6:30
                      message: Вызов 'ОтменитьТранзакцию'/'RollbackTransaction' должен находиться в блоке обработки исключений первым оператором
                      severity: Critical"#]],
            );
        }
    }

    #[test]
    fn test_comment_and_active_transaction_guard_are_silent() {
        for allowed in [
            "// Сначала откат\n        ОтменитьТранзакцию();",
            "Если ТранзакцияАктивна() Тогда ОтменитьТранзакцию(); КонецЕсли;",
        ] {
            let code = format!(
                r#"Процедура Тест()
    Попытка
        ЗафиксироватьТранзакцию();
    Исключение
        {allowed}
        ВызватьИсключение;
    КонецПопытки;
КонецПроцедуры"#
            );

            check_diagnostics_snapshot_for(
                &code,
                DiagnosticCode::WrongUseOfRollbackTransactionMethod,
                expect![[r#""#]],
            );
        }
    }

    #[test]
    fn test_nested_except_rollback_is_reported_once() {
        check_diagnostics_snapshot_for(
            r#"Процедура Тест()
    Попытка
        Попытка
            Действие();
        Исключение
            Текст = ОписаниеОшибки();
            ОтменитьТранзакцию();
        КонецПопытки;
    Исключение
        ВызватьИсключение;
    КонецПопытки;
КонецПроцедуры"#,
            DiagnosticCode::WrongUseOfRollbackTransactionMethod,
            expect![[r#"
                WrongUseOfRollbackTransactionMethod @ 7:13..7:34
                  message: Вызов 'ОтменитьТранзакцию'/'RollbackTransaction' должен находиться в блоке обработки исключений первым оператором
                  severity: Critical"#]],
        );
    }

    #[test]
    fn test_rollback_in_try_nested_in_inner_except_is_reported_once() {
        check_diagnostics_snapshot_for(
            r#"Процедура Тест()
    Попытка
        Попытка
            Действие();
        Исключение
            Попытка
                Действие();
            Исключение
                Текст = ОписаниеОшибки();
                ОтменитьТранзакцию();
            КонецПопытки;
        КонецПопытки;
    Исключение
        ВызватьИсключение;
    КонецПопытки;
КонецПроцедуры"#,
            DiagnosticCode::WrongUseOfRollbackTransactionMethod,
            expect![[r#"
                WrongUseOfRollbackTransactionMethod @ 10:17..10:38
                  message: Вызов 'ОтменитьТранзакцию'/'RollbackTransaction' должен находиться в блоке обработки исключений первым оператором
                  severity: Critical"#]],
        );
    }

    #[test]
    fn test_own_procedure_with_the_platform_name_is_silent() {
        check_diagnostics_snapshot_for(
            r#"Процедура ОтменитьТранзакцию(Соединение)
    Соединение.ОтменитьТранзакцию();
КонецПроцедуры

Процедура Тест(Соединение)
    Попытка
        Действие();
    Исключение
        Текст = ОписаниеОшибки();
        ОтменитьТранзакцию(Соединение);
    КонецПопытки;
КонецПроцедуры"#,
            DiagnosticCode::WrongUseOfRollbackTransactionMethod,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_own_procedure_does_not_hide_the_other_platform_spelling() {
        check_diagnostics_snapshot_for(
            r#"Процедура ОтменитьТранзакцию(Соединение)
    Соединение.ОтменитьТранзакцию();
КонецПроцедуры

Процедура Тест()
    Попытка
        Действие();
    Исключение
        Текст = ОписаниеОшибки();
        RollbackTransaction();
    КонецПопытки;
КонецПроцедуры"#,
            DiagnosticCode::WrongUseOfRollbackTransactionMethod,
            expect![[r#"
                WrongUseOfRollbackTransactionMethod @ 10:9..10:31
                  message: Вызов 'ОтменитьТранзакцию'/'RollbackTransaction' должен находиться в блоке обработки исключений первым оператором
                  severity: Critical"#]],
        );
    }

    #[test]
    fn test_own_procedure_in_other_preproc_branch_does_not_hide_rollback() {
        check_diagnostics_snapshot_for(
            r#"#Если Сервер Тогда
Процедура Тест()
    НачатьТранзакцию();
    Попытка
        ЗафиксироватьТранзакцию();
    Исключение
        Текст = ОписаниеОшибки();
        ОтменитьТранзакцию();
    КонецПопытки;
КонецПроцедуры
#Иначе
Процедура ОтменитьТранзакцию(Соединение)
    Соединение.ОтменитьТранзакцию();
КонецПроцедуры
#КонецЕсли"#,
            DiagnosticCode::WrongUseOfRollbackTransactionMethod,
            expect![[r#"
                WrongUseOfRollbackTransactionMethod @ 8:9..8:30
                  message: Вызов 'ОтменитьТранзакцию'/'RollbackTransaction' должен находиться в блоке обработки исключений первым оператором
                  severity: Critical"#]],
        );
    }

    #[test]
    fn test_own_procedure_in_contradictory_preproc_does_not_hide_rollback() {
        check_diagnostics_snapshot_for(
            r#"#Если Сервер И Не Сервер Тогда
Процедура ОтменитьТранзакцию(Соединение)
    Соединение.ОтменитьТранзакцию();
КонецПроцедуры
#КонецЕсли

Процедура Тест()
    Попытка
        Действие();
    Исключение
        Текст = ОписаниеОшибки();
        ОтменитьТранзакцию();
    КонецПопытки;
КонецПроцедуры"#,
            DiagnosticCode::WrongUseOfRollbackTransactionMethod,
            expect![[r#"
                WrongUseOfRollbackTransactionMethod @ 12:9..12:30
                  message: Вызов 'ОтменитьТранзакцию'/'RollbackTransaction' должен находиться в блоке обработки исключений первым оператором
                  severity: Critical"#]],
        );
    }

    #[test]
    fn test_own_procedure_in_other_branch_for_in_body_preproc_does_not_hide_rollback() {
        check_diagnostics_snapshot_for(
            r#"Процедура Тест()
    #Если Сервер Тогда
        Попытка
            Действие();
        Исключение
            Текст = ОписаниеОшибки();
            ОтменитьТранзакцию();
        КонецПопытки;
    #КонецЕсли
КонецПроцедуры

#Если Не Сервер Тогда
Процедура ОтменитьТранзакцию(Соединение)
    Соединение.ОтменитьТранзакцию();
КонецПроцедуры
#КонецЕсли"#,
            DiagnosticCode::WrongUseOfRollbackTransactionMethod,
            expect![[r#"
                WrongUseOfRollbackTransactionMethod @ 7:13..7:34
                  message: Вызов 'ОтменитьТранзакцию'/'RollbackTransaction' должен находиться в блоке обработки исключений первым оператором
                  severity: Critical"#]],
        );
    }

    #[test]
    fn test_own_procedure_in_other_branch_for_module_code_does_not_hide_rollback() {
        check_diagnostics_snapshot_for(
            r#"#Если Сервер Тогда
Попытка
    Действие();
Исключение
    Текст = ОписаниеОшибки();
    ОтменитьТранзакцию();
КонецПопытки;
#Иначе
Процедура ОтменитьТранзакцию(Соединение)
    Соединение.ОтменитьТранзакцию();
КонецПроцедуры
#КонецЕсли"#,
            DiagnosticCode::WrongUseOfRollbackTransactionMethod,
            expect![[r#"
                WrongUseOfRollbackTransactionMethod @ 6:5..6:26
                  message: Вызов 'ОтменитьТранзакцию'/'RollbackTransaction' должен находиться в блоке обработки исключений первым оператором
                  severity: Critical"#]],
        );
    }

    #[test]
    fn test_second_reachable_own_procedure_still_hides_rollback() {
        check_diagnostics_snapshot_for(
            r#"#Если Не Сервер Тогда
Процедура ОтменитьТранзакцию(Соединение)
    Соединение.ОтменитьТранзакцию();
КонецПроцедуры
#Иначе
Процедура ОтменитьТранзакцию(Соединение)
    Соединение.ОтменитьТранзакцию();
КонецПроцедуры
#КонецЕсли

#Если Сервер Тогда
Процедура Тест(Соединение)
    Попытка
        Действие();
    Исключение
        Текст = ОписаниеОшибки();
        ОтменитьТранзакцию(Соединение);
    КонецПопытки;
КонецПроцедуры
#КонецЕсли"#,
            DiagnosticCode::WrongUseOfRollbackTransactionMethod,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_await_own_procedure_is_silent() {
        check_diagnostics_snapshot_for(
            r#"Асинх Функция ОтменитьТранзакцию()
    Возврат Истина;
КонецФункции

Асинх Процедура Тест()
    Попытка
        Действие();
    Исключение
        Текст = ОписаниеОшибки();
        Ждать ОтменитьТранзакцию();
    КонецПопытки;
КонецПроцедуры"#,
            DiagnosticCode::WrongUseOfRollbackTransactionMethod,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_own_procedure_visible_in_mobile_app_server_branch() {
        let src = r#"Процедура ОтменитьТранзакцию(Соединение)
    Соединение.ОтменитьТранзакцию();
КонецПроцедуры

#Если МобильноеПриложениеСервер Тогда
Процедура Тест(Соединение)
    Попытка
        Действие();
    Исключение
        Текст = ОписаниеОшибки();
        ОтменитьТранзакцию(Соединение);
    КонецПопытки;
КонецПроцедуры
#КонецЕсли"#;
        let diags = check_hir_diagnostic(src);
        assert!(
            !diags.iter().any(|d| matches!(
                d.code,
                DiagnosticCode::WrongUseOfRollbackTransactionMethod
                    | DiagnosticCode::MismatchedArgCount
            )),
            "{diags:?}"
        );
    }

    #[test]
    fn test_unconditional_own_procedure_visible_in_dead_nested_branch() {
        check_diagnostics_snapshot_for(
            r#"#Если Сервер Тогда
Процедура Тест()
    #Если Не Сервер Тогда
        Попытка
            Действие();
        Исключение
            Текст = ОписаниеОшибки();
            ОтменитьТранзакцию();
        КонецПопытки;
    #КонецЕсли
КонецПроцедуры
#КонецЕсли

Процедура ОтменитьТранзакцию()
КонецПроцедуры"#,
            DiagnosticCode::WrongUseOfRollbackTransactionMethod,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_effective_extension_base_procedure_hides_rollback() {
        let mut b = test_fixture::CfeFixtureBuilder::new("");
        b.add_base_module(
            "Сервер",
            "Процедура ОтменитьТранзакцию()\nКонецПроцедуры\n\nПроцедура Цель() Экспорт\nКонецПроцедуры\n",
        );
        b.add_extension("Расш", "");
        let ext = "&ИзменениеИКонтроль(\"Цель\")\nПроцедура Расш_Цель()\n#Вставка\n\tПопытка\n\t\tДействие();\n\tИсключение\n\t\tТекст = ОписаниеОшибки();\n\t\tОтменитьТранзакцию();\n\tКонецПопытки;\n#КонецВставки\nКонецПроцедуры\n";
        let diags = check_cfe_at_with_db(
            "CommonModules/Сервер/Ext/Module.bsl",
            ext,
            b.build(),
            &[],
            crate::DiagnosticsConfig::default(),
            |_| {},
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        );
        assert!(
            diags.iter().all(|d| d.code != DiagnosticCode::WrongUseOfRollbackTransactionMethod),
            "{diags:?}"
        );
    }

    #[test]
    fn test_local_call_in_rollback_argument_does_not_hide_platform_rollback() {
        check_diagnostics_snapshot_for(
            r#"#Если Не Сервер Тогда
Процедура ОтменитьТранзакцию(Соединение)
    Соединение.ОтменитьТранзакцию();
КонецПроцедуры
#КонецЕсли

Функция МояФункция()
    Возврат 1;
КонецФункции

#Если Сервер Тогда
Процедура Тест()
    Попытка
        Действие();
    Исключение
        Текст = ОписаниеОшибки();
        ОтменитьТранзакцию(МояФункция());
    КонецПопытки;
КонецПроцедуры
#КонецЕсли"#,
            DiagnosticCode::WrongUseOfRollbackTransactionMethod,
            expect![[r#"
                WrongUseOfRollbackTransactionMethod @ 17:9..17:42
                  message: Вызов 'ОтменитьТранзакцию'/'RollbackTransaction' должен находиться в блоке обработки исключений первым оператором
                  severity: Critical"#]],
        );
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn test_outside_try_catch() {
        let code = r#"Процедура Тест()
    НачатьТранзакцию();
    ОтменитьТранзакцию();
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::WrongUseOfRollbackTransactionMethod,
            expect![[r#"
                WrongUseOfRollbackTransactionMethod @ 3:5..3:26
                  message: Вызов 'ОтменитьТранзакцию'/'RollbackTransaction' должен находиться в блоке обработки исключений первым оператором
                  severity: Critical"#]],
        );
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn test_in_try_body() {
        let code = r#"Процедура Тест()
    НачатьТранзакцию();
    Попытка
        ОтменитьТранзакцию();
        ЗафиксироватьТранзакцию();
    Исключение
        ОтменитьТранзакцию();
    КонецПопытки;
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::WrongUseOfRollbackTransactionMethod,
            expect![[r#"
                WrongUseOfRollbackTransactionMethod @ 4:9..4:30
                  message: Вызов 'ОтменитьТранзакцию'/'RollbackTransaction' должен находиться в блоке обработки исключений первым оператором
                  severity: Critical"#]],
        );
    }

    #[test]
    fn test_qualified_call_ignored() {
        let code = r#"Процедура Тест()
    Коннектор.ОтменитьТранзакцию();
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::WrongUseOfRollbackTransactionMethod,
            expect![[r#""#]],
        );
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn test_english_keyword() {
        let code = r#"Procedure Test()
    BeginTransaction();
    RollbackTransaction();
EndProcedure"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::WrongUseOfRollbackTransactionMethod,
            expect![[r#"
                WrongUseOfRollbackTransactionMethod @ 3:5..3:27
                  message: Вызов 'ОтменитьТранзакцию'/'RollbackTransaction' должен находиться в блоке обработки исключений первым оператором
                  severity: Critical"#]],
        );
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn test_comprehensive() {
        let code = r#"Функция Тест()
    НачатьТранзакцию();
    Попытка
        ЗафиксироватьТранзакцию();
    Исключение
        Сообщить("Сообщение");
        Сообщить("Сообщение");
        ОтменитьТранзакцию();  // Срабатывание здесь
    КонецПопытки;

    НачатьТранзакцию();
    ОтменитьТранзакцию();  // Срабатывание здесь
    Возврат;
КонецФункции

Function Test()

BeginTransaction();
Attempt
    DataLock = New DataLock;
    DataLockElement = DataLock.Add("Document.ReceiptNote");
    DataLockElement.SetValue("Reference", ReferenceForProcessing);

    DocumentObject.Record();

    CommitTransaction();
Exception
    DocumentObject.Record();
    DocumentObject.Record();
    RollbackTransaction();  // Срабатывание здесь

    Return;
EndFunction
"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::WrongUseOfRollbackTransactionMethod,
            expect![[r#"
                WrongUseOfRollbackTransactionMethod @ 8:9..8:30
                  message: Вызов 'ОтменитьТранзакцию'/'RollbackTransaction' должен находиться в блоке обработки исключений первым оператором
                  severity: Critical
                WrongUseOfRollbackTransactionMethod @ 12:5..12:26
                  message: Вызов 'ОтменитьТранзакцию'/'RollbackTransaction' должен находиться в блоке обработки исключений первым оператором
                  severity: Critical
                WrongUseOfRollbackTransactionMethod @ 30:5..30:27
                  message: Вызов 'ОтменитьТранзакцию'/'RollbackTransaction' должен находиться в блоке обработки исключений первым оператором
                  severity: Critical"#]],
        );
    }

    #[test]
    fn test_first_rollback_without_local_transaction_snapshot() {
        check_diagnostics_snapshot_for(
            r#"Процедура Тест()
    Попытка
        Действие();
    Исключение
        ОтменитьТранзакцию();
        ВызватьИсключение;
    КонецПопытки;
КонецПроцедуры"#,
            DiagnosticCode::WrongUseOfRollbackTransactionMethod,
            expect![[r#""#]],
        );
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn test_nested_try_body_rollback_snapshot() {
        check_diagnostics_snapshot_for(
            r#"Процедура Тест()
    НачатьТранзакцию();
    Попытка
        Попытка
            ОтменитьТранзакцию();
        Исключение
            ОтменитьТранзакцию();
        КонецПопытки;
        ЗафиксироватьТранзакцию();
    Исключение
        ОтменитьТранзакцию();
    КонецПопытки;
КонецПроцедуры"#,
            DiagnosticCode::WrongUseOfRollbackTransactionMethod,
            expect![[r#"
                WrongUseOfRollbackTransactionMethod @ 5:13..5:34
                  message: Вызов 'ОтменитьТранзакцию'/'RollbackTransaction' должен находиться в блоке обработки исключений первым оператором
                  severity: Critical
                WrongUseOfRollbackTransactionMethod @ 7:13..7:34
                  message: Вызов 'ОтменитьТранзакцию'/'RollbackTransaction' должен находиться в блоке обработки исключений первым оператором
                  severity: Critical"#]],
        );
    }
}
