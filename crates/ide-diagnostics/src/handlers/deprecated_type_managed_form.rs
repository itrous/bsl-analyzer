use crate::AnalysisContext;
use crate::{Diagnostic, DiagnosticCode};
use hir::platform_facts::DeprecationEntry;
use hir::LocalRange;

use super::deprecated_platform_api;
use super::deprecated_platform_facts::{
    canonical_name_for, is_russian_alias, replacement_for_name,
};

pub fn from_hir(
    type_name: &str,
    fact: &DeprecationEntry,
    range: LocalRange,
    ctx: &AnalysisContext,
) -> Option<Diagnostic<LocalRange>> {
    let code = DiagnosticCode::DeprecatedPlatformApi;

    if ctx.is_disabled_with_metadata(code) {
        return None;
    }
    if deprecated_platform_api::is_excluded(ctx.config, type_name) {
        return None;
    }

    let message = get_message(type_name, fact)?;

    Some(Diagnostic {
        code,
        message,
        severity: ctx.severity(code),
        range,
        tags: ctx.tags(code),
        fixes: vec![],
    })
}

fn get_message(arg_value: &str, fact: &DeprecationEntry) -> Option<String> {
    let replacement = replacement_for_name(fact, arg_value)?;
    let deprecated = canonical_name_for(fact, arg_value)?;
    if is_russian_alias(fact, arg_value) {
        Some(format!(
            "Использование устаревшего типа \"{}\". Рекомендуется использовать \"{}\"",
            deprecated, replacement
        ))
    } else {
        Some(format!(
            "Usage of deprecated type \"{}\". Recommended to use \"{}\"",
            deprecated, replacement
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::*;
    use crate::Severity;
    use expect_test::expect;

    fn deprecated(code: &str) -> Vec<Diagnostic> {
        check_hir_diagnostic(code)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::DeprecatedPlatformApi)
            .collect()
    }

    #[test]
    fn test_current_form_type_and_plain_string_are_silent() {
        let code = r#"Функция ЭтоФормаПриложения(Окно)
	ИмяТипа = "УправляемаяФорма";
	Возврат ТипЗнч(Окно) = Тип("ФормаКлиентскогоПриложения");
КонецФункции
"#;
        let diagnostics = deprecated(code);
        expect![[r#""#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_user_defined_type_function_is_not_flagged() {
        let two_arg = "Функция Тип(Ключ, Значение)\nВозврат Значение;\nКонецФункции\nПроцедура Тест()\nА = Тип(\"УправляемаяФорма\", 1);\nКонецПроцедуры";
        assert!(deprecated(two_arg).is_empty());

        let one_arg = "Функция Тип(Ключ)\nВозврат Ключ;\nКонецФункции\nПроцедура Тест()\nА = Тип(\"УправляемаяФорма\");\nКонецПроцедуры";
        assert!(deprecated(one_arg).is_empty());

        let form_path = "CommonForms/Форма/Ext/Form/Module.bsl";
        let check_form_with_global = |global_src: &str| {
            crate::test_utils::check_config_files(
                &[
                    (
                        "Configuration.xml",
                        r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10"><Configuration uuid="00000000-0000-0000-0000-000000000000"><Properties><Name>Тест</Name></Properties><ChildObjects><CommonModule>Глобальный</CommonModule><CommonForm>Форма</CommonForm></ChildObjects></Configuration></MetaDataObject>"#,
                    ),
                    (
                        "CommonModules/Глобальный.xml",
                        r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10"><CommonModule uuid="00000000-0000-0000-0000-000000000001"><Properties><Name>Глобальный</Name><Global>true</Global><Server>true</Server><ServerCall>true</ServerCall></Properties></CommonModule></MetaDataObject>"#,
                    ),
                    ("CommonModules/Глобальный/Ext/Module.bsl", global_src),
                    (
                        "CommonForms/Форма.xml",
                        r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10"><CommonForm uuid="00000000-0000-0000-0000-000000000002"><Properties><Name>Форма</Name><FormType>Managed</FormType></Properties></CommonForm></MetaDataObject>"#,
                    ),
                    (
                        "CommonForms/Форма/Ext/Form.xml",
                        r#"<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.10"/>"#,
                    ),
                    (
                        form_path,
                        "&НаКлиенте\nПроцедура Тест()\nА = Тип(\"УправляемаяФорма\");\nКонецПроцедуры",
                    ),
                ],
                form_path,
            )
        };
        let ds_control = check_form_with_global(
            "&НаСервере\nФункция Другая(Знач ИмяТипа) Экспорт\nВозврат ИмяТипа;\nКонецФункции",
        );
        assert_eq!(
            ds_control.iter().filter(|d| d.code == DiagnosticCode::DeprecatedPlatformApi).count(),
            1,
            "control: readable managed form without shadowing Тип must flag deprecated type: {ds_control:?}"
        );
        let ds_server_call = check_form_with_global(
            "&НаСервере\nФункция Тип(Знач ИмяТипа) Экспорт\nВозврат ИмяТипа;\nКонецФункции",
        );
        assert!(
            !ds_server_call.iter().any(|d| d.code == DiagnosticCode::DeprecatedPlatformApi),
            "server-call global export Тип must shadow platform Тип() from client form: {ds_server_call:?}"
        );
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn test_deprecated_type_russian() {
        let code = r#"Функция ЭтоФормаПриложения(Окно)
	ИмяТипа = "ФормаКлиентскогоПриложения";
	Возврат ТипЗнч(Окно) = Тип("УправляемаяФорма");
КонецФункции
"#;
        let diagnostics = deprecated(code);
        expect![[r#"
            DeprecatedPlatformApi @ 3:29..3:47
              message: Использование устаревшего типа "УправляемаяФорма". Рекомендуется использовать "ФормаКлиентскогоПриложения"
              severity: Warning"#]].assert_eq(&format_diags(code, &diagnostics));
        assert_eq!(diagnostics[0].severity, Severity::Warning);
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn test_deprecated_type_english() {
        let code = r#"Function IsAppForm(Window)
	Return TypeOf(Window) = Type("ManagedForm");
EndFunction
"#;
        let diagnostics = deprecated(code);
        expect![[r#"
            DeprecatedPlatformApi @ 2:31..2:44
              message: Usage of deprecated type "ManagedForm". Recommended to use "ClientApplicationForm"
              severity: Warning"#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    #[cfg_attr(not(corpus_contract), ignore = "corpus contract: needs the platform help corpus")]
    fn test_case_insensitive() {
        let code = r#"Процедура СобратьТипы(Типы)
	Типы.Добавить(тип("управляемаяФОРМА"));
	Типы.Добавить(ТИП("УПРАВЛЯЕМАЯФОРМА"));
	Типы.Добавить(Type("managedform"));
	Типы.Добавить(TYPE("ManagedFORM"));
КонецПроцедуры
"#;
        let diagnostics = deprecated(code);
        expect![[r#"
            DeprecatedPlatformApi @ 2:20..2:38
              message: Использование устаревшего типа "УправляемаяФорма". Рекомендуется использовать "ФормаКлиентскогоПриложения"
              severity: Warning
            DeprecatedPlatformApi @ 3:20..3:38
              message: Использование устаревшего типа "УправляемаяФорма". Рекомендуется использовать "ФормаКлиентскогоПриложения"
              severity: Warning
            DeprecatedPlatformApi @ 4:21..4:34
              message: Usage of deprecated type "ManagedForm". Recommended to use "ClientApplicationForm"
              severity: Warning
            DeprecatedPlatformApi @ 5:21..5:34
              message: Usage of deprecated type "ManagedForm". Recommended to use "ClientApplicationForm"
              severity: Warning"#]].assert_eq(&format_diags(code, &diagnostics));
    }
}
