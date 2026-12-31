use crate::define_metadata;
use crate::metadata::*;
use crate::BodyContext;
use crate::{Diagnostic, DiagnosticCode};
use hir::LocalRange;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Minor,
    scope: DiagnosticScope::All,
    modules: &[],
    minutes_to_fix: 2,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Design],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub fn from_hir(
    range: LocalRange,
    overlap_envs: hir::EnvScope,
    ctx: &BodyContext,
) -> Option<Diagnostic<LocalRange>> {
    if !overlap_envs.is_dead() {
        if let Some(decl) = ctx.decl() {
            let decl_scope = hir::EnvScope::from_mode_envs(decl.preproc_modes);
            if !decl_scope.is_dead() && !overlap_envs.may_overlap(decl_scope) {
                return None;
            }
        }
    }
    crate::simple_hir_diagnostic(
        DiagnosticCode::OneStatementPerLine,
        "Несколько операторов в одной строке",
        range,
        ctx,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::*;
    use expect_test::expect;
    #[test]
    fn test_one_statement_per_line() {
        let code = r#"А = 0;;
Если Истина Тогда

  А = 0;А = 1; // Диагностика должна сработать здесь
КонецЕсли

#Область ИмяОбласти

Если Истина Тогда Сообщить(А=1); F=0; КонецЕсли;

#КонецОбласти

А=1; А=2; А=3;

Процедура А()
 УспешноПодключено = ПодключитьВнешнююКомпоненту(
		#Если Клиент Тогда
			"C:\Projects\ETPAddin\Bin\Debug-Win32\AddInNative\AddInNative.dll",
		#Иначе
			"C:\Projects\ETPAddin\Bin\Debug-x64\AddInNative\AddInNative.dll",
		#КонецЕсли
			"ETP",
			ТипВнешнейКомпоненты.Native);
КонецПроцедуры"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::OneStatementPerLine,
            expect![[r#"
                OneStatementPerLine @ 4:9..4:14
                  message: Несколько операторов в одной строке
                  severity: Information
                OneStatementPerLine @ 9:34..9:37
                  message: Несколько операторов в одной строке
                  severity: Information
                OneStatementPerLine @ 13:6..13:9
                  message: Несколько операторов в одной строке
                  severity: Information
                OneStatementPerLine @ 13:11..13:14
                  message: Несколько операторов в одной строке
                  severity: Information"#]],
        );
    }

    #[test]
    fn test_one_statement_per_line_end_file() {
        let code = r#"А = 0;;
Ф=1; У=2; Е=3;

Асинх Процедура а()
    Существует = Ждать ФайлНаДиске.СуществуетАсинх();
КонецПроцедуры"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::OneStatementPerLine,
            expect![[r#"
                OneStatementPerLine @ 2:6..2:9
                  message: Несколько операторов в одной строке
                  severity: Information
                OneStatementPerLine @ 2:11..2:14
                  message: Несколько операторов в одной строке
                  severity: Information"#]],
        );
    }

    #[test]
    fn module_level_oneline_compound_with_sibling() {
        // A compound block statement header is not counted as a statement on its
        // line (its body statements are tracked instead). Здесь у Если нет тела
        // на этой строке, поэтому одиночный соседний вызов не помечается - это
        // осознанный недо-репорт ради отсутствия двойного счёта однострочного
        // составного оператора (см. is_compound_block_stmt).
        let code = "Если Истина Тогда КонецЕсли; Вызов();";
        check_diagnostics_snapshot_for(code, DiagnosticCode::OneStatementPerLine, expect![""]);
    }

    #[test]
    fn module_level_oneline_compound_body_still_flagged() {
        // The body statements crowding one line are still flagged.
        let code = "Если Истина Тогда А = 1; Б = 2; КонецЕсли;";
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::OneStatementPerLine,
            expect![[r#"
                OneStatementPerLine @ 1:26..1:31
                  message: Несколько операторов в одной строке
                  severity: Information"#]],
        );
    }

    #[test]
    fn test_no_multiple_statements() {
        let code = r#"
Процедура Тест()
    А = 1;
    Б = 2;
    В = 3;
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::OneStatementPerLine, expect![[r#""#]]);
    }

    #[test]
    fn test_preprocessor_exclusion() {
        let code = r#"
Процедура Тест()
    УспешноПодключено = ПодключитьВнешнююКомпоненту(
        #Если Клиент Тогда
            "C:\path1.dll",
        #Иначе
            "C:\path2.dll",
        #КонецЕсли
            "ETP",
            ТипВнешнейКомпоненты.Native);
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::OneStatementPerLine, expect![[r#""#]]);
    }

    #[test]
    fn module_level_oneline_compound_inside_preproc_matches_top_level() {
        for clean in [
            "#Если Сервер Тогда\nЕсли Истина Тогда А = 1; КонецЕсли;\n#КонецЕсли",
            "Если Условие1 Тогда\n    Если Истина Тогда А = 1; КонецЕсли;\nКонецЕсли",
            "Если Условие1 Тогда\n    #Если Сервер Тогда\n        Если Истина Тогда А = 1; КонецЕсли;\n    #КонецЕсли\nКонецЕсли",
        ] {
            assert!(
                check_diagnostics_for(clean, DiagnosticCode::OneStatementPerLine).is_empty(),
                "{clean}"
            );
        }

        let crowded = "#Если Сервер Тогда\nЕсли Истина Тогда А = 1; Б = 2; КонецЕсли;\n#КонецЕсли";
        check_diagnostics_snapshot_for(
            crowded,
            DiagnosticCode::OneStatementPerLine,
            expect![[r#"
                OneStatementPerLine @ 2:26..2:31
                  message: Несколько операторов в одной строке
                  severity: Information"#]],
        );
    }

    #[test]
    fn mutually_exclusive_preproc_branches_on_one_line_are_not_crowded() {
        for clean in [
            "Процедура Тест()\n    #Если Сервер Тогда А = 1; #Иначе А = 2; #КонецЕсли\nКонецПроцедуры",
            "Процедура Тест()\n    #Если Сервер Тогда А = 1; #КонецЕсли #Если Не Сервер Тогда Б = 2; #КонецЕсли\nКонецПроцедуры",
            "Процедура Тест()\n#Если Сервер Тогда\nСумма = 1\n#Иначе\nСумма = 2 #КонецЕсли + 3;\nКонецПроцедуры",
            "#Если Сервер Тогда\nСумма = 1\n#Иначе\nСумма = 2 #КонецЕсли + 3;",
            "Процедура Тест()\n    Сумма = \"А\"\n    #Если Сервер Тогда\n    #КонецЕсли\n    \"Б\"; Сумма = 2;\nКонецПроцедуры",
            "Процедура Тест()\n#Если Сервер Тогда\n    Возврат 1 +\n#КонецЕсли\n+ 2; Б = 3;\nКонецПроцедуры",
            "#Если ВебКлиент Тогда\nФункция Тест(А)\n#Если ВебКлиент Тогда\nВозврат\n#КонецЕсли\n#Если Клиент Тогда\n(А).Количество(); Б = 1;\n#КонецЕсли\nВозврат 0;\nКонецФункции\n#КонецЕсли",
            "Процедура Тест()\n#Если Сервер И Не Сервер Тогда\n#Если Клиент Тогда\nСумма = 1\n#Иначе\nСумма = 2\n#КонецЕсли\n+ 3; Б = 1;\n#КонецЕсли\nКонецПроцедуры",
        ] {
            assert!(
                check_diagnostics_for(clean, DiagnosticCode::OneStatementPerLine).is_empty(),
                "{clean}"
            );
        }

        for (src, expected) in [
            (
                "А = Новый Массив;\n#Если Сервер Тогда Сумма = 1 #КонецЕсли #Если Сервер Тогда + 3; #КонецЕсли\n(А).Добавить(1); Б = 1;",
                vec!["Б = 1"],
            ),
            (
                "Функция Тест(А)\n#Если ВебКлиент Тогда\nВозврат\n#КонецЕсли\n#Если Клиент Тогда\n(А).Количество(); Б = 1;\n#КонецЕсли\nВозврат 0;\nКонецФункции",
                vec!["Б = 1"],
            ),
            (
                "Процедура Тест(А)\n#Вставка\nА.Очистить();\n#КонецВставки\n#Если Сервер Тогда\n(А).Добавить(1); Б = 1;\n#КонецЕсли\nКонецПроцедуры",
                vec!["Б = 1"],
            ),
            (
                "Процедура Тест()\n#Если Сервер И Не Сервер Тогда\n    А = 1; (Б).В();\n#КонецЕсли\nКонецПроцедуры",
                vec!["(Б).В()"],
            ),
        ] {
            let diags = check_diagnostics_for(src, DiagnosticCode::OneStatementPerLine);
            assert_eq!(
                diags
                    .iter()
                    .map(|d| &src[std::ops::Range::<usize>::from(d.range)])
                    .collect::<Vec<_>>(),
                expected,
                "{src}"
            );
        }

        let crowded = "Процедура Тест()\n    #Если Сервер Тогда А = 1; Б = 2; #Иначе В = 3; #КонецЕсли\nКонецПроцедуры";
        check_diagnostics_snapshot_for(
            crowded,
            DiagnosticCode::OneStatementPerLine,
            expect![[r#"
                OneStatementPerLine @ 2:31..2:36
                  message: Несколько операторов в одной строке
                  severity: Information"#]],
        );

        for mixed in [
            "Процедура Тест()\n    А = 0; #Если Сервер Тогда Б = 1; #КонецЕсли\nКонецПроцедуры",
            "Процедура Тест()\n    #Если Сервер Тогда А = 1; #КонецЕсли Б = 2;\nКонецПроцедуры",
            "Процедура Тест()\n    #Если Сервер Тогда #Если Клиент Тогда А = 1; #КонецЕсли Б = 2; #КонецЕсли\nКонецПроцедуры",
            "Процедура Тест()\n    А = Новый Массив; (А).Добавить(1);\nКонецПроцедуры",
            "Процедура Тест()\n    (Получить()).Метод(); Б = 1;\nКонецПроцедуры",
        ] {
            assert_eq!(
                check_diagnostics_for(mixed, DiagnosticCode::OneStatementPerLine).len(),
                1,
                "{mixed}"
            );
        }
    }
}
