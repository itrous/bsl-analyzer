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
/// in a module or a method no environment compiles, in an uncompiled `#Если` branch, and
/// inside torn `#Если` expression fragments whose selected branch depends on the target
/// environment.
///
/// shortcut: module-level initialization code (`ctx.is_module_code()`) is skipped until
/// platform semantics for top-level `Ждать` are verified separately, and `&ИзменениеИКонтроль`
/// methods are skipped because their effective `Асинх` header belongs to the base method
/// while the extension weaving/effective passes disable `body_env` (same boundary as
/// `PlatformMemberNewerThanMinVersion`).
pub fn check_body(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    let code = DiagnosticCode::AwaitOutsideAsync;
    if ctx.is_disabled_with_metadata(code)
        || ctx.is_module_code()
        || async_modifier_token(ctx.root()).is_some()
        || ctx
            .decl()
            .is_some_and(|decl| decl.directives.contains(&hir::AnnotationKind::ChangeAndValidate))
    {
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
    let uncompiled = super::platform_member_newer_than_min_version::UncompiledStmts::new(
        infer.uncompiled_stmts(),
    );
    let torn = ctx.body().has_torn_conditionals().then(|| hir::TornGroups::new(ctx.root()));
    for (node, token) in awaits {
        if uncompiled.contains_node(ctx, &node)
            || torn.as_ref().is_some_and(|groups| groups.overlaps(token.text_range()))
        {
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

/// The `Асинх`/`Async` modifier token of a method declaration, stopping at
/// `Процедура`/`Функция` so a method named `Асинх`/`Async` is not treated as async.
pub(crate) fn async_modifier_token(method: &SyntaxNode) -> Option<SyntaxToken> {
    for child in method.children_with_tokens() {
        match child.kind() {
            SyntaxKind::KW_ASYNC => return child.into_token(),
            SyntaxKind::KW_PROCEDURE | SyntaxKind::KW_FUNCTION => return None,
            _ => {}
        }
    }
    None
}

/// The keyword of `node`, when it is certainly the operator. `Ждать` is not a reserved word:
/// a variable or a method may carry this name, so `Ждать(А)`, `Ждать.Поле` and `Ждать + 1`
/// are left alone, while any expression starter that cannot follow a variable or method name
/// settles the reading.
fn operator(node: &SyntaxNode) -> Option<SyntaxToken> {
    let keyword = node
        .children_with_tokens()
        .filter_map(|child| child.into_token())
        .find(|token| token.kind() == SyntaxKind::KW_AWAIT)?;
    let operand = std::iter::successors(keyword.next_token(), SyntaxToken::next_token)
        .find(|token| !token.kind().is_trivia())?;
    let inside = node.text_range().contains_range(operand.text_range());
    let starts_operand = matches!(
        operand.kind(),
        SyntaxKind::IDENT
            | SyntaxKind::KW_NEW
            | SyntaxKind::KW_AWAIT
            | SyntaxKind::QUESTION
            | SyntaxKind::KW_NOT
            | SyntaxKind::FLOAT
            | SyntaxKind::DECIMAL
            | SyntaxKind::STRING
            | SyntaxKind::STRING_START
            | SyntaxKind::DATE
            | SyntaxKind::KW_TRUE
            | SyntaxKind::KW_FALSE
            | SyntaxKind::KW_UNDEFINED
            | SyntaxKind::KW_NULL
    );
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
            ("Ответ = Ждать ?(Истина, Обещание, Обещание);", "Ждать"),
            ("Ответ = Ждать Не Обещание;", "Ждать"),
            ("Ответ = Ждать \"текст\";", "Ждать"),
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
    fn a_method_named_async_is_not_async() {
        for (source, word) in [
            ("Процедура Асинх(П)\n    Ждать П;\nКонецПроцедуры\n", "Ждать"),
            ("Функция Асинх(П)\n    Возврат Ждать П;\nКонецФункции\n", "Ждать"),
            ("Procedure Async(P)\n    Await P;\nEndProcedure\n", "Await"),
            ("Function Async(P)\n    Return Await P;\nEndFunction\n", "Await"),
        ] {
            assert_eq!(check(source), [(2, word.to_string())], "{source}");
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
        let removed = "Процедура Тест(Обещание)\n\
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

        let torn_rhs = method(
            "    Ответ =\n#Если ВебКлиент Тогда\n        Ждать Обещание\n#Иначе\n        Обещание\n#КонецЕсли\n    ;",
        );
        assert!(in_server_module(&torn_rhs).is_empty());

        let await_before_torn_tail = method(
            "    Ответ = Ждать Обещание +\n#Если ВебКлиент Тогда\n        1\n#Иначе\n        2\n#КонецЕсли\n    ;",
        );
        assert_eq!(in_server_module(&await_before_torn_tail), [(2, "Ждать".to_string())]);
    }

    #[test]
    fn paired_extension_keeps_compilation_conditions() {
        let path = "Ext/ManagedApplicationModule.bsl";
        let mut builder = test_fixture::CfeFixtureBuilder::new("");
        builder.add_extension("Own", "");
        let ext = "#Если Сервер И Не Сервер Тогда\nПроцедура А(П)\n    Ждать П;\nКонецПроцедуры\n\
                   #КонецЕсли\nПроцедура Б(П)\n#Если Клиент Тогда\n    Ждать П;\n#КонецЕсли\n\
                   КонецПроцедуры\n";
        let diagnostics = crate::test_utils::check_cfe_at_with_db(
            path,
            ext,
            builder.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |fixture| {
                let p = fixture.root().join(path);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(p, "Процедура База()\nКонецПроцедуры\n").unwrap();
            },
            |db, ctx| {
                assert!(ide_db::weaving_target(db, ctx.file_id).is_some());
                crate::file_diagnostics(db, ctx.file_id, ctx.config)
            },
        );
        assert_eq!(reported(ext, diagnostics), [(8, "Ждать".to_string())]);
    }

    #[test]
    fn change_and_validate_inline_insert_into_async_base_stays_silent() {
        let path = "Ext/ManagedApplicationModule.bsl";
        let mut builder = test_fixture::CfeFixtureBuilder::new("");
        builder.add_extension("Own", "");
        let ext = "&ИзменениеИКонтроль(\"Цель\")\nПроцедура Расш_Цель(А)\n#Удаление\n\
                   Если Истина Тогда\n#КонецУдаления\n#Вставка\nЕсли Ждать А Тогда\n\
                   #КонецВставки\n    Б = 1;\nКонецЕсли;\nКонецПроцедуры\n";
        let diagnostics = crate::test_utils::check_cfe_at_with_db(
            path,
            ext,
            builder.build(),
            &[],
            crate::DiagnosticsConfig::all_enabled(),
            |fixture| {
                let p = fixture.root().join(path);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(
                    p,
                    "Асинх Процедура Цель(А)\nЕсли Истина Тогда\n    Б = 1;\nКонецЕсли;\n\
                     КонецПроцедуры\n",
                )
                .unwrap();
            },
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        );
        assert!(reported(ext, diagnostics).is_empty());
    }
}
