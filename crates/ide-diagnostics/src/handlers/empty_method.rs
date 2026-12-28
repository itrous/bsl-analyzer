use hir::LocalRange;
use syntax::{SyntaxKind, SyntaxNode};

use crate::define_metadata;
use crate::metadata::*;
use crate::utils::regex_cache::cached_regex;
use crate::{BodyContext, Diagnostic, DiagnosticCode};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::All,
    modules: &[],
    minutes_to_fix: 5,
    activated_by_default: false,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Badpractice, MetadataTag::Suspicious],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
    parameters: &[
        RuleParameter::boolean("allowMethodComments"),
        RuleParameter::text("excludeNames"),
    ],
};

pub fn check_body(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    let code = DiagnosticCode::EmptyMethod;
    if ctx.is_disabled_with_metadata(code) {
        return;
    }

    let (Some(decl), Some(name_range)) = (ctx.decl(), ctx.method_name_range()) else {
        return;
    };
    if decl.directives.contains(&hir::AnnotationKind::ChangeAndValidate) {
        return;
    }
    let method = ctx.root();
    let Some(body) = method.children().find(|node| node.kind() == SyntaxKind::STMT_LIST) else {
        return;
    };
    if has_content(&body) || has_parse_error(method) {
        return;
    }

    let allow_comments = ctx.config_bool(code, "allowMethodComments", true);
    if allow_comments && has_body_comment(method) {
        return;
    }
    let name = decl.name.as_str();
    if is_excluded_name(name, ctx) {
        return;
    }

    let missing = if allow_comments {
        "ни операторов, ни комментария"
    } else {
        "операторов"
    };
    acc.push(Diagnostic {
        code,
        message: format!("Метод \"{name}\" пуст: в теле нет {missing}"),
        severity: ctx.severity(code),
        range: name_range,
        tags: ctx.tags(code),
        fixes: vec![],
    });
}

/// Whether the block holds anything besides `;`, region markers and `#Если` with empty branches.
/// Any other node is content: an unparsed one says that something is written there.
fn has_content(block: &SyntaxNode) -> bool {
    block.children().any(|node| match node.kind() {
        SyntaxKind::EMPTY_STMT | SyntaxKind::PRE_REGION_DIR | SyntaxKind::PRE_EXPR => false,
        SyntaxKind::PRE_IF_DIR | SyntaxKind::PRE_ELSIF_CLAUSE | SyntaxKind::PRE_ELSE_CLAUSE => {
            has_content(&node)
        }
        _ => true,
    })
}

/// A header or a closing word that is not there leaves the extent of the body unknown.
fn has_parse_error(method: &SyntaxNode) -> bool {
    method.descendants_with_tokens().any(|element| element.kind() == SyntaxKind::ERROR)
}

/// A comment between the header and the closing word. The comments of an empty body are children
/// of the method, not of its statement list, and so are those between an annotation and the
/// header, which do not count.
fn has_body_comment(method: &SyntaxNode) -> bool {
    let Some(header_end) = method
        .children_with_tokens()
        .take_while(|element| element.kind() != SyntaxKind::STMT_LIST)
        .filter(|element| !element.kind().is_trivia())
        .last()
        .map(|element| element.text_range().end())
    else {
        return false;
    };
    method.descendants_with_tokens().any(|element| {
        element.kind() == SyntaxKind::COMMENT && element.text_range().start() >= header_end
    })
}

/// Whether the project keeps this name out of the rule. The pattern is held to the whole name
/// and, like the names of the language, ignores case.
fn is_excluded_name(name: &str, ctx: &BodyContext) -> bool {
    let Some(pattern) = ctx
        .config
        .get_string(DiagnosticCode::EmptyMethod, "excludeNames")
        .filter(|pattern| !pattern.is_empty())
    else {
        return false;
    };
    // The pattern is compiled on its own first: the group around it would balance `a)|(b`.
    // A trailing `#` comment under `(?x)` swallows the closing `)$`, so end that comment with
    // a newline once the raw pattern itself has compiled.
    let compiled = cached_regex(pattern).and_then(|_| {
        cached_regex(&format!("(?i)^(?:{pattern})$"))
            .or_else(|| cached_regex(&format!("(?i)^(?:{pattern}\n)$")))
    });
    let Some(compiled) = compiled else {
        tracing::warn!(pattern = %pattern, "Invalid excludeNames regex, no name is excluded");
        return false;
    };
    compiled.is_match(name)
}

