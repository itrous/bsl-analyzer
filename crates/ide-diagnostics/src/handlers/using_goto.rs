use crate::define_metadata;
use crate::metadata::*;
use crate::{AnalysisContext, BodyContext};
use crate::{Diagnostic, DiagnosticCode, Fix, TextEdit};
use hir::LocalRange;
use intern::NormName;
use syntax::{NodeOrToken, SyntaxElement, SyntaxKind, SyntaxToken};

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
    range: LocalRange,
    ctx: &BodyContext,
) -> Option<Diagnostic<LocalRange>> {
    let mut diagnostic = crate::simple_hir_diagnostic(
        DiagnosticCode::UsingGoto,
        format!("На метку \"{name}\" нет перехода, удалите её"),
        range,
        ctx,
    )?;
    if let Some(fix) = remove_label_fix(name, range, ctx) {
        diagnostic.fixes = vec![fix];
    }
    Some(diagnostic)
}

fn remove_label_fix(name: &str, range: LocalRange, ctx: &BodyContext) -> Option<Fix<LocalRange>> {
    let raw = range.in_root();
    let tilde = ctx.root().token_at_offset(raw.start()).right_biased()?;
    let colon = ctx.root().token_at_offset(raw.end()).left_biased()?;
    if tilde.kind() != SyntaxKind::TILDE || colon.kind() != SyntaxKind::COLON {
        return None;
    }

    // Do not offer a deletion edit that would wipe out a comment embedded inside a multi-line label.
    let mut cursor = Some(tilde.clone());
    while let Some(tok) = cursor {
        if tok.kind() == SyntaxKind::COMMENT {
            return None;
        }
        if tok == colon {
            break;
        }
        cursor = next_token_past_empty(&tok);
    }

    let needs_space = syntax::prev_token_past_empty(&tilde).is_some_and(|t| !t.kind().is_trivia())
        && next_token_past_empty(&colon).is_some_and(|t| !t.kind().is_trivia());

    let new_text = if needs_space { " ".to_string() } else { String::new() };
    let label = format!("Удалить метку \"{name}\"");
    let edits = vec![TextEdit { range, new_text }];

    // Leave out of `source.fixAll` when a comment (or another label that could also be removed
    // before a comment) follows on the same line without intervening code, or when an extension
    // controls this base method via `&ИзменениеИКонтроль`.
    let safe = !after_label_forbids_fix_all(&colon) && !controlled_by_extension(ctx);
    let fix = if safe { Fix::safe(label, edits) } else { Fix::manual(label, edits) };
    Some(fix)
}

/// Checks only up to the first non-whitespace, non-`;` token on the same line, so a run of
/// labels on one line stays linear in line length. Stopping conservatively on an adjacent
/// `LABEL_STMT` keeps `~М1: ~М2: // BSLLS-off` out of `source.fixAll` without rescanning.
fn after_label_forbids_fix_all(colon: &SyntaxToken) -> bool {
    let mut cur = next_token_past_empty(colon);
    while let Some(tok) = cur {
        match tok.kind() {
            SyntaxKind::WHITESPACE | SyntaxKind::SEMICOLON => {}
            SyntaxKind::COMMENT => return true,
            SyntaxKind::NEWLINE => return false,
            _ => return tok.parent().is_some_and(|p| p.kind() == SyntaxKind::LABEL_STMT),
        }
        cur = next_token_past_empty(&tok);
    }
    false
}

fn controlled_by_extension(ctx: &BodyContext) -> bool {
    let Some(decl) = ctx.decl() else {
        return false;
    };
    let name = NormName::intern(decl.name.as_str());
    ctx.sibling_body_roots().iter().any(|root| {
        root.descendants()
            .filter(|n| matches!(n.kind(), SyntaxKind::PROCEDURE_DEF | SyntaxKind::FUNCTION_DEF))
            .filter_map(|method| hir::extract_change_and_validate(&method))
            .any(|change| NormName::intern(&change.target) == name)
    })
}

fn next_token_past_empty(token: &SyntaxToken) -> Option<SyntaxToken> {
    let mut from: SyntaxElement = NodeOrToken::Token(token.clone());
    loop {
        if let Some(neighbour) = from.next_sibling_or_token() {
            if let Some(found) = first_token_past_empty(neighbour) {
                return Some(found);
            }
        }
        let parent = match &from {
            NodeOrToken::Token(t) => t.parent(),
            NodeOrToken::Node(n) => n.parent(),
        }?;
        from = NodeOrToken::Node(parent);
    }
}

