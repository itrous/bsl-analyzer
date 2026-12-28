use crate::define_metadata;
use crate::metadata::*;
use crate::AnalysisContext;
use crate::{Diagnostic, DiagnosticCode, Fix, TextEdit};
use hir::LocalRange;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Critical,
    scope: DiagnosticScope::All,
    modules: &[],
    minutes_to_fix: 5,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Badpractice],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub fn from_hir(range: LocalRange, ctx: &AnalysisContext) -> Option<Diagnostic<LocalRange>> {
    crate::simple_hir_diagnostic(
        DiagnosticCode::UsingGoto,
        "Оператор \"Перейти\" не должен использоваться",
        range,
        ctx,
    )
}

/// A label left behind after its last jump was removed.
pub fn label_from_hir(
    name: &str,
    needs_space: bool,
    before_comment: bool,
    range: LocalRange,
    ctx: &AnalysisContext,
) -> Option<Diagnostic<LocalRange>> {
    let mut diagnostic = crate::simple_hir_diagnostic(
        DiagnosticCode::UsingGoto,
        format!("На метку \"{name}\" нет перехода, удалите её"),
        range,
        ctx,
    )?;
    let new_text = if needs_space { " ".to_string() } else { String::new() };
    let label = format!("Удалить метку \"{name}\"");
    let edits = vec![TextEdit { range, new_text }];
    // Without the label the comment can be left alone on its line, and a suppression directive
    // in it then covers the code below instead of that line.
    let fix = if before_comment { Fix::manual(label, edits) } else { Fix::safe(label, edits) };
    diagnostic.fixes = vec![fix];
    Some(diagnostic)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::check_diagnostics_snapshot_for;
    use crate::test_utils::check_hir_diagnostic;
    use expect_test::expect;
    #[test]
    fn test_using_goto() {
        let code = r#"Процедура БезПерейти()

    // Тут код

КонецПроцедуры

Процедура СПерейти()

    Перейти ~а;
    // Тут код
    ~а: // Вот такой маневр

КонецПроцедуры

Процедура РеализацияЦиклаСПерейти()

    Сч = 0;
    ~Петля: Сообщить(СтрШаблон("Сч = %1", Сч));
    Сч = Сч + 1;

    Если Сч < 10 Тогда

        Перейти ~Петля;

    КонецЕсли;

КонецПроцедуры

Процедура ПравильныйЦикл()

    Для Сч = 0 По 10 Цикл

        Сообщить(СтрШаблон("Сч = %1", Сч))

    КонецЦикла;

КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingGoto,
            expect![[r#"
            UsingGoto @ 9:5..9:15
              message: Оператор "Перейти" не должен использоваться
              severity: Warning
            UsingGoto @ 23:9..23:23
              message: Оператор "Перейти" не должен использоваться
              severity: Warning"#]],
        );
    }

    #[test]
    fn test_no_goto() {
        let code = r#"
Процедура Тест()
    Для Сч = 0 По 10 Цикл
        Сообщить(Сч);
    КонецЦикла;
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(code, DiagnosticCode::UsingGoto, expect![[r#""#]]);
    }

    /// The orphan labels of `code`: the text each finding covers and the code with it removed.
    fn orphan_labels(code: &str) -> Vec<(String, String)> {
        check_hir_diagnostic(code)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::UsingGoto && !d.fixes.is_empty())
            .map(|d| {
                let covered = code[std::ops::Range::<usize>::from(d.range)].to_string();
                let edit = &d.fixes[0].edits[0];
                let mut fixed = code.to_string();
                fixed.replace_range(std::ops::Range::<usize>::from(edit.range), &edit.new_text);
                (covered, fixed)
            })
            .collect()
    }

    #[test]
    fn a_label_without_a_jump_is_reported_and_removed_alone() {
        let code = "Процедура Тест()\n    ~Остаток:\n    Сообщить(\"Тест\");\nКонецПроцедуры\n";
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingGoto,
            expect![[r#"
                UsingGoto @ 2:5..2:14
                  message: На метку "Остаток" нет перехода, удалите её
                  severity: Warning"#]],
        );
        let found = orphan_labels(code);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, "~Остаток:");
        assert_eq!(found[0].1, code.replace("~Остаток:", ""));
        assert!(orphan_labels(&found[0].1).is_empty());
    }

    #[test]
    fn a_label_flush_between_two_words_leaves_a_space() {
        let code = "Процедура Тест()\n    Если Да() Тогда~М:А();КонецЕсли;\nКонецПроцедуры\n";
        let found = orphan_labels(code);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].1.contains("Тогда А();"), "{}", found[0].1);
    }

    /// `BSLLS-off` behind code mutes its own line, and alone on a line everything below it.
    #[test]
    fn a_label_before_a_comment_is_not_removed_in_a_batch() {
        let safe = |line: &str| {
            let code = format!("Процедура Тест()\n    {line}\n    А = 1;\nКонецПроцедуры\n");
            let found = check_hir_diagnostic(&code);
            let label = found.iter().find(|d| d.code == DiagnosticCode::UsingGoto);
            label.expect("the label is reported").fixes[0].safe_for_fix_all
        };
        assert!(!safe("~М: // BSLLS:MagicNumber-off"));
        assert!(!safe("~М:// Пояснение"));
        assert!(safe("~М:"));
        assert!(safe("~М: Б = 1; // Пояснение"));
    }

    #[test]
    fn a_label_some_jump_names_is_not_reported_on_its_own() {
        for code in [
            "Процедура Тест()\n    Перейти ~Конец;\n    ~КОНЕЦ:\nКонецПроцедуры\n",
            "Procedure Test()\n    ~Loop:\n    Goto ~loop;\nEndProcedure\n",
            "Процедура Тест()\n    Перейти ~Возврат;\n    ~Возврат:\nКонецПроцедуры\n",
            // Only one branch of the directive jumps.
            "Процедура Тест()\n#Если Сервер Тогда\n    Перейти ~М;\n#КонецЕсли\n    ~М:\n\
             КонецПроцедуры\n",
            // The jump is removed, the label belongs to the same removed text.
            "Процедура Тест()\n#Удаление\n    Перейти ~М;\n#КонецУдаления\n    ~М:\n\
             КонецПроцедуры\n",
            "Перейти ~М;\n~М:\nСообщить(1);\n",
        ] {
            assert!(orphan_labels(code).is_empty(), "{code}");
        }
    }

    #[test]
    fn a_jump_of_another_body_does_not_reach_the_label() {
        let code = "Процедура Первая()\n    ~М:\nКонецПроцедуры\n\n\
                    Процедура Вторая()\n    Перейти ~М;\n    ~М:\nКонецПроцедуры\n\n~М:\nА = 1;\n";
        assert_eq!(orphan_labels(code).len(), 2, "the first method and the module code");
    }

    #[test]
    fn text_that_only_looks_like_a_label_is_silent() {
        let code = "Процедура Тест()\n    // ~М:\n    Сообщить(\"~М:\");\nКонецПроцедуры\n";
        assert!(orphan_labels(code).is_empty());
    }

    #[test]
    fn the_text_under_change_control_is_not_reported() {
        let code =
            "&ИзменениеИКонтроль(\"Тест\")\nПроцедура Расш_Тест()\n    ~М:\nКонецПроцедуры\n";
        assert!(orphan_labels(code).is_empty());
    }
}