#[cfg(test)]
mod tests {
    use crate::test_utils::{check_diagnostics_for_with_config, format_diags};
    use crate::{Diagnostic, DiagnosticCode, DiagnosticsConfig};
    use expect_test::expect;
    use serde_json::json;

    fn check(code: &str, parameters: serde_json::Value) -> Vec<Diagnostic> {
        let mut config = DiagnosticsConfig::default();
        config.parameters.insert(DiagnosticCode::EmptyMethod, parameters);
        check_diagnostics_for_with_config(code, config, DiagnosticCode::EmptyMethod)
    }

    /// The names of the methods reported in `code`.
    fn reported(code: &str, parameters: serde_json::Value) -> Vec<&str> {
        check(code, parameters)
            .iter()
            .map(|d| &code[usize::from(d.range.start())..usize::from(d.range.end())])
            .collect()
    }

    fn is_reported(code: &str, parameters: serde_json::Value) -> bool {
        !reported(code, parameters).is_empty()
    }

    #[test]
    fn an_empty_method_is_reported_on_its_name() {
        let code = r#"Процедура Обработать()
КонецПроцедуры

&НаСервере
Функция Рассчитать(Знач Сумма, Ставка = 0) Экспорт

КонецФункции

Procedure Process()
EndProcedure

Async Function Calculate() Export EndFunction
"#;
        expect![[r#"
            EmptyMethod @ 1:11..1:21
              message: Метод "Обработать" пуст: в теле нет ни операторов, ни комментария
              severity: Warning
            EmptyMethod @ 5:9..5:19
              message: Метод "Рассчитать" пуст: в теле нет ни операторов, ни комментария
              severity: Warning
            EmptyMethod @ 9:11..9:18
              message: Метод "Process" пуст: в теле нет ни операторов, ни комментария
              severity: Warning
            EmptyMethod @ 12:16..12:25
              message: Метод "Calculate" пуст: в теле нет ни операторов, ни комментария
              severity: Warning"#]]
        .assert_eq(&format_diags(code, &check(code, json!({}))));
    }

    #[test]
    fn a_method_with_a_statement_is_not_reported() {
        let code = r#"Процедура Обработать()
    СохранитьРезультат();
КонецПроцедуры

Function Calculate()
    Return 0;
EndFunction

Процедура Проверить()
    Если Истина Тогда
    КонецЕсли;
КонецПроцедуры
"#;
        assert!(!is_reported(code, json!({ "allowMethodComments": false })));
    }

    #[test]
    fn the_rule_is_off_by_default() {
        let code = "Процедура Обработать()\nКонецПроцедуры\n";
        let found = |config| {
            check_diagnostics_for_with_config(code, config, DiagnosticCode::EmptyMethod).len()
        };
        assert_eq!(found(DiagnosticsConfig::default()), 0);
        assert_eq!(found(DiagnosticsConfig::all_enabled()), 1);
        let mut config = DiagnosticsConfig::default();
        config.enabled.push(DiagnosticCode::EmptyMethod);
        assert_eq!(found(config), 1);
    }

    #[test]
    fn semicolons_regions_and_empty_conditional_blocks_are_not_content() {
        for body in [
            ";",
            ";\n    ;;",
            "#Область Заглушка\n    #КонецОбласти",
            "#Если Сервер Тогда\n    #КонецЕсли",
            "#Если Сервер Тогда\n    ;\n    #ИначеЕсли Клиент Тогда\n    #Иначе\n    #КонецЕсли",
        ] {
            let code = format!("Процедура Обработать()\n    {body}\nКонецПроцедуры\n");
            assert!(is_reported(&code, json!({})), "{code}");
        }
    }

    #[test]
    fn code_in_any_branch_and_a_declaration_are_content() {
        for body in [
            "#Область Запись\n    Записать();\n    #КонецОбласти",
            "#Если Сервер Тогда\n    #Иначе\n    Записать();\n    #КонецЕсли",
            "#Если Сервер Тогда\n    #Если Клиент Тогда\n    А = 1;\n #КонецЕсли\n #КонецЕсли",
            "Перем Результат;",
            "#Вставка\n    Записать();\n    #КонецВставки",
            "#Удаление\n    Записать();\n    #КонецУдаления",
        ] {
            let code = format!("Процедура Обработать()\n    {body}\nКонецПроцедуры\n");
            assert!(!is_reported(&code, json!({ "allowMethodComments": false })), "{code}");
        }
    }

    #[test]
    fn a_comment_in_the_body_is_allowed_unless_the_project_forbids_it() {
        for code in [
            "Процедура Обработать()\n    // Не требуется.\nКонецПроцедуры\n",
            "Процедура Обработать() Экспорт // Не требуется.\nКонецПроцедуры\n",
            "Процедура Обработать()\n    ; // Не требуется.\nКонецПроцедуры\n",
            "Процедура Обработать()\n#Область А\n// Нет.\n#КонецОбласти\nКонецПроцедуры\n",
            "Процедура Обработать()\n#Если Сервер Тогда\n// Нет.\n#КонецЕсли\nКонецПроцедуры\n",
            "Function Process()\n    // Not needed.\nEndFunction\n",
        ] {
            assert!(!is_reported(code, json!({})), "{code}");
            assert!(!is_reported(code, json!({ "allowMethodComments": true })), "{code}");
            assert!(is_reported(code, json!({ "allowMethodComments": false })), "{code}");
        }
        let code = "Процедура Обработать()\n    // Нет.\nКонецПроцедуры\n";
        expect![[r#"
            EmptyMethod @ 1:11..1:21
              message: Метод "Обработать" пуст: в теле нет операторов
              severity: Warning"#]]
        .assert_eq(&format_diags(code, &check(code, json!({ "allowMethodComments": false }))));
    }

    #[test]
    fn a_comment_outside_the_body_does_not_replace_one_in_it() {
        for code in [
            "// Обрабатывает данные.\nПроцедура Обработать()\nКонецПроцедуры\n",
            "// Данные.\n&НаСервере\n// Ещё.\nПроцедура Обработать()\nКонецПроцедуры\n",
            "Процедура Обработать(А, // Первый.\n    Б)\nКонецПроцедуры\n",
            "Процедура Обработать()\nКонецПроцедуры // Обработать\n",
        ] {
            assert_eq!(reported(code, json!({})), ["Обработать"], "{code}");
        }
    }

    #[test]
    fn an_empty_interceptor_is_reported_and_a_controlled_copy_is_not() {
        for annotation in ["&Перед", "&После", "&Вместо", "&Before", "&After", "&Around"]
        {
            let code = format!("{annotation}(\"Метод\")\nПроцедура Расш_А()\nКонецПроцедуры\n");
            assert_eq!(reported(&code, json!({})), ["Расш_А"], "{code}");
        }
        for annotation in ["&ИзменениеИКонтроль", "&ChangeAndValidate"] {
            for body in ["", ";", "#Удаление\n    Записать();\n    #КонецУдаления"]
            {
                let code = format!(
                    "{annotation}(\"Обработать\")\nПроцедура Расш_Метод()\n    {body}\n\
                     КонецПроцедуры\n"
                );
                assert!(!is_reported(&code, json!({})), "{code}");
            }
        }
    }

    #[test]
    fn a_method_that_does_not_parse_is_not_reported() {
        for code in [
            "Процедура Обработать()\n",
            "Процедура ()\nКонецПроцедуры\n",
            "Процедура Обработать(\nКонецПроцедуры\n",
            "Процедура Обработать()\n    Записать\nКонецПроцедуры\n",
        ] {
            assert!(!is_reported(code, json!({ "allowMethodComments": false })), "{code}");
        }
    }

    #[test]
    fn excluded_names_are_not_reported_and_the_others_are() {
        let code = r#"Процедура ПриОткрытии()
КонецПроцедуры

Процедура ПриОткрытииФормы()
КонецПроцедуры

Procedure OnOpen()
EndProcedure
"#;
        let all = ["ПриОткрытии", "ПриОткрытииФормы", "OnOpen"];
        let excluding = |pattern: &str| reported(code, json!({ "excludeNames": pattern }));
        assert_eq!(excluding("приоткрытии"), ["ПриОткрытииФормы", "OnOpen"]);
        assert_eq!(excluding("ПриОткрытии|ONOPEN"), ["ПриОткрытииФормы"]);
        assert_eq!(excluding("(?x) ПриОткрытии | ONOPEN # form events"), ["ПриОткрытииФормы"]);
        assert_eq!(excluding("^При.*$"), ["OnOpen"]);
        assert_eq!(excluding("Открытии"), all, "the pattern is held to the whole name");
        assert_eq!(excluding(""), all, "an empty pattern");
        assert_eq!(excluding("При("), all, "a broken pattern");
        assert_eq!(excluding("ПриОткрытии)|(OnOpen"), all, "a pattern broken on its own");
    }
}