fn first_token_past_empty(start: SyntaxElement) -> Option<SyntaxToken> {
    let mut current = Some(start);
    while let Some(element) = current {
        match &element {
            NodeOrToken::Token(t) => return Some(t.clone()),
            NodeOrToken::Node(n) => {
                if let Some(found) = n.first_child_or_token().and_then(first_token_past_empty) {
                    return Some(found);
                }
            }
        }
        current = element.next_sibling_or_token();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{
        apply_edits, check_diagnostics_snapshot_for, check_file_diagnostics, check_hir_diagnostic,
        check_hir_diagnostic_with_fixtures,
    };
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
                let fixed = apply_edits(code, &d.fixes[0].edits);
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
        assert!(!safe("~М:; // BSLLS:SelfAssign-off"));
        assert!(!safe("~М1: ~М2: // BSLLS:SelfAssign-off"));
        assert!(!safe("А = А; ~М: // Строка"));
        assert!(safe("~М:"));
        assert!(safe("~М: Б = 1; // Пояснение"));
    }

    #[test]
    fn label_between_statement_and_type_comment_does_not_reattach_comment_in_fix_all() {
        let code = "Процедура П(А)\n    А = А; ~М: // Строка\nКонецПроцедуры\n";
        let diags = check_file_diagnostics(code);
        assert!(diags.iter().any(|d| d.code == DiagnosticCode::SelfAssign));
        let edits: Vec<_> = diags
            .iter()
            .filter(|d| d.code == DiagnosticCode::UsingGoto)
            .flat_map(|d| &d.fixes)
            .filter(|f| f.safe_for_fix_all)
            .flat_map(|f| f.edits.clone())
            .collect();
        assert!(edits.is_empty());
        assert!(check_file_diagnostics(&apply_edits(code, &edits))
            .iter()
            .any(|d| d.code == DiagnosticCode::SelfAssign));
    }

    #[test]
    fn empty_statement_and_label_before_suppression_do_not_hide_following_finding() {
        let code =
            "Процедура Тест()\n    ~М:; // BSLLS:SelfAssign-off\n    Б = Б;\nКонецПроцедуры\n";
        let diags = check_file_diagnostics(code);
        assert!(diags.iter().any(|d| d.code == DiagnosticCode::SelfAssign));
        let edits: Vec<_> = diags
            .iter()
            .filter(|d| {
                matches!(d.code, DiagnosticCode::UsingGoto | DiagnosticCode::EmptyStatement)
            })
            .flat_map(|d| &d.fixes)
            .filter(|f| f.safe_for_fix_all)
            .flat_map(|f| f.edits.clone())
            .collect();
        let after = apply_edits(code, &edits);
        assert!(check_file_diagnostics(&after)
            .iter()
            .any(|d| d.code == DiagnosticCode::SelfAssign));
    }

    #[test]
    fn a_comment_inside_a_multiline_label_is_not_deleted() {
        let code = "Процедура П()\n~М // Не менять порядок\n: Сообщить(1);\nКонецПроцедуры\n";
        let diags: Vec<_> = check_hir_diagnostic(code)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::UsingGoto)
            .collect();
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(diags[0].fixes.is_empty(), "must not offer a fix that deletes the comment");
    }

    #[test]
    fn a_label_some_jump_names_is_not_reported_on_its_own() {
        for code in [
            "Процедура Тест()\n    Перейти ~Конец;\n    ~КОНЕЦ:\nКонецПроцедуры\n",
            "Procedure Test()\n    ~Loop:\n    Goto ~loop;\nEndProcedure\n",
            "Процедура Тест()\n    Перейти ~Возврат;\n    ~Возврат:\nКонецПроцедуры\n",
            "Процедура Тест()\n    Перейти ~Перейти;\n    ~Перейти:\nКонецПроцедуры\n",
            "Procedure Test()\n    Goto ~Goto;\n    ~goto:\nEndProcedure\n",
            // Only one branch of the directive jumps.
            "Процедура Тест()\n#Если Сервер Тогда\n    Перейти ~М;\n#КонецЕсли\n    ~М:\n\
             КонецПроцедуры\n",
            // The jump is removed, the label belongs to the same removed text.
            "Процедура Тест()\n#Удаление\n    Перейти ~М;\n#КонецУдаления\n    ~М:\n\
             КонецПроцедуры\n",
            "Процедура Тест()\n#Удаление\n    Перейти ~Перейти;\n#КонецУдаления\n    ~Перейти:\n\
             КонецПроцедуры\n",
            "Перейти ~М;\n~М:\nСообщить(1);\n",
        ] {
            assert!(orphan_labels(code).is_empty(), "{code}");
        }
    }

    #[test]
    fn member_named_goto_does_not_mask_an_orphan_label() {
        for code in [
            "Процедура Тест()\n    А = Объект.Перейти\n    М = 1;\n    ~М:\nКонецПроцедуры\n",
            "Процедура Тест()\n#Удаление\n    А = Объект.Перейти\n    М = 1;\n#КонецУдаления\n    ~М:\nКонецПроцедуры\n",
        ] {
            assert_eq!(orphan_labels(code).len(), 1, "{code}");
        }
    }

    #[test]
    fn a_method_split_by_conditional_directive_does_not_report_shared_label() {
        for code in [
            "#Если Не Сервер Тогда\nПроцедура П()\n    Перейти ~М;\n#Иначе\nПроцедура П()\n#КонецЕсли\n    Сообщить(1);\n    ~М: Возврат;\nКонецПроцедуры\n",
            "#Если Сервер Тогда\nПроцедура П()\n#Иначе\nПроцедура П()\n    Перейти ~М;\n#КонецЕсли\n    Сообщить(1);\n    ~М: Возврат;\nКонецПроцедуры\n",
            "Процедура П()\n    ~М: Возврат;\n#Если Не Сервер Тогда\n    Перейти ~М;\nКонецПроцедуры\n#Иначе\nКонецПроцедуры\n#КонецЕсли\n",
            // Conditionally opened/closed method sharing a jump with module-level code.
            "#Если Сервер Тогда\nПроцедура П()\n#КонецЕсли\nПерейти ~М;\n#Если Сервер Тогда\n~М: Возврат;\nКонецПроцедуры\n#КонецЕсли\n#Если Не Сервер Тогда\n~М: Сообщить(1);\n#КонецЕсли\n",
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

    #[test]
    fn base_method_under_extension_change_control_keeps_fix_manual() {
        for (ext_path, base_path) in [
            (
                "/ext/CommonModules/ОбщийМодуль/Ext/Module.bsl",
                "/base/CommonModules/ОбщийМодуль/Ext/Module.bsl",
            ),
            (
                "/ext/CommonCommands/Печать/Ext/CommandModule.bsl",
                "/base/CommonCommands/Печать/Ext/CommandModule.bsl",
            ),
            (
                "/ext/Catalogs/Товары/Commands/Печать/CommandModule.bsl",
                "/base/Catalogs/Товары/Commands/Печать/Ext/CommandModule.bsl",
            ),
            (
                "/ext/DocumentJournals/Продажи/Commands/Печать/CommandModule.bsl",
                "/base/DocumentJournals/Продажи/Commands/Печать/Ext/CommandModule.bsl",
            ),
        ] {
            let fixture = format!(
                r#"
//- {ext_path}
&ИзменениеИКонтроль("Цель")
Процедура Расш_Цель()
    #Вставка
    Перейти ~М;
    #КонецВставки
    Сообщить(1);
    ~М: Возврат;
КонецПроцедуры

//- {base_path}
Процедура Цель()
    Сообщить(1);
    ~М: Возврат;
КонецПроцедуры
"#
            );
            let diags = check_hir_diagnostic_with_fixtures(&fixture);
            let label = diags
                .iter()
                .find(|d| d.code == DiagnosticCode::UsingGoto)
                .unwrap_or_else(|| panic!("orphan label reported in base ({base_path})"));
            assert!(!label.fixes.is_empty());
            assert!(
                !label.fixes[0].safe_for_fix_all,
                "base method controlled by &ИзменениеИКонтроль must not be auto-edited ({base_path})"
            );
        }
    }
}
