use crate::define_metadata;
use crate::metadata::*;
use crate::BodyContext;
use crate::{Diagnostic, DiagnosticCode};
use hir::LocalRange;
use syntax::{SyntaxKind, SyntaxNode, SyntaxToken};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Blocker,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 2,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Error],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

/// `Ждать` in a method declared without `Асинх`. Silent where the operator is not compiled:
/// in a module or a method no environment compiles and in an uncompiled `#Если` branch.
pub fn check_body(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    let code = DiagnosticCode::AwaitOutsideAsync;
    if ctx.is_disabled_with_metadata(code) || ctx.is_module_code() || is_async(ctx.root()) {
        return;
    }
    let mut awaits = ctx
        .nodes()
        .filter(|node| node.kind() == SyntaxKind::AWAIT_EXPR)
        .filter_map(|node| operator(&node).map(|token| (node, token)))
        .peekable();
    if awaits.peek().is_none() || ctx.module_metadata().compiles_nowhere() {
        return;
    }
    let infer = ctx.infer();
    if infer.owner_is_dead() {
        return;
    }
    for (node, token) in awaits {
        if super::platform_member_newer_than_min_version::in_uncompiled_stmt(
            ctx,
            &node,
            infer.uncompiled_stmts(),
        ) {
            continue;
        }
        let word = token.text();
        let message = match ctx.locale() {
            base_db::Locale::Ru => {
                format!("Оператор '{word}' допустим только в методе с признаком 'Асинх'")
            }
            base_db::Locale::En => {
                format!("The '{word}' operator is allowed only in a method declared 'Async'")
            }
        };
        acc.extend(crate::simple_hir_diagnostic(code, message, ctx.token_range(&token), ctx));
    }
}

fn is_async(method: &SyntaxNode) -> bool {
    method.children_with_tokens().any(|child| child.kind() == SyntaxKind::KW_ASYNC)
}

/// The keyword of `node`, when it is certainly the operator. `Ждать` is not a reserved word:
/// a variable or a method may carry this name, so `Ждать(А)`, `Ждать.Поле` and `Ждать + 1`
/// are left alone, and only a name, `Новый` or another `Ждать` after it settles the reading.
fn operator(node: &SyntaxNode) -> Option<SyntaxToken> {
    let keyword = node
        .children_with_tokens()
        .filter_map(|child| child.into_token())
        .find(|token| token.kind() == SyntaxKind::KW_AWAIT)?;
    let operand = std::iter::successors(keyword.next_token(), SyntaxToken::next_token)
        .find(|token| !token.kind().is_trivia())?;
    let inside = node.text_range().contains_range(operand.text_range());
    let starts_operand =
        matches!(operand.kind(), SyntaxKind::IDENT | SyntaxKind::KW_NEW | SyntaxKind::KW_AWAIT);
    (inside && starts_operand).then_some(keyword)
}

#[cfg(test)]
mod tests {
    use crate::{Diagnostic, DiagnosticCode};

    fn reported(source: &str, diagnostics: Vec<Diagnostic>) -> Vec<(usize, String)> {
        diagnostics
            .into_iter()
            .filter(|diag| diag.code == DiagnosticCode::AwaitOutsideAsync)
            .map(|diag| {
                let start = usize::from(diag.range.start());
                let text = source[start..usize::from(diag.range.end())].to_string();
                (source[..start].matches('\n').count() + 1, text)
            })
            .collect()
    }

    fn check(source: &str) -> Vec<(usize, String)> {
        reported(source, crate::test_utils::check_hir_diagnostic(source))
    }

    fn method(body: &str) -> String {
        format!("Процедура Тест(Обещание)\n{body}\nКонецПроцедуры\n")
    }

    #[test]
    fn the_operator_needs_an_async_method() {
        for (body, word) in [
            ("Ждать ПредупреждениеАсинх(\"Готово\");", "Ждать"),
            ("Ответ = ждать ВопросАсинх(1);", "ждать"),
            ("Если Ждать ВопросАсинх(1) Тогда КонецЕсли;", "Ждать"),
            ("Сообщить(Ждать Обещание);", "Ждать"),
            ("Ждать Новый Обещание(1);", "Ждать"),
            ("Ждать // пауза\n Обещание;", "Ждать"),
            ("Await Обещание;", "Await"),
        ] {
            let source = method(body);
            assert_eq!(check(&source), [(2, word.to_string())], "{body}");
            for keyword in ["Асинх", "Async"] {
                let source = format!("{keyword} {source}");
                assert!(check(&source).is_empty(), "{keyword}: {body}");
            }
        }
    }

    #[test]
    fn each_method_is_judged_by_its_own_header() {
        let source = "&НаКлиенте\nАсинх Функция Первая()\n    Возврат Ждать А();\nКонецФункции\n\n\
                      &НаКлиенте\nФункция Вторая()\n    Ждать А();\n    Возврат Ждать Б();\nКонецФункции\n";
        assert_eq!(check(source), [(8, "Ждать".to_string()), (9, "Ждать".to_string())]);
    }

    #[test]
    fn a_name_spelled_like_the_operator_is_not_reported() {
        for body in [
            "Ждать(5);",
            "Ждать (Обещание);",
            "А = Ждать;",
            "А = Ждать + 1;",
            "А = Ждать.Поле;",
            "Если Ждать И Обещание Тогда КонецЕсли;",
            "Пока Ждать Цикл КонецЦикла;",
            "Возврат Ждать",
            "Обещание.Ждать(5);",
            "А = \"Ждать Обещание\";",
            "// Ждать Обещание;",
        ] {
            assert!(check(&method(body)).is_empty(), "{body}");
        }
    }

    #[test]
    fn code_the_platform_does_not_compile_is_not_reported() {
        let removed = "&ИзменениеИКонтроль(\"Тест\")\nПроцедура Расш_Тест(Обещание)\n\
                       #Удаление\n    Ждать Обещание;\n#КонецУдаления\nКонецПроцедуры\n";
        assert!(check(removed).is_empty());

        let in_server_module = |source: &str| {
            let diagnostics = crate::test_utils::check_cfe_at_with_db(
                "CommonModules/Caller/Ext/Module.bsl",
                source,
                {
                    let mut builder = test_fixture::CfeFixtureBuilder::new("");
                    builder.add_base_module("Caller", source);
                    builder.build()
                },
                &[],
                crate::DiagnosticsConfig::all_enabled(),
                |_| {},
                |_, ctx| crate::diagnostics(ctx),
            );
            reported(source, diagnostics)
        };
        let plain = method("    Ждать Обещание;");
        assert_eq!(in_server_module(&plain).len(), 1);
        let branch = method("#Если ВебКлиент Тогда\n    Ждать Обещание;\n#КонецЕсли");
        assert!(in_server_module(&branch).is_empty());
        let whole = format!("#Если ВебКлиент Тогда\n{plain}#КонецЕсли\n");
        assert!(in_server_module(&whole).is_empty());
    }
}
