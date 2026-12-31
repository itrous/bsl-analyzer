use crate::define_metadata;
use crate::metadata::*;
use crate::BodyContext;
use crate::{Diagnostic, DiagnosticCode};
use hir::LocalRange;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::All,
    modules: &[],
    minutes_to_fix: 10,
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
    callee_range: LocalRange,
    range: LocalRange,
    uncovered_envs: hir::EnvScope,
    ctx: &BodyContext,
) -> Option<Diagnostic<LocalRange>> {
    if let Some(decl) = ctx.decl() {
        let decl_scope = hir::EnvScope::from_mode_envs(decl.preproc_modes);
        if !uncovered_envs.may_overlap(decl_scope) {
            return None;
        }
    }

    if super::wrong_use_of_rollback_transaction_method::is_shadowed_by_module_method(
        method_name,
        callee_range,
        ctx,
    ) {
        return None;
    }

    crate::simple_hir_diagnostic(
        DiagnosticCode::BeginTransactionBeforeTryCatch,
        "Метод 'НачатьТранзакцию' должен быть за пределами блока 'Попытка-Исключение' непосредственно перед оператором 'Попытка'",
        range,
        ctx,
    )
}

#[cfg(test)]
mod tests {
    use crate::test_utils::*;
    use crate::DiagnosticCode;
    use expect_test::expect;

