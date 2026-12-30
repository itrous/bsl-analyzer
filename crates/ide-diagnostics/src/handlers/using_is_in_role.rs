use crate::define_metadata;
use crate::handlers::is_in_role_method::is_is_in_role_method;
use crate::metadata::*;
use crate::{BodyContext, Diagnostic, DiagnosticCode};
use hir::{BodyEvents, Expr, ExprId, IdConversion, LocalRange, StaticStringValue};
use stdx::case::CaseExt;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 5,
    activated_by_default: false,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Design],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
    parameters: &[
        RuleParameter::text_list("exceptionRoles"),
    ],
};

pub fn check_body(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    let code = DiagnosticCode::UsingIsInRole;

    if ctx.is_disabled_with_metadata(code) {
        return;
    }

    let body = ctx.body();
    let has_candidate = body.exprs_iter().any(|(_, expr)| {
        let Expr::Call { callee, .. } = expr else {
            return false;
        };
        matches!(body.expr(ExprId::from_idx(*callee)), Expr::Path(name) if is_is_in_role_method(name.as_str()))
    });
    if !has_candidate {
        return;
    }

    let exception_roles: Vec<String> = ctx
        .config
        .get_string_array(code, "exceptionRoles")
        .unwrap_or_default()
        .into_iter()
        .map(|role| role.trim().fold_lower())
        .filter(|role| !role.is_empty())
        .collect();

    let source_map = ctx.source_map();
    let infer = ctx.infer();
    let events = BodyEvents::collect(body);

    let mut candidates = Vec::new();
    for stmt_events in events.stmts() {
        for root in stmt_events.roots.iter() {
            for call_site in root.calls.iter() {
                let Expr::Call { callee, args } = body.expr(call_site.call) else {
                    continue;
                };
                let callee_id = ExprId::from_idx(*callee);
                let Expr::Path(name) = body.expr(callee_id) else {
                    continue;
                };
                if !is_is_in_role_method(name.as_str()) || infer.is_user_call(callee_id) {
                    continue;
                }
                let Some(range) = source_map.expr_range(call_site.call) else {
                    continue;
                };
                let first_arg = args.first().copied().map(ExprId::from_idx);
                candidates.push((range, first_arg));
            }
        }
    }

    if candidates.is_empty() {
        return;
    }

    let resolved = if !exception_roles.is_empty() {
        let arg_exprs: Vec<ExprId> = candidates.iter().filter_map(|(_, arg)| *arg).collect();
        ctx.static_string_values(&arg_exprs)
    } else {
        Default::default()
    };

    for (range, first_arg) in candidates {
        if !exception_roles.is_empty() {
            if let Some(value) = first_arg.and_then(|arg_id| resolved.get(&arg_id)) {
                if is_allowed_role(value, &exception_roles) {
                    continue;
                }
            }
        }

        acc.push(Diagnostic {
            code,
            message: "Не рекомендуется использовать метод РольДоступна; для проверки прав доступа следует использовать ПравоДоступа"
                .to_string(),
            severity: ctx.severity(code),
            range,
            tags: ctx.tags(code),
            fixes: vec![],
        });
    }
}

