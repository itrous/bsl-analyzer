use crate::define_metadata;
use crate::metadata::*;
use crate::AnalysisContext;
use crate::{Diagnostic, DiagnosticCode};
use hir::LocalRange;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::All,
    modules: &[],
    minutes_to_fix: 10,
    activated_by_default: false,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Suspicious],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub fn from_hir(
    method_name: &str,
    range: LocalRange,
    ctx: &AnalysisContext,
) -> Option<Diagnostic<LocalRange>> {
    let code = DiagnosticCode::CodeAfterAsyncCall;

    if ctx.is_disabled_with_metadata(code) {
        return None;
    }

    Some(Diagnostic {
        code,
        message: format!(
            "После вызова асинхронного метода '{}' есть строки кода. Код выполнится немедленно, не дожидаясь завершения асинхронной операции",
            method_name
        ),
        severity: ctx.severity(code),
        range,
        tags: ctx.tags(code),
        fixes: vec![],
    })
}

#[cfg(test)]
mod tests {
    use crate::test_utils::{check_hir_diagnostic, format_diags};
    use crate::DiagnosticCode;
    use expect_test::expect;

    fn check_diagnostic(code: &str) -> Vec<crate::Diagnostic> {
        check_hir_diagnostic(code)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::CodeAfterAsyncCall)
            .collect()
    }

    #[test]
    fn test_no_code_after_async() {
        let code = r#"
Процедура Тест()
    ПоказатьВводЧисла(Оповещение, 1, "Текст", 10, 2);
    // Только комментарий
КонецПроцедуры
"#;

        let diagnostics = check_diagnostic(code);
        expect![[r#""#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_code_after_async() {
        let code = r#"
Процедура Тест()
    ПоказатьВводЧисла(Оповещение, 1, "Текст", 10, 2);
    Сообщить("Ошибка!");
КонецПроцедуры
"#;

        let diagnostics = check_diagnostic(code);
        expect![[r#"
            CodeAfterAsyncCall @ 3:5..3:54
              message: После вызова асинхронного метода 'ПоказатьВводЧисла' есть строки кода. Код выполнится немедленно, не дожидаясь завершения асинхронной операции
              severity: Warning"#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_return_after_async() {
        let code = r#"
Процедура Тест()
    ПоказатьВводЧисла(Оповещение, 1, "Текст", 10, 2);
    Возврат;
КонецПроцедуры
"#;

        let diagnostics = check_diagnostic(code);
        expect![[r#""#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_async_in_if_with_code_after() {
        let code = r#"
Процедура Тест()
    Если Условие Тогда
        ПоказатьВводЧисла(Оповещение, 1, "Текст", 10, 2);
    КонецЕсли;
    Сообщить("Ошибка!");
КонецПроцедуры
"#;

        let diagnostics = check_diagnostic(code);
        expect![[r#"
            CodeAfterAsyncCall @ 4:9..4:58
              message: После вызова асинхронного метода 'ПоказатьВводЧисла' есть строки кода. Код выполнится немедленно, не дожидаясь завершения асинхронной операции
              severity: Warning"#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_english_methods() {
        let code = r#"
Procedure Test()
    ShowInputNumber(Notification, 1, "Text", 10, 2);
    Message("Error!");
EndProcedure
"#;

        let diagnostics = check_diagnostic(code);
        expect![[r#"
            CodeAfterAsyncCall @ 3:5..3:53
              message: После вызова асинхронного метода 'ShowInputNumber' есть строки кода. Код выполнится немедленно, не дожидаясь завершения асинхронной операции
              severity: Warning"#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_qualified_call_ignored() {
        let code = r#"
Процедура Тест()
    Форма.ПоказатьВводЧисла(Оповещение, 1, "Текст", 10, 2);
    Сообщить("OK");
КонецПроцедуры
"#;

        let diagnostics = check_diagnostic(code);
        expect![[r#""#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_break_after_async_in_loop() {
        let code = r#"
Процедура Тест()
    Для Каждого Элемент Из Коллекция Цикл
        ПоказатьВводЧисла(Оповещение, 1, "Текст", 10, 2);
        Прервать;
    КонецЦикла;
КонецПроцедуры
"#;

        let diagnostics = check_diagnostic(code);
        expect![[r#""#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_code_after_async_at_top_level() {
        let code = r#"Процедура Команда1(Команда)
    ДополнительныеПараметры = Новый Структура("Результат", 10);
    Оповещение = Новый ОписаниеОповещения("ПослеВводаКоличества1", ЭтотОбъект);
    ПоказатьВводЧисла(Оповещение, 1, "Введите количество", ДополнительныеПараметры.Результат, 2);
    Сообщить("Введенное количество равно " + ДополнительныеПараметры.Результат);
КонецПроцедуры"#;
        let diagnostics = check_diagnostic(code);
        expect![[r#"
            CodeAfterAsyncCall @ 4:5..4:98
              message: После вызова асинхронного метода 'ПоказатьВводЧисла' есть строки кода. Код выполнится немедленно, не дожидаясь завершения асинхронной операции
              severity: Warning"#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_code_after_async_in_if_branch() {
        let code = r#"Процедура Команда2(Команда)
    Если Условие Тогда
        ДополнительныеПараметры = Новый Структура("Результат", 10);
        Оповещение = Новый ОписаниеОповещения("ПослеВводаКоличества1", ЭтотОбъект);
        ПоказатьВводЧисла(Оповещение, 1, "Введите количество", ДополнительныеПараметры.Результат, 2);
        Сообщить("Введенное количество равно " + ДополнительныеПараметры.Результат);
    Иначе
        ДругаяВетка();
    КонецЕсли;
КонецПроцедуры"#;
        let diagnostics = check_diagnostic(code);
        expect![[r#"
            CodeAfterAsyncCall @ 5:9..5:102
              message: После вызова асинхронного метода 'ПоказатьВводЧисла' есть строки кода. Код выполнится немедленно, не дожидаясь завершения асинхронной операции
              severity: Warning"#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_code_after_async_outside_if() {
        let code = r#"Процедура Команда3(Команда)
    Если Условие Тогда
        ДополнительныеПараметры = Новый Структура("Результат", 10);
        Оповещение = Новый ОписаниеОповещения("ПослеВводаКоличества1", ЭтотОбъект);
        ПоказатьВводЧисла(Оповещение, 1, "Введите количество", ДополнительныеПараметры.Результат, 2);
    Иначе
        ДругаяВетка();
    КонецЕсли;
    Сообщить("Введенное количество равно " + ДополнительныеПараметры.Результат);
КонецПроцедуры"#;
        let diagnostics = check_diagnostic(code);
        expect![[r#"
            CodeAfterAsyncCall @ 5:9..5:102
              message: После вызова асинхронного метода 'ПоказатьВводЧисла' есть строки кода. Код выполнится немедленно, не дожидаясь завершения асинхронной операции
              severity: Warning"#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_code_after_async_in_nested_if() {
        let code = r#"Процедура Команда4(Команда)
    Если Условие Тогда
        ДополнительныеПараметры = Новый Структура("Результат", 10);
        Оповещение = Новый ОписаниеОповещения("ПослеВводаКоличества1", ЭтотОбъект);
        Если Условие Тогда
            ПоказатьВводЧисла(Оповещение, 1, "Введите количество", ДополнительныеПараметры.Результат, 2);
        КонецЕсли;
    Иначе
        ДругаяВетка();
    КонецЕсли;
    Сообщить("Введенное количество равно " + ДополнительныеПараметры.Результат);
КонецПроцедуры"#;
        let diagnostics = check_diagnostic(code);
        expect![[r#"
            CodeAfterAsyncCall @ 6:13..6:106
              message: После вызова асинхронного метода 'ПоказатьВводЧисла' есть строки кода. Код выполнится немедленно, не дожидаясь завершения асинхронной операции
              severity: Warning"#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_code_after_async_in_nested_if_same_block() {
        let code = r#"Процедура КодПослеКонецЕсли(Команда)
    Если Условие Тогда
        ДополнительныеПараметры = Новый Структура("Результат", 10);
        Оповещение = Новый ОписаниеОповещения("ПослеВводаКоличества1", ЭтотОбъект);
        Если Условие Тогда
            ПоказатьВводЧисла(Оповещение, 1, "Введите количество", ДополнительныеПараметры.Результат, 2);
        КонецЕсли;
        Сообщить("Введенное количество равно " + ДополнительныеПараметры.Результат);
    Иначе
        ДругаяВетка();
    КонецЕсли;
КонецПроцедуры"#;
        let diagnostics = check_diagnostic(code);
        expect![[r#"
            CodeAfterAsyncCall @ 6:13..6:106
              message: После вызова асинхронного метода 'ПоказатьВводЧисла' есть строки кода. Код выполнится немедленно, не дожидаясь завершения асинхронной операции
              severity: Warning"#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_code_after_async_in_while_loop() {
        let code = r#"Процедура КодПослеЦикла(Команда)
    Если Условие Тогда
        ДополнительныеПараметры = Новый Структура("Результат", 10);
        Оповещение = Новый ОписаниеОповещения("ПослеВводаКоличества1", ЭтотОбъект);
        Пока Условие Цикл
            ПоказатьВводЧисла(Оповещение, 1, "Введите количество", ДополнительныеПараметры.Результат, 2);
        КонецЦикла;
        Сообщить("Введенное количество равно " + ДополнительныеПараметры.Результат);
    Иначе
        ДругаяВетка();
    КонецЕсли;
КонецПроцедуры"#;
        let diagnostics = check_diagnostic(code);
        assert!(!diagnostics.is_empty());
    }

    #[test]
    fn test_code_after_async_in_for_each_loop() {
        let code = r#"Процедура КодПослеЦиклаДляКаждого(Команда)
    Если Условие Тогда
        ДополнительныеПараметры = Новый Структура("Результат", 10);
        Оповещение = Новый ОписаниеОповещения("ПослеВводаКоличества1", ЭтотОбъект);
        Для Каждого Элемент Из Коллекция Цикл
            ПоказатьВводЧисла(Оповещение, 1, "Введите количество", ДополнительныеПараметры.Результат, 2);
        КонецЦикла;
        Сообщить("Введенное количество равно " + ДополнительныеПараметры.Результат);
    Иначе
        ДругаяВетка();
    КонецЕсли;
КонецПроцедуры"#;
        let diagnostics = check_diagnostic(code);
        assert!(!diagnostics.is_empty());
    }

    #[test]
    fn test_code_after_async_in_for_to_loop() {
        let code = r#"Процедура КодПослеЦиклаДляПо(Команда)
    Если Условие Тогда
        ДополнительныеПараметры = Новый Структура("Результат", 10);
        Оповещение = Новый ОписаниеОповещения("ПослеВводаКоличества1", ЭтотОбъект);
        Для Счетчик = 1 По 10 Цикл
            ПоказатьВводЧисла(Оповещение, 1, "Введите количество", ДополнительныеПараметры.Результат, 2);
        КонецЦикла;
        Сообщить("Введенное количество равно " + ДополнительныеПараметры.Результат);
    Иначе
        ДругаяВетка();
    КонецЕсли;
КонецПроцедуры"#;
        let diagnostics = check_diagnostic(code);
        assert!(!diagnostics.is_empty());
    }

    #[test]
    fn test_code_after_async_after_try() {
        let code = r#"Процедура КодПослеПопытки(Команда)
    Если Условие Тогда
        ДополнительныеПараметры = Новый Структура("Результат", 10);
        Оповещение = Новый ОписаниеОповещения("ПослеВводаКоличества1", ЭтотОбъект);
        Попытка
            ПоказатьВводЧисла(Оповещение, 1, "Введите количество", ДополнительныеПараметры.Результат, 2);
        Исключение
            КодВПопытке = 1;
        КонецПопытки;
        Сообщить("Введенное количество равно " + ДополнительныеПараметры.Результат);
    Иначе
        ДругаяВетка();
    КонецЕсли;
КонецПроцедуры"#;
        let diagnostics = check_diagnostic(code);
        expect![[r#"
            CodeAfterAsyncCall @ 6:13..6:106
              message: После вызова асинхронного метода 'ПоказатьВводЧисла' есть строки кода. Код выполнится немедленно, не дожидаясь завершения асинхронной операции
              severity: Warning"#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_no_diagnostic_only_async_no_following_code() {
        let code = r#"Процедура БезОшибок1(Команда)
    ПоказатьВводЧисла(Оповещение, 1);
    // комментарий
КонецПроцедуры"#;
        let diagnostics = check_diagnostic(code);
        expect![[r#""#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_no_diagnostic_async_in_if_no_following_code() {
        let code = r#"Процедура БезОшибок2(Команда)
    Если Условие Тогда
        ДополнительныеПараметры = Новый Структура("Результат", 10);
        Оповещение = Новый ОписаниеОповещения("ПослеВводаКоличества1", ЭтотОбъект);
        ПоказатьВводЧисла(Оповещение, 1, "Введите количество", ДополнительныеПараметры.Результат, 2);
    Иначе
        ДругаяВетка();
    КонецЕсли;
КонецПроцедуры"#;
        let diagnostics = check_diagnostic(code);
        expect![[r#""#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_no_diagnostic_return_after_async() {
        let code = r#"Процедура ВозвратПослеАсинхрона(Команда)
    Если Условие Тогда
        ДополнительныеПараметры = Новый Структура("Результат", 10);
        Оповещение = Новый ОписаниеОповещения("ПослеВводаКоличества1", ЭтотОбъект);
        ПоказатьВводЧисла(Оповещение, 1, "Введите количество", ДополнительныеПараметры.Результат, 2);
        Возврат;
    КонецЕсли;
    КодВКонцеМетода();
КонецПроцедуры"#;
        let diagnostics = check_diagnostic(code);
        expect![[r#""#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_no_diagnostic_break_after_async_in_loop() {
        let code = r#"Процедура ПрерватьАсинхрона(Команда)
    Если Условие Тогда
        Для Каждого Элемент Из Коллекция Цикл
            ДополнительныеПараметры = Новый Структура("Результат", 10);
            Оповещение = Новый ОписаниеОповещения("ПослеВводаКоличества1", ЭтотОбъект);
            ПоказатьВводЧисла(Оповещение, 1, "Введите количество", ДополнительныеПараметры.Результат, 2);
            Прервать;
        КонецЦикла;
    КонецЕсли;
КонецПроцедуры"#;
        let diagnostics = check_diagnostic(code);
        expect![[r#""#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_code_after_loop_with_break_after_async() {
        let code = r#"Процедура ПрерватьПослеАсинхронаИКодПослеЦикла(Команда)
    Если Условие Тогда
        Для Каждого Элемент Из Коллекция Цикл
            ДополнительныеПараметры = Новый Структура("Результат", 10);
            Оповещение = Новый ОписаниеОповещения("ПослеВводаКоличества1", ЭтотОбъект);
            ПоказатьВводЧисла(Оповещение, 1, "Введите количество", ДополнительныеПараметры.Результат, 2);
            Прервать;
        КонецЦикла;
    КонецЕсли;
    КодПослеЦикла();
КонецПроцедуры"#;
        let diagnostics = check_diagnostic(code);
        expect![[r#"
            CodeAfterAsyncCall @ 6:13..6:106
              message: После вызова асинхронного метода 'ПоказатьВводЧисла' есть строки кода. Код выполнится немедленно, не дожидаясь завершения асинхронной операции
              severity: Warning"#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_no_diagnostic_async_in_mutually_exclusive_branches() {
        let code = r#"Процедура ДваВызоваАсинхронаВоВзаимоисключащихВетках(Команда)
    ДополнительныеПараметры = Новый Структура("Результат", 10);
    Оповещение = Новый ОписаниеОповещения("ПослеВводаКоличества1", ЭтотОбъект);
    Если Условие Тогда
        ПоказатьВводЧисла(Оповещение, 1, "Введите количество", ДополнительныеПараметры.Результат, 2);
    Иначе
        ПоказатьВводЧисла(Оповещение, 1, "Введите количество", ДополнительныеПараметры.Результат, 2);
    КонецЕсли;
КонецПроцедуры"#;
        let diagnostics = check_diagnostic(code);
        expect![[r#""#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn a_following_statement_with_its_own_else_is_code_after_the_call() {
        let code = r#"Процедура Спросить(Нужно, Готово)
    Если Нужно Тогда
        ПоказатьВводЧисла(Оповещение, 1, "Введите количество", 10, 2);
    КонецЕсли;
    Если Готово Тогда
        Закрыть();
    Иначе
        Обновить();
    КонецЕсли;
КонецПроцедуры"#;
        let diagnostics = check_diagnostic(code);
        expect![[r#"
            CodeAfterAsyncCall @ 3:9..3:71
              message: После вызова асинхронного метода 'ПоказатьВводЧисла' есть строки кода. Код выполнится немедленно, не дожидаясь завершения асинхронной операции
              severity: Warning"#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn break_in_nested_if_skips_remaining_loop_body_with_else() {
        let no_code_after_loop = r#"Процедура Тест(Коллекция, Оповещение)
    Для Каждого Элемент Из Коллекция Цикл
        Если Элемент.НуженВвод Тогда
            ПоказатьВводЧисла(Оповещение, 1, "Текст", 10, 2);
            Прервать;
        КонецЕсли;
        Если Элемент.Готов Тогда
            Закрыть();
        Иначе
            Обновить();
        КонецЕсли;
    КонецЦикла;
КонецПроцедуры"#;
        assert!(check_diagnostic(no_code_after_loop).is_empty());

        let code_after_loop = r#"Процедура Тест(Коллекция, Оповещение)
    Для Каждого Элемент Из Коллекция Цикл
        Если Элемент.НуженВвод Тогда
            ПоказатьВводЧисла(Оповещение, 1, "Текст", 10, 2);
            Прервать;
        КонецЕсли;
        Если Элемент.Готов Тогда
            Закрыть();
        Иначе
            Обновить();
        КонецЕсли;
    КонецЦикла;
    КодПослеЦикла();
КонецПроцедуры"#;
        assert_eq!(check_diagnostic(code_after_loop).len(), 1);
    }

    #[test]
    fn trailing_incomplete_recovered_expr_is_not_code_after_async() {
        let code = r#"Процедура Тест(Оповещение, Сп)
    ПоказатьВводЧисла(Оповещение, 1);
    Сп.В
КонецПроцедуры"#;
        assert!(check_diagnostic(code).is_empty());
    }

    #[test]
    fn disjoint_preproc_code_after_async_is_silent() {
        let code = r#"Процедура Тест(Оповещение)
#Если Клиент Тогда
    ПоказатьВводЧисла(Оповещение, 1);
#КонецЕсли
#Если Не Клиент Тогда
    Обновить();
#КонецЕсли
КонецПроцедуры"#;
        assert!(check_diagnostic(code).is_empty());

        let matching = r#"Процедура Тест(Оповещение)
#Если Клиент Тогда
    ПоказатьВводЧисла(Оповещение, 1);
#КонецЕсли
#Если Клиент Тогда
    Обновить();
#КонецЕсли
КонецПроцедуры"#;
        assert_eq!(check_diagnostic(matching).len(), 1);
    }

    #[test]
    fn async_at_end_of_loop_without_following_code_is_silent() {
        let for_each = r#"Процедура Тест(Оповещение, Коллекция)
    Для Каждого Элемент Из Коллекция Цикл
        ПоказатьВводЧисла(Оповещение, 1, "Текст", 10, 2);
    КонецЦикла;
КонецПроцедуры"#;
        assert!(check_diagnostic(for_each).is_empty());

        let with_continue = r#"Процедура Тест(Оповещение, Коллекция)
    Для Каждого Элемент Из Коллекция Цикл
        ПоказатьВводЧисла(Оповещение, 1, "Текст", 10, 2);
        Продолжить;
    КонецЦикла;
КонецПроцедуры"#;
        assert!(check_diagnostic(with_continue).is_empty());

        let while_end_if = r#"Процедура Тест(Оповещение, Условие)
    Пока Условие Цикл
        Если Условие Тогда
            ПоказатьВводЧисла(Оповещение, 1, "Текст", 10, 2);
        КонецЕсли;
    КонецЦикла;
КонецПроцедуры"#;
        assert!(check_diagnostic(while_end_if).is_empty());
    }

    #[test]
    fn respects_method_compilation_env_and_unreachable_preproc_return() {
        let server_only_method = r#"&НаСервере
Процедура Тест(Оповещение)
#Если Не Сервер Тогда
    ПоказатьВводЧисла(Оповещение, 1);
    Обновить();
#КонецЕсли
КонецПроцедуры"#;
        assert!(check_diagnostic(server_only_method).is_empty());

        let preproc_return_before_async = r#"Процедура Тест(НуженВвод, Оповещение)
    Если НуженВвод Тогда
#Если ВебКлиент Тогда
        Возврат;
#КонецЕсли
        ПоказатьВводЧисла(Оповещение, 1);
    КонецЕсли;
#Если ВебКлиент Тогда
    Обновить();
#КонецЕсли
КонецПроцедуры"#;
        assert!(check_diagnostic(preproc_return_before_async).is_empty());

        let path = "Ext/ManagedApplicationModule.bsl";
        let src = "Процедура Тест(Оповещение)\nПоказатьВводЧисла(Оповещение, 1);\n#Если Не Клиент Тогда\nОбновить();\n#КонецЕсли\nКонецПроцедуры";
        let ds = crate::test_utils::check_config_files(
            &[
                (
                    "Configuration.xml",
                    "<MetaDataObject><Configuration><Properties><Name>Тест</Name></Properties><ChildObjects/></Configuration></MetaDataObject>",
                ),
                (path, src),
            ],
            path,
        );
        assert!(!ds.iter().any(|d| d.code == DiagnosticCode::CodeAfterAsyncCall));

        let mobile_in_config = "Процедура Тест(Оповещение)\n#Если МобильноеПриложениеКлиент Тогда\nПоказатьВводЧисла(Оповещение, 1);\nОбновить();\n#КонецЕсли\nКонецПроцедуры";
        let ds_mobile = crate::test_utils::check_config_files(
            &[
                (
                    "Configuration.xml",
                    "<MetaDataObject><Configuration><Properties><Name>Тест</Name></Properties><ChildObjects/></Configuration></MetaDataObject>",
                ),
                (path, mobile_in_config),
            ],
            path,
        );
        assert_eq!(
            ds_mobile.iter().filter(|d| d.code == DiagnosticCode::CodeAfterAsyncCall).count(),
            1
        );

        let mobile_only_method = r#"#Если МобильноеПриложениеКлиент Тогда
Процедура Тест(Оповещение)
    ПоказатьВводЧисла(Оповещение, 1);
#Если Клиент Тогда
    Обновить();
#КонецЕсли
КонецПроцедуры
#КонецЕсли"#;
        assert_eq!(check_diagnostic(mobile_only_method).len(), 1);

        let mixed_web_and_mobile = r#"#Если ВебКлиент Или МобильноеПриложениеКлиент Тогда
Процедура Тест(Оповещение)
#Если Не ВебКлиент Тогда
    ПоказатьВводЧисла(Оповещение, 1);
    Обновить();
#КонецЕсли
КонецПроцедуры
#КонецЕсли"#;
        assert_eq!(check_diagnostic(mixed_web_and_mobile).len(), 1);

        let ord_path = "Ext/OrdinaryApplicationModule.bsl";
        let ds_ord = crate::test_utils::check_config_files(
            &[
                (
                    "Configuration.xml",
                    "<MetaDataObject><Configuration><Properties><Name>Тест</Name></Properties><ChildObjects/></Configuration></MetaDataObject>",
                ),
                (ord_path, mobile_in_config),
            ],
            ord_path,
        );
        assert!(!ds_ord.iter().any(|d| d.code == DiagnosticCode::CodeAfterAsyncCall));

        let standalone_at_client_mobile = r#"&НаКлиенте
Процедура Тест(Оповещение)
#Если МобильноеПриложениеКлиент Тогда
    ПоказатьВводЧисла(Оповещение, 1);
    Обновить();
#КонецЕсли
КонецПроцедуры"#;
        assert_eq!(check_diagnostic(standalone_at_client_mobile).len(), 1);

        let conditional_goto_label = r#"Процедура Тест(Оповещение)
#Если ТонкийКлиент Тогда
    ПоказатьВводЧисла(Оповещение, 1);
    Перейти ~Финиш;
#КонецЕсли
#Если Не ТонкийКлиент Тогда
~Финиш:
    Обновить();
#Иначе
~Финиш:
    Возврат;
#КонецЕсли
КонецПроцедуры"#;
        assert!(check_diagnostic(conditional_goto_label).is_empty());

        let s = "&После(\"Test\")\nПроцедура Changed()\n#Если ТонкийКлиент Тогда\nПоказатьВводЧисла(Оповещение, 1);\nЗапуститьПриложение(\"тест\");\n#КонецЕсли\nКонецПроцедуры";
        let mut b = test_fixture::CfeFixtureBuilder::new("");
        b.add_base_module(
            "Caller",
            "#Если ВебКлиент Тогда\nПроцедура Test() Экспорт\nКонецПроцедуры\n#КонецЕсли",
        )
        .add_extension("Own", "")
        .add_extension_module("Own", "Caller", s);
        let ds = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            s,
            b.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |f| {
                for (_, root) in f.config_paths() {
                    let p = root.join("CommonModules/Caller.xml");
                    let x = std::fs::read_to_string(&p).unwrap().replace(
                        "<ClientManagedApplication>false",
                        "<ClientManagedApplication>true",
                    );
                    std::fs::write(p, x).unwrap();
                }
            },
            |db, ctx| {
                assert!(ide_db::weaving_target(db, ctx.file_id).is_some());
                crate::file_diagnostics(db, ctx.file_id, ctx.config)
            },
        );
        assert_eq!(
            ds.iter()
                .filter(|d| matches!(
                    d.code,
                    DiagnosticCode::ExternalAppStarting | DiagnosticCode::CodeAfterAsyncCall
                ))
                .count(),
            0,
            "incompatible interceptor preproc branch must silence both CodeAfterAsyncCall and ExternalAppStarting: {ds:?}"
        );

        let cav = "&ИзменениеИКонтроль(\"База\")\nПроцедура Расш_База(Оповещение)\n#Вставка\n#Если Клиент Тогда\n    ПоказатьВводЧисла(Оповещение, 1);\n    Сообщить(1);\n#КонецЕсли\n#КонецВставки\nКонецПроцедуры\n";
        let mut cav_b = test_fixture::CfeFixtureBuilder::new("");
        cav_b
            .add_base_module("Caller", "Процедура База(Оповещение) Экспорт\nКонецПроцедуры\n")
            .add_extension("Расш", "")
            .add_extension_module("Расш", "Caller", cav);
        let cav_ds = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            cav,
            cav_b.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |fixture| {
                let path = fixture.extensions()[0].root().join("CommonModules/Caller.xml");
                let xml = std::fs::read_to_string(&path).unwrap().replace(
                    "<ClientManagedApplication>false</ClientManagedApplication>",
                    "<ClientManagedApplication>true</ClientManagedApplication>",
                );
                std::fs::write(path, xml).unwrap();
            },
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        );
        assert_eq!(
            cav_ds.iter().filter(|d| d.code == DiagnosticCode::CodeAfterAsyncCall).count(),
            1,
            "CodeAfterAsyncCall inside &ИзменениеИКонтроль #Вставка must use the spliced CFG: {cav_ds:?}"
        );
    }
}