    #[test]
    fn test_valid_before_try() {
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
            DiagnosticCode::BeginTransactionBeforeTryCatch,
            expect![[r#""#]],
        );
    }

    #[test]
    fn conditional_begin_closing_if_before_try() {
        let code = r#"Процедура Тест(СвояТранзакция) Экспорт
    Если СвояТранзакция Тогда
        НачатьТранзакцию();
    КонецЕсли;
    Попытка
        Действие();
        Если СвояТранзакция Тогда
            ЗафиксироватьТранзакцию();
        КонецЕсли;
    Исключение
        Если СвояТранзакция Тогда
            ОтменитьТранзакцию();
        КонецЕсли;
        ВызватьИсключение;
    КонецПопытки;
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::BeginTransactionBeforeTryCatch,
            expect![[r#""#]],
        );
    }

    #[test]
    fn conditional_begin_before_preproc_try() {
        check_diagnostics_snapshot_for(
            include_str!("fixtures/conditional_begin_before_preproc_try.bsl"),
            DiagnosticCode::BeginTransactionBeforeTryCatch,
            expect![[r#""#]],
        );
    }

    #[test]
    fn conditional_begin_in_else_and_nested_if_before_try() {
        let code = r#"Процедура Тест(ВнешняяТранзакция, Режим) Экспорт
    Если ВнешняяТранзакция Тогда
        Возврат;
    Иначе
        ПодготовитьДанные();
        НачатьТранзакцию();
    КонецЕсли;
    Попытка
        Действие();
        ЗафиксироватьТранзакцию();
    Исключение
        ОтменитьТранзакцию();
        ВызватьИсключение;
    КонецПопытки;

    Если Режим = 1 Тогда
        Если Не ТранзакцияАктивна() Тогда
            НачатьТранзакцию();
        КонецЕсли;
    ИначеЕсли Режим = 2 Тогда
        НачатьТранзакцию();
    КонецЕсли;
    Попытка
        Действие();
        ЗафиксироватьТранзакцию();
    Исключение
        ОтменитьТранзакцию();
        ВызватьИсключение;
    КонецПопытки;
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::BeginTransactionBeforeTryCatch,
            expect![[r#""#]],
        );
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn conditional_begin_without_try_right_after_if_is_flagged() {
        let code = r#"Процедура Тест(СвояТранзакция) Экспорт
    Если СвояТранзакция Тогда
        НачатьТранзакцию();
    КонецЕсли;
    ПодготовитьДанные();
    Попытка
        Действие();
    Исключение
        ОтменитьТранзакцию();
    КонецПопытки;

    Если СвояТранзакция Тогда
        НачатьТранзакцию();
        ПодготовитьДанные();
    КонецЕсли;
    Попытка
        Действие();
    Исключение
        ОтменитьТранзакцию();
    КонецПопытки;

    Если СвояТранзакция Тогда
        НачатьТранзакцию();
    КонецЕсли;
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::BeginTransactionBeforeTryCatch,
            expect![[r#"
                BeginTransactionBeforeTryCatch @ 3:9..3:28
                  message: Метод 'НачатьТранзакцию' должен быть за пределами блока 'Попытка-Исключение' непосредственно перед оператором 'Попытка'
                  severity: Major
                BeginTransactionBeforeTryCatch @ 13:9..13:28
                  message: Метод 'НачатьТранзакцию' должен быть за пределами блока 'Попытка-Исключение' непосредственно перед оператором 'Попытка'
                  severity: Major
                BeginTransactionBeforeTryCatch @ 23:9..23:28
                  message: Метод 'НачатьТранзакцию' должен быть за пределами блока 'Попытка-Исключение' непосредственно перед оператором 'Попытка'
                  severity: Major"#]],
        );
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn test_code_between() {
        let code = r#"Процедура Тест()
    НачатьТранзакцию();
    Метод();
    Попытка
        ЗаписатьДанные();
    Исключение
        ОтменитьТранзакцию();
    КонецПопытки;
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::BeginTransactionBeforeTryCatch,
            expect![[r#"
                BeginTransactionBeforeTryCatch @ 2:5..2:24
                  message: Метод 'НачатьТранзакцию' должен быть за пределами блока 'Попытка-Исключение' непосредственно перед оператором 'Попытка'
                  severity: Major"#]],
        );
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn test_inside_try() {
        let code = r#"Процедура Тест()
    Попытка
        НачатьТранзакцию();
        ЗаписатьДанные();
        ЗафиксироватьТранзакцию();
    Исключение
        ОтменитьТранзакцию();
    КонецПопытки;
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::BeginTransactionBeforeTryCatch,
            expect![[r#"
                BeginTransactionBeforeTryCatch @ 3:9..3:28
                  message: Метод 'НачатьТранзакцию' должен быть за пределами блока 'Попытка-Исключение' непосредственно перед оператором 'Попытка'
                  severity: Major"#]],
        );
    }

    #[test]
    fn begin_with_its_own_try_inside_an_outer_try() {
        let code = r#"Процедура Тест(Ссылка)
    Попытка
        ЗаблокироватьДанныеДляРедактирования(Ссылка);
        НачатьТранзакцию();
        Попытка
            ЗаписатьДанные();
            ЗафиксироватьТранзакцию();
        Исключение
            ОтменитьТранзакцию();
            ВызватьИсключение;
        КонецПопытки;
    Исключение
        РазблокироватьДанныеДляРедактирования(Ссылка);
        ВызватьИсключение;
    КонецПопытки;
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::BeginTransactionBeforeTryCatch,
            expect![[r#""#]],
        );
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn begin_inside_an_outer_try_without_its_own_try_is_flagged() {
        let code = r#"Процедура Тест(Ссылка)
    Попытка
        ЗаблокироватьДанныеДляРедактирования(Ссылка);
        НачатьТранзакцию();
        ЗаписатьДанные();
        Попытка
            ЗафиксироватьТранзакцию();
        Исключение
            ОтменитьТранзакцию();
            ВызватьИсключение;
        КонецПопытки;
    Исключение
        РазблокироватьДанныеДляРедактирования(Ссылка);
        ВызватьИсключение;
    КонецПопытки;
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::BeginTransactionBeforeTryCatch,
            expect![[r#"
                BeginTransactionBeforeTryCatch @ 4:9..4:28
                  message: Метод 'НачатьТранзакцию' должен быть за пределами блока 'Попытка-Исключение' непосредственно перед оператором 'Попытка'
                  severity: Major"#]],
        );
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn test_no_try_after() {
        let code = r#"Процедура Тест()
    НачатьТранзакцию();
    ЗаписатьДанные();
    ЗафиксироватьТранзакцию();
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::BeginTransactionBeforeTryCatch,
            expect![[r#"
                BeginTransactionBeforeTryCatch @ 2:5..2:24
                  message: Метод 'НачатьТранзакцию' должен быть за пределами блока 'Попытка-Исключение' непосредственно перед оператором 'Попытка'
                  severity: Major"#]],
        );
    }

    #[test]
    fn test_qualified_call_ignored() {
        let code = r#"Процедура Тест()
    Коннектор.НачатьТранзакцию();
    ЗаписатьДанные();
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::BeginTransactionBeforeTryCatch,
            expect![[r#""#]],
        );
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn test_english_keyword() {
        let code = r#"Procedure Test()
    BeginTransaction();
    SaveData();
EndProcedure"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::BeginTransactionBeforeTryCatch,
            expect![[r#"
                BeginTransactionBeforeTryCatch @ 2:5..2:24
                  message: Метод 'НачатьТранзакцию' должен быть за пределами блока 'Попытка-Исключение' непосредственно перед оператором 'Попытка'
                  severity: Major"#]],
        );
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn test_case_insensitive() {
        let code = r#"Процедура Тест()
    НАЧАТЬТРАНЗАКЦИЮ();
    Данные();
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::BeginTransactionBeforeTryCatch,
            expect![[r#"
                BeginTransactionBeforeTryCatch @ 2:5..2:24
                  message: Метод 'НачатьТранзакцию' должен быть за пределами блока 'Попытка-Исключение' непосредственно перед оператором 'Попытка'
                  severity: Major"#]],
        );
    }

    #[test]
    fn begin_in_preproc_then_try_outside() {
        let code = r#"Процедура Тест()
    НачатьТранзакцию();
    #Если Сервер Тогда
    Попытка
        ЗаписатьДанные();
        ЗафиксироватьТранзакцию();
    Исключение
        ОтменитьТранзакцию();
        ВызватьИсключение;
    КонецПопытки;
    #Иначе
    Попытка
        ЗаписатьДанныеКлиента();
        ЗафиксироватьТранзакцию();
    Исключение
        ОтменитьТранзакцию();
        ВызватьИсключение;
    КонецПопытки;
    #КонецЕсли
КонецПроцедуры"#;

        let diagnostics = check_hir_diagnostic(code);
        let diags: Vec<_> = diagnostics
            .iter()
            .filter(|d| d.code == DiagnosticCode::BeginTransactionBeforeTryCatch)
            .collect();
        assert_eq!(
            diags.len(),
            0,
            "BeginTransaction immediately followed by a preprocessor block \
             where every active branch starts with `Попытка` should be valid \
             after the preproc-aware path lands."
        );
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn begin_in_preproc_asymmetric_then_try_else_missing() {
        let code = r#"Процедура Тест()
    НачатьТранзакцию();
    #Если Сервер Тогда
        Попытка
            ЗаписатьДанные();
            ЗафиксироватьТранзакцию();
        Исключение
            ОтменитьТранзакцию();
            ВызватьИсключение;
        КонецПопытки;
    #Иначе
        ЗаписатьБезТранзакции();
    #КонецЕсли
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::BeginTransactionBeforeTryCatch,
            expect![[r#"
                BeginTransactionBeforeTryCatch @ 2:5..2:24
                  message: Метод 'НачатьТранзакцию' должен быть за пределами блока 'Попытка-Исключение' непосредственно перед оператором 'Попытка'
                  severity: Major"#]],
        );
    }

    #[test]
    fn begin_inside_preproc_unchanged_behavior() {
        let code = r#"Процедура Тест()
    #Если Сервер Тогда
        НачатьТранзакцию();
        Попытка
            ЗаписатьДанные();
        Исключение
            ОтменитьТранзакцию();
        КонецПопытки;
    #КонецЕсли
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::BeginTransactionBeforeTryCatch,
            expect![[r#""#]],
        );
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn begin_in_preproc_no_else_branch_still_flagged() {
        let code = r#"Процедура Тест()
    НачатьТранзакцию();
    #Если Сервер Тогда
        Попытка
            ЗаписатьДанные();
            ЗафиксироватьТранзакцию();
        Исключение
            ОтменитьТранзакцию();
            ВызватьИсключение;
        КонецПопытки;
    #КонецЕсли
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::BeginTransactionBeforeTryCatch,
            expect![[r#"
                BeginTransactionBeforeTryCatch @ 2:5..2:24
                  message: Метод 'НачатьТранзакцию' должен быть за пределами блока 'Попытка-Исключение' непосредственно перед оператором 'Попытка'
                  severity: Major"#]],
        );
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn test_multiple_violations_in_one_module() {
        let code = r#"Процедура ПровестиДокумент()
    НачатьТранзакцию();
    ПодготовитьДанные();
    Попытка
        ЗаписатьДвижения();
    Исключение
        ОтменитьТранзакцию();
    КонецПопытки;
КонецПроцедуры

Функция ОбновитьОстатки()
    Попытка
        НачатьТранзакцию();
        ПересчитатьОстатки();
    Исключение
        ОтменитьТранзакцию();
    КонецПопытки;
    Возврат Истина;
КонецФункции

Процедура СинхронизироватьСправочник()
    НачатьТранзакцию();
    ОбновитьКэш();
    ЗафиксироватьТранзакцию();
КонецПроцедуры

Для каждого СтрокаТовара Из ТаблицаТоваров Цикл
    НачатьТранзакцию();
    ЛогироватьСтроку(СтрокаТовара);
    Попытка
        ОбновитьСтроку(СтрокаТовара);
        ЗафиксироватьТранзакцию();
    Исключение
        ОтменитьТранзакцию();
    КонецПопытки;
КонецЦикла;"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::BeginTransactionBeforeTryCatch,
            expect![[r#"
                BeginTransactionBeforeTryCatch @ 2:5..2:24
                  message: Метод 'НачатьТранзакцию' должен быть за пределами блока 'Попытка-Исключение' непосредственно перед оператором 'Попытка'
                  severity: Major
                BeginTransactionBeforeTryCatch @ 13:9..13:28
                  message: Метод 'НачатьТранзакцию' должен быть за пределами блока 'Попытка-Исключение' непосредственно перед оператором 'Попытка'
                  severity: Major
                BeginTransactionBeforeTryCatch @ 22:5..22:24
                  message: Метод 'НачатьТранзакцию' должен быть за пределами блока 'Попытка-Исключение' непосредственно перед оператором 'Попытка'
                  severity: Major
                BeginTransactionBeforeTryCatch @ 28:5..28:24
                  message: Метод 'НачатьТранзакцию' должен быть за пределами блока 'Попытка-Исключение' непосредственно перед оператором 'Попытка'
                  severity: Major"#]],
        );
    }

    #[test]
    fn a_branch_of_a_preprocessor_directive_is_checked_like_any_block() {
        let reported = |body: &str| -> Vec<u32> {
            let code = format!("Процедура Тест()\n{body}\nКонецПроцедуры\n");
            check_diagnostics_for(&code, DiagnosticCode::BeginTransactionBeforeTryCatch)
                .iter()
                .map(|d| range_to_line_col(&code, d.range).0 + 1)
                .collect()
        };
        let try_block =
            "Попытка\nЗафиксироватьТранзакцию();\nИсключение\nОтменитьТранзакцию();\nКонецПопытки;";
        let begin = "НачатьТранзакцию();";
        // Между началом и `Попытка` ничего не выполняется: внутри ветки, на выходе из
        // неё и на выходе из вложенных ветвлений.
        for body in [
            format!("#Если Сервер Тогда\n{begin}\n{try_block}\n#КонецЕсли"),
            format!("#Если Сервер Тогда\n{begin}\n#КонецЕсли\n{try_block}"),
            format!("#Если Клиент Тогда\nА = 1;\n#Иначе\n{begin}\n#КонецЕсли\n{try_block}"),
            format!(
                "#Если Сервер Тогда\nЕсли Х Тогда\n{begin}\nКонецЕсли;\n#КонецЕсли\n{try_block}"
            ),
        ] {
            assert_eq!(reported(&body), Vec::<u32>::new(), "{body}");
        }
        for body in [
            format!("#Если Сервер Тогда\n{begin}\nА = 1;\n{try_block}\n#КонецЕсли"),
            format!("#Если Сервер Тогда\n{begin}\n#КонецЕсли\nА = 1;\n{try_block}"),
            format!("#Если Сервер Тогда\n{begin}\n#Иначе\nА = 1;\n#КонецЕсли"),
        ] {
            assert_eq!(reported(&body), [3], "{body}");
        }
    }

    #[test]
    fn begin_under_matching_preproc_condition_before_next_preproc_try_is_valid() {
        let code = r#"Процедура Тест()
#Если Сервер Тогда
    НачатьТранзакцию();
#КонецЕсли
#Если Сервер Тогда
    Попытка
        ЗафиксироватьТранзакцию();
    Исключение
        ОтменитьТранзакцию();
    КонецПопытки;
#КонецЕсли
КонецПроцедуры"#;
        assert!(
            check_diagnostics_for(code, DiagnosticCode::BeginTransactionBeforeTryCatch).is_empty()
        );
    }

    #[test]
    fn nested_preproc_code_before_try_in_following_directive_is_not_skipped() {
        let code = r#"Процедура Тест(Флаг)
#Если Сервер Тогда
    Если Флаг Тогда
        НачатьТранзакцию();
    КонецЕсли;
#КонецЕсли
#Если Сервер Тогда
    #Если Не ВнешнееСоединение Тогда
        Подготовить();
    #КонецЕсли
    Попытка
        Записать();
    Исключение
        ВызватьИсключение;
    КонецПопытки;
#Иначе
    Попытка
        Прочитать();
    Исключение
        ВызватьИсключение;
    КонецПопытки;
#КонецЕсли
КонецПроцедуры"#;
        assert_eq!(
            check_diagnostics_for(code, DiagnosticCode::BeginTransactionBeforeTryCatch).len(),
            1
        );
    }

    #[test]
    fn module_defined_begin_transaction_inside_preproc_is_not_flagged() {
        let code = r#"Процедура НачатьТранзакцию(Соединение)
    Соединение.НачатьТранзакцию();
КонецПроцедуры

Процедура Тест(Соединение)
#Если Сервер Тогда
    НачатьТранзакцию(Соединение);
#КонецЕсли
КонецПроцедуры"#;
        assert!(
            check_diagnostics_for(code, DiagnosticCode::BeginTransactionBeforeTryCatch).is_empty()
        );
    }

    #[test]
    fn mobile_server_begin_before_server_try_is_valid() {
        let code = r#"Процедура Тест()
#Если Сервер Или МобильноеПриложениеСервер Тогда
    НачатьТранзакцию();
#КонецЕсли
#Если Сервер Тогда
    Попытка
        ЗафиксироватьТранзакцию();
    Исключение
        ОтменитьТранзакцию();
    КонецПопытки;
#КонецЕсли
КонецПроцедуры"#;
        assert!(
            check_diagnostics_for(code, DiagnosticCode::BeginTransactionBeforeTryCatch).is_empty()
        );
    }

    #[test]
    fn method_enclosing_preproc_condition_narrows_uncovered_begin() {
        let code = r#"#Если Сервер Тогда
Процедура Тест()
#Если Не ВнешнееСоединение Тогда
    НачатьТранзакцию();
#КонецЕсли
#Если Сервер И Не ВнешнееСоединение Тогда
    Попытка
        ЗафиксироватьТранзакцию();
    Исключение
        ОтменитьТранзакцию();
    КонецПопытки;
#КонецЕсли
КонецПроцедуры
#КонецЕсли"#;
        assert!(
            check_diagnostics_for(code, DiagnosticCode::BeginTransactionBeforeTryCatch).is_empty()
        );
    }

    #[test]
    fn shared_semicolon_after_preproc_endif_is_not_treated_as_statement_before_try() {
        let code = r#"Процедура Тест()
#Если Сервер Тогда
    НачатьТранзакцию()
#Иначе
    Подготовить()
#КонецЕсли
;
#Если Сервер Тогда
    Попытка
        ЗафиксироватьТранзакцию();
    Исключение
        ОтменитьТранзакцию();
    КонецПопытки;
#КонецЕсли
КонецПроцедуры"#;
        assert!(
            check_diagnostics_for(code, DiagnosticCode::BeginTransactionBeforeTryCatch).is_empty()
        );
    }

    #[test]
    fn deep_plain_if_nesting_and_many_empty_preproc_blocks_before_try() {
        let deep_if = format!(
            "Процедура Тест(Флаг)\n{}НачатьТранзакцию();\n{}Попытка\nЗафиксироватьТранзакцию();\nИсключение\nОтменитьТранзакцию();\nКонецПопытки;\nКонецПроцедуры",
            "Если Флаг Тогда\n".repeat(18),
            "КонецЕсли;\n".repeat(18),
        );
        assert!(check_diagnostics_for(&deep_if, DiagnosticCode::BeginTransactionBeforeTryCatch)
            .is_empty());

        let block = "#Если X Тогда\n#ИначеЕсли Y Тогда\n#ИначеЕсли Z Тогда\n#Иначе\n#КонецЕсли\n";
        let many_empty = format!(
            "Процедура Тест()\nНачатьТранзакцию();\n{}Попытка\nЗафиксироватьТранзакцию();\nИсключение\nОтменитьТранзакцию();\nКонецПопытки;\nКонецПроцедуры",
            block.repeat(15),
        );
        assert!(check_diagnostics_for(&many_empty, DiagnosticCode::BeginTransactionBeforeTryCatch)
            .is_empty());

        let nested_empty = "#Если Сервер Тогда\n#Если Клиент Тогда\n#КонецЕсли\n#КонецЕсли\n";
        let many_nested_empty = format!(
            "Процедура Тест()\n#Если Сервер Тогда\nНачатьТранзакцию();\n#КонецЕсли\n{}Действие();\nКонецПроцедуры",
            nested_empty.repeat(16),
        );
        assert_eq!(
            check_diagnostics_for(
                &many_nested_empty,
                DiagnosticCode::BeginTransactionBeforeTryCatch
            )
            .len(),
            1
        );

        let dead_method = "#Если Сервер И Не Сервер Тогда\nПроцедура Тест()\n#Если Сервер Тогда\nНачатьТранзакцию();\n#КонецЕсли\nКонецПроцедуры\n#КонецЕсли";
        assert!(check_diagnostics_for(dead_method, DiagnosticCode::BeginTransactionBeforeTryCatch)
            .is_empty());
    }
}