fn is_allowed_role(resolved: &StaticStringValue, exception_roles: &[String]) -> bool {
    let matches_allowed = |role: &str| {
        let lower = role.trim().fold_lower();
        exception_roles.iter().any(|allowed| allowed == &lower)
    };
    match resolved {
        StaticStringValue::Literal(role) => matches_allowed(role),
        StaticStringValue::Multilingual(branches) => {
            !branches.is_empty() && branches.iter().all(|(_, role)| matches_allowed(role))
        }
        StaticStringValue::PartialMultilingual(_)
        | StaticStringValue::MultilingualDynamicLang(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::check_body;
    use crate::test_utils::{check_body_diagnostic_with_config, format_diags};
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use expect_test::expect;

    fn enabled_config() -> DiagnosticsConfig {
        let mut config = DiagnosticsConfig::default();
        config.enabled.push(DiagnosticCode::UsingIsInRole);
        config
    }

    #[test]
    fn disabled_by_default() {
        let code = r#"
Процедура Тест()
    Значение = РольДоступна("Оператор");
КонецПроцедуры
"#;
        let diags =
            check_body_diagnostic_with_config(code, DiagnosticsConfig::default(), check_body);
        expect![[r#""#]].assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn reports_ru_en_and_case_insensitive_calls() {
        let code = r#"
Процедура Тест()
    Значение1 = РольДоступна("Оператор");
    Значение2 = РОЛЬДОСТУПНА("Администратор");
    Value = IsInRole("Operator");
    Если РольДоступна("Оператор") ИЛИ ПривилегированныйРежим() Тогда
    КонецЕсли;
КонецПроцедуры
"#;
        let diags = check_body_diagnostic_with_config(code, enabled_config(), check_body);
        expect![[r#"
            UsingIsInRole @ 3:17..3:41
              message: Не рекомендуется использовать метод РольДоступна; для проверки прав доступа следует использовать ПравоДоступа
              severity: Warning
            UsingIsInRole @ 4:17..4:46
              message: Не рекомендуется использовать метод РольДоступна; для проверки прав доступа следует использовать ПравоДоступа
              severity: Warning
            UsingIsInRole @ 5:13..5:33
              message: Не рекомендуется использовать метод РольДоступна; для проверки прав доступа следует использовать ПравоДоступа
              severity: Warning
            UsingIsInRole @ 6:10..6:34
              message: Не рекомендуется использовать метод РольДоступна; для проверки прав доступа следует использовать ПравоДоступа
              severity: Warning"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn respects_exception_roles_for_literals_nstr_and_local_constants() {
        let code = r#"
Процедура Тест()
    Разрешено1 = РольДоступна("Оператор");
    Разрешено2 = IsInRole("fullaccess");
    Разрешено3 = РольДоступна(НСтр("ru = 'Оператор'; en = 'Operator'"));
    ИмяРоли = "Оператор";
    Разрешено4 = РольДоступна(ИмяРоли);
    Заполнить(ИмяРоли);
    ПослеВызова = РольДоступна(ИмяРоли);
    Запрещено = РольДоступна("Менеджер");
КонецПроцедуры
"#;
        let mut config = enabled_config();
        config.parameters.insert(
            DiagnosticCode::UsingIsInRole,
            serde_json::json!({ "exceptionRoles": ["оператор", "Operator", "FullAccess"] }),
        );

        let diags = check_body_diagnostic_with_config(code, config, check_body);
        expect![[r#"
            UsingIsInRole @ 9:19..9:40
              message: Не рекомендуется использовать метод РольДоступна; для проверки прав доступа следует использовать ПравоДоступа
              severity: Warning
            UsingIsInRole @ 10:17..10:41
              message: Не рекомендуется использовать метод РольДоступна; для проверки прав доступа следует использовать ПравоДоступа
              severity: Warning"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn does_not_trust_shared_module_variable_or_user_nstr_for_exception_roles() {
        let code = r#"
Var RoleName;

Function НСТР(Text)
    Return "Manager";
EndFunction

Procedure ChangeRole()
    RoleName = "Manager";
EndProcedure

Procedure Test()
    RoleName = "Operator";
    ChangeRole();
    X = IsInRole(RoleName);
    Y = IsInRole(НСТР("ru='Operator'"));
EndProcedure
"#;
        let mut config = enabled_config();
        config.parameters.insert(
            DiagnosticCode::UsingIsInRole,
            serde_json::json!({ "exceptionRoles": ["Operator"] }),
        );

        let diags = check_body_diagnostic_with_config(code, config, check_body);
        expect![[r#"
            UsingIsInRole @ 15:9..15:27
              message: Не рекомендуется использовать метод РольДоступна; для проверки прав доступа следует использовать ПравоДоступа
              severity: Warning
            UsingIsInRole @ 16:9..16:40
              message: Не рекомендуется использовать метод РольДоступна; для проверки прав доступа следует использовать ПравоДоступа
              severity: Warning"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn skips_shadowed_user_function_and_multiple_app_module_exports() {
        let code = r#"
Function IsInRole(Part)
    Return Part = "Lead";
EndFunction

Procedure Test()
    Selected = IsInRole("Lead");
EndProcedure
"#;
        let diags = check_body_diagnostic_with_config(code, enabled_config(), check_body);
        expect![[r#""#]].assert_eq(&format_diags(code, &diags));

        let fixture = test_fixture::CfeFixtureBuilder::new("").build();
        for file in ["ManagedApplicationModule.bsl", "OrdinaryApplicationModule.bsl"] {
            let path = fixture.root().join("Ext").join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "Function IsInRole(Part) Export\n    Return True;\nEndFunction")
                .unwrap();
        }
        let diags = crate::test_utils::check_with_cfe_config(
            "Procedure Test()\n    X = IsInRole(\"Lead\");\nEndProcedure",
            fixture,
            enabled_config(),
        );
        assert!(!diags.iter().any(|d| d.code == DiagnosticCode::UsingIsInRole));
    }

    #[test]
    fn exception_role_variable_read_by_byval_and_later_calls_in_same_condition() {
        let code = r#"
Процедура Тест(Флаг)
    ИмяРоли = "Оператор";
    Если РольДоступна(ИмяРоли) И СтрДлина(ИмяРоли) > 0 Тогда
    КонецЕсли;
    Если СтрДлина(ИмяРоли) > 0 И РольДоступна(ИмяРоли) Тогда
    КонецЕсли;
    Если Флаг Тогда
        ВыбраннаяРоль = НСтр("en='Operator'; ru='А'", "en");
    Иначе
        ВыбраннаяРоль = НСтр("en='Operator'; ru='Б'", "en");
    КонецЕсли;
    Результат = РольДоступна(ВыбраннаяРоль);
КонецПроцедуры
"#;
        let mut config = enabled_config();
        config.parameters.insert(
            DiagnosticCode::UsingIsInRole,
            serde_json::json!({ "exceptionRoles": ["оператор", "Operator"] }),
        );
        let diags = check_body_diagnostic_with_config(code, config, check_body);
        expect![[r#""#]].assert_eq(&format_diags(code, &diags));

        let many_ctors = format!(
            "Процедура Тест()\nИмяРоли = \"Оператор\";\n{}А = РольДоступна(ИмяРоли + \"\");\nБ = РольДоступна(ИмяРоли + \"\");\nКонецПроцедуры\n",
            "С = Новый Структура(\"Ключ\", ИмяРоли);\n".repeat(256),
        );
        let mut ctor_config = enabled_config();
        ctor_config.parameters.insert(
            DiagnosticCode::UsingIsInRole,
            serde_json::json!({ "exceptionRoles": ["Оператор"] }),
        );
        let ds = check_body_diagnostic_with_config(&many_ctors, ctor_config, check_body);
        assert!(ds.is_empty(), "{}", format_diags(&many_ctors, &ds));
    }

    #[test]
    fn reports_dynamic_role_without_claiming_missing_role_and_skips_method_calls() {
        let code = r#"
Процедура Тест(ИмяРоли)
    Значение = РольДоступна(ИмяРоли);
    НеГлобальный = Объект.РольДоступна("Оператор");
КонецПроцедуры
"#;
        let diags = check_body_diagnostic_with_config(code, enabled_config(), check_body);
        expect![[r#"
            UsingIsInRole @ 3:16..3:37
              message: Не рекомендуется использовать метод РольДоступна; для проверки прав доступа следует использовать ПравоДоступа
              severity: Warning"#]]
        .assert_eq(&format_diags(code, &diags));
    }
}
