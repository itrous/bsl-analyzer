use crate::define_metadata;
use crate::metadata::*;
use crate::BodyContext;
use crate::{Diagnostic, DiagnosticCode, Fix, TextEdit};
use hir::LocalRange;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Minor,
    scope: DiagnosticScope::All,
    modules: &[],
    minutes_to_fix: 1,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Badpractice],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub fn from_hir(
    range: LocalRange,
    uncovered_envs: hir::EnvScope,
    ctx: &BodyContext,
) -> Option<Diagnostic<LocalRange>> {
    let code = DiagnosticCode::SemicolonPresence;

    if ctx.is_disabled_with_metadata(code) {
        return None;
    }

    if let Some(decl) = ctx.decl() {
        let decl_scope = hir::EnvScope::from_mode_envs(decl.preproc_modes);
        if !uncovered_envs.may_overlap(decl_scope) {
            return None;
        }
    }

    Some(Diagnostic {
        code,
        message: "Пропущена точка с запятой в конце выражения".to_string(),
        severity: ctx.severity(code),
        range,
        tags: ctx.tags(code),
        fixes: vec![Fix::safe(
            "Добавить точку с запятой",
            vec![TextEdit { range: LocalRange::empty(range.end()), new_text: ";".to_string() }],
        )],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::*;
    use expect_test::expect;
    #[test]
    fn test_semicolon_presence() {
        let code = r#"А = 0;
Если Истина Тогда
  А = 0;
  А = 0           // Диагностика должна сработать здесь
КонецЕсли         // и здесь

#Область ИмяОбласти

#КонецОбласти

Асинх Процедура а()
    Существует = Ждать ФайлНаДиске.СуществуетАсинх();
КонецПроцедуры

Процедура ОшибкаРазбора()
    Для ЭлементСтруктуры Из КакаятоСтруктура Цикл // Здесь ошибки не будет, т.к. ошибка разбора

    КонецЦикла;  // Здесь ошибки не будет, т.к. ошибка разбора
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::SemicolonPresence,
            expect![[r#"
            SemicolonPresence @ 4:7..4:8
              message: Пропущена точка с запятой в конце выражения
              severity: Information
            SemicolonPresence @ 5:1..5:10
              message: Пропущена точка с запятой в конце выражения
              severity: Information"#]],
        );
    }

    #[test]
    fn test_no_missing_semicolons() {
        let code = r#"
Процедура Тест()
    А = 1;
    Б = 2;
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::SemicolonPresence, expect![[r#""#]]);
    }

    /// Точка с запятой отделена от оператора комментарием: тривия
    /// принадлежит предку, поэтому непосредственным соседом она не будет
    /// никогда, а поиск обязан шагать через тривию любого вида.
    #[test]
    fn test_comment_between_statement_and_semicolon() {
        let code = "Процедура П()\n    А = 1 // комментарий\n    ;\nКонецПроцедуры\n";
        check_diagnostics_snapshot_for(code, DiagnosticCode::SemicolonPresence, expect![[r#""#]]);
    }

    #[test]
    fn test_label_no_semicolon_required() {
        let code = r#"
Процедура Тест()
    ~Метка:
    А = 1;
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::SemicolonPresence, expect![[r#""#]]);
    }

    #[test]
    fn test_return_without_semicolon_before_endif() {
        let code = r#"Процедура Тест()
    Если Истина Тогда
        Возврат
    КонецЕсли;
КонецПроцедуры"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::SemicolonPresence,
            expect![[r#"
            SemicolonPresence @ 3:9..3:16
              message: Пропущена точка с запятой в конце выражения
              severity: Information"#]],
        );
    }

    #[test]
    fn statements_under_a_preprocessor_directive_are_checked() {
        let code = r#"Процедура Тест()
#Если Сервер Тогда
    А = 1
#ИначеЕсли Клиент Тогда
    А = 2;
    А = 3
#Иначе
    А = 4
#КонецЕсли
КонецПроцедуры"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::SemicolonPresence,
            expect![[r#"
            SemicolonPresence @ 3:9..3:10
              message: Пропущена точка с запятой в конце выражения
              severity: Information
            SemicolonPresence @ 6:9..6:10
              message: Пропущена точка с запятой в конце выражения
              severity: Information
            SemicolonPresence @ 8:9..8:10
              message: Пропущена точка с запятой в конце выражения
              severity: Information"#]],
        );
    }

    #[test]
    fn expression_continuing_after_preproc_endif_does_not_require_branch_semicolons() {
        for code in [
            "Процедура Тест()\n#Если Сервер Тогда\nСумма = 1\n#Иначе\nСумма = 2\n#КонецЕсли\n+ 3;\nКонецПроцедуры",
            "Процедура Тест()\n#Если Сервер Тогда\nСумма = 1\n#Иначе\nСумма = 2\n#КонецЕсли\n;\nКонецПроцедуры",
            "Процедура Тест()\n#Если Сервер Тогда\nТекст = \"А\"\n#Иначе\nТекст = \"Б\"\n#КонецЕсли\n\"В\";\nКонецПроцедуры",
            "Процедура Тест()\n#Если Сервер Тогда\nСумма = 1\n#КонецЕсли\n#Если Не Сервер Тогда\nСумма = 2\n#Иначе\n// пусто\n#КонецЕсли\n+ 3;\nКонецПроцедуры",
            "#Если Сервер Тогда\nПроцедура Тест()\n#Если Не ВнешнееСоединение Тогда\nСумма = 1\n#КонецЕсли\n#Если Не Сервер Или ВнешнееСоединение Тогда\nСумма = 2\n#КонецЕсли\n;\nКонецПроцедуры\n#КонецЕсли",
            "#Если Сервер Тогда Процедура Тест()\n#Если Не ВнешнееСоединение Тогда\nСумма = 1\n#КонецЕсли\n#Если Не Сервер Или ВнешнееСоединение Тогда\nСумма = 2\n#КонецЕсли\n;\nКонецПроцедуры\n#КонецЕсли",
        ] {
            assert!(
                check_diagnostics_for(code, DiagnosticCode::SemicolonPresence).is_empty(),
                "{code}"
            );
        }

        let missing_before_next_stmt = "Процедура Тест()\n#Если Сервер Тогда\nСумма = 1\n#Иначе\nСумма = 2\n#КонецЕсли\nБ = 3;\nКонецПроцедуры";
        assert_eq!(
            check_diagnostics_for(missing_before_next_stmt, DiagnosticCode::SemicolonPresence)
                .len(),
            2
        );

        let compatible_next_branch = "Процедура Тест()\n#Если Сервер Тогда\nСумма = 1\n#КонецЕсли\n#Если Клиент Тогда\nХ = 2\n#КонецЕсли;\nКонецПроцедуры";
        assert_eq!(
            check_diagnostics_for(compatible_next_branch, DiagnosticCode::SemicolonPresence).len(),
            1
        );
    }
}
