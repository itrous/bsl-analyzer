use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};
use hir::docs::DocSeeLinkContext;
use hir::{DocSeeTargetKind, DocSeeTargetResolution};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Minor,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 2,
    activated_by_default: false,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Badpractice],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
    parameters: &[
        RuleParameter::boolean("allowSeeInDescription"),
    ],
};

pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let code = DiagnosticCode::DocCommentRefLink;

    if ctx.is_disabled_with_metadata(code) {
        return Vec::new();
    }

    let allow_see_in_description =
        ctx.config.get_bool(code, "allowSeeInDescription").unwrap_or(true);

    let module_data = ctx.module_data();
    let mut diagnostics = Vec::new();

    for method_id in module_data.procedures.iter().chain(module_data.functions.iter()) {
        let Some(structure) = ctx.method_doc_structure(*method_id) else {
            continue;
        };

        for link in &structure.see_links {
            if link.is_url {
                continue;
            }

            if link.context == DocSeeLinkContext::Description
                && allow_see_in_description
                && link.qualified_target.as_ref().is_some_and(|q| q.segments().len() == 1)
            {
                continue;
            }

            let Some(target) = link.qualified_target.as_ref() else {
                diagnostics.push(Diagnostic {
                    code,
                    message: format!(
                        "Некорректная ссылка \"{}\" в документирующем комментарии",
                        link.target
                    ),
                    severity: ctx.severity(code),
                    range: link.target_range,
                    tags: ctx.tags(code),
                    fixes: vec![],
                });
                continue;
            };

            let kind = match link.context {
                DocSeeLinkContext::TypeSlot => DocSeeTargetKind::Value,
                DocSeeLinkContext::MethodHyperlink | DocSeeLinkContext::Description => {
                    DocSeeTargetKind::CallableOrValue
                }
            };

            if ctx.resolve_doc_see_reference(target, kind) == DocSeeTargetResolution::Unresolved {
                diagnostics.push(Diagnostic {
                    code,
                    message: format!(
                        "Не удалось разрешить ссылку \"{}\" в документирующем комментарии",
                        link.target
                    ),
                    severity: ctx.severity(code),
                    range: link.target_range,
                    tags: ctx.tags(code),
                    fixes: vec![],
                });
            }
        }
    }

    diagnostics
}

#[cfg(test)]
mod tests {
    use super::check;
    use crate::test_utils::{check_ast_diagnostic_with_config, format_diags};
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use expect_test::expect;

    fn enabled_config() -> DiagnosticsConfig {
        let mut config = DiagnosticsConfig::default();
        config.enabled.push(DiagnosticCode::DocCommentRefLink);
        config
    }

    #[test]
    fn disabled_by_default() {
        let code = r#"// См. НетТакогоМетода
Процедура Тест()
КонецПроцедуры"#;
        assert!(
            check_ast_diagnostic_with_config(code, DiagnosticsConfig::default(), check).is_empty()
        );
    }

    #[test]
    fn validates_local_links_recursive_collection_and_url_exclusions() {
        let code = r#"Функция СоздатьЭлемент()
    Возврат Новый Структура;
КонецФункции

Процедура БазоваяПроцедура()
КонецПроцедуры

// См. БазоваяПроцедура
Процедура ГиперссылкаОк()
КонецПроцедуры

// См. НетТакойПроцедуры
Процедура ГиперссылкаОшибка()
КонецПроцедуры

// Описание метода.
// Подробнее: см. https://example.com/docs и см. выше.
//
// Параметры:
//  А - Массив из см. СоздатьЭлемент
//  Б - Массив из см. НетТакойФункции
//  В - см. БазоваяПроцедура
//
// Пример:
//  // См. НесуществующийВПримере
Процедура Тест(А, Б, В)
КонецПроцедуры"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        expect![[r#"
            DocCommentRefLink @ 12:8..12:25
              message: Не удалось разрешить ссылку "НетТакойПроцедуры" в документирующем комментарии
              severity: Information
            DocCommentRefLink @ 21:23..21:38
              message: Не удалось разрешить ссылку "НетТакойФункции" в документирующем комментарии
              severity: Information
            DocCommentRefLink @ 22:13..22:29
              message: Не удалось разрешить ссылку "БазоваяПроцедура" в документирующем комментарии
              severity: Information"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn allow_see_in_description_parameter_controls_single_word_prose_links() {
        let code = r#"// Описание метода (см. выше).
Процедура Тест()
КонецПроцедуры"#;
        assert!(check_ast_diagnostic_with_config(code, enabled_config(), check).is_empty());

        let mut strict = enabled_config();
        strict.parameters.insert(
            DiagnosticCode::DocCommentRefLink,
            serde_json::json!({"allowSeeInDescription": false}),
        );
        let diags = check_ast_diagnostic_with_config(code, strict, check);
        expect![[r#"
            DocCommentRefLink @ 1:25..1:29
              message: Не удалось разрешить ссылку "выше" в документирующем комментарии
              severity: Information"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn validates_cross_module_links_in_workspace_and_ignores_incomplete_single_file() {
        let single_file = r#"// См. СкладAPI.НетТакогоМетода
Процедура Тест()
КонецПроцедуры"#;
        assert!(check_ast_diagnostic_with_config(single_file, enabled_config(), check).is_empty());

        let object = |kind: &str, name: &str, uuid: u8| {
            format!(
                r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <{kind} uuid="00000000-0000-0000-0000-00000000000{uuid}">
        <Properties><Name>{name}</Name></Properties>
        <ChildObjects>
            <CommonModule>СкладAPI</CommonModule>
            <CommonModule>Закрытый</CommonModule>
            <CommonModule>Проверка</CommonModule>
        </ChildObjects>
    </{kind}>
</MetaDataObject>"#
            )
        };
        let checked = "CommonModules/Проверка/Ext/Module.bsl";
        let unreadable = "CommonModules/Закрытый/Ext/Module.bsl";
        let source = r#"// См. СкладAPI.ПолучитьОстатки
// Подробнее: см. СкладAPI.НетТакогоМетода и см. Закрытый.СкрытыйМетод.
//
// Параметры:
//  А - Массив из см. СкладAPI.НетТакойФункции
Процедура Тест(А)
КонецПроцедуры
"#;
        let files = [
            ("Configuration.xml", object("Configuration", "ТестКонфиг", 1)),
            ("CommonModules/СкладAPI.xml", object("CommonModule", "СкладAPI", 2)),
            ("CommonModules/Закрытый.xml", object("CommonModule", "Закрытый", 3)),
            ("CommonModules/Проверка.xml", object("CommonModule", "Проверка", 4)),
            (
                "CommonModules/СкладAPI/Ext/Module.bsl",
                "Функция ПолучитьОстатки() Экспорт\n\tВозврат Новый Массив;\nКонецФункции\n"
                    .to_owned(),
            ),
            (unreadable, String::new()),
            (checked, source.to_owned()),
        ];
        let files = files.each_ref().map(|(p, t)| (*p, t.as_str()));
        let diags: Vec<_> =
            crate::test_utils::check_config_files_with_unreadable(&files, checked, &[unreadable])
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::DocCommentRefLink)
                .collect();
        expect![[r#"
            DocCommentRefLink @ 2:19..2:43
              message: Не удалось разрешить ссылку "СкладAPI.НетТакогоМетода" в документирующем комментарии
              severity: Information
            DocCommentRefLink @ 5:23..5:47
              message: Не удалось разрешить ссылку "СкладAPI.НетТакойФункции" в документирующем комментарии
              severity: Information"#]]
        .assert_eq(&format_diags(source, &diags));
    }

    #[test]
    fn reports_malformed_see_target() {
        let code = r#"// См. Модуль..Метод
Процедура Тест()
КонецПроцедуры"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        expect![[r#"
            DocCommentRefLink @ 1:8..1:21
              message: Некорректная ссылка "Модуль..Метод" в документирующем комментарии
              severity: Information"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn rejects_impossible_five_segment_target_across_providers() {
        let code = "// См. A.B.C.D.E\nПроцедура Тест()\nКонецПроцедуры";
        let salsa = check_ast_diagnostic_with_config(code, enabled_config(), check);
        let meta = crate::test_utils::check_metadata_diagnostic(
            crate::test_utils::make_non_common_module_metadata(
                bsl_metadata::ModuleType::ManagerModule,
            ),
            code,
            |_, ctx| check(ctx),
        );
        assert_eq!((salsa.len(), meta.len()), (1, 1));
    }

    #[test]
    fn single_common_module_without_config_stays_incomplete() {
        let ds = crate::test_utils::check_hir_diagnostic_with_fixtures(
            "//- /CommonModules/Проверка/Ext/Module.bsl\n// См. СкладAPI.Остатки\nПроцедура Тест()\nКонецПроцедуры\n",
        );
        assert_eq!(ds.iter().filter(|d| d.code == DiagnosticCode::DocCommentRefLink).count(), 0);
    }

    #[test]
    fn preserves_local_sections_after_leading_hyperlink() {
        let code = r#"// Базовое описание.
Процедура База()
КонецПроцедуры

// См. База
// Параметры:
//  Данные - Массив из см. НетТакойФункции
Процедура Обработать(Данные) Экспорт
КонецПроцедуры"#;
        let ds = crate::test_utils::check_hir_diagnostic(code);
        let ref_links = ds.iter().filter(|d| d.code == DiagnosticCode::DocCommentRefLink).count();
        let missing_params =
            ds.iter().filter(|d| d.code == DiagnosticCode::MissingParameterDescription).count();
        assert_eq!((ref_links, missing_params), (1, 0));
    }

    #[test]
    fn validates_english_see_links_inside_type_slots() {
        let code = r#"// Parameters:
//  Data - Array of See MissingFunc
//  Extra - String, See AnotherMissing
//  Bag - Structure:
//   * Item - See MissingFieldFunc
Procedure Process(Data, Extra, Bag)
EndProcedure"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        assert_eq!(diags.len(), 3);
    }

    #[test]
    fn treats_prose_starting_with_see_as_description() {
        let code = r#"// Формирует выборку измененных данных.
// См. описание метода ПланыОбменаМенеджер.ВыбратьИзменения() в синтакс-помощнике.
Функция ВыбратьИзменения()
    Возврат Неопределено;
КонецФункции

// Returns: See the user guide for details.
Function ReadGuide()
    Return Undefined;
EndFunction

// Returns: See user-defined types in the guide.
Function ReadCustomTypes()
    Return Undefined;
EndFunction

// См. также: методы работы со строками.
Процедура СмТакжеПроза()
КонецПроцедуры

// См. также:
// Методы работы со строками.
Процедура СмТакжеЗаголовок()
КонецПроцедуры

// См. также -- методы работы со строками.
Процедура СмТакжеДвойнойДефис()
КонецПроцедуры

// Возвращаемое значение:
//  См. также:
//  Методы работы со строками.
Функция ВозвратСмТакжеЗаголовок()
    Возврат Неопределено;
КонецФункции

// Возвращаемое значение:
//  См. также -- методы работы со строками.
Функция ВозвратСмТакжеДвойнойДефис()
    Возврат Неопределено;
КонецФункции

// Возвращаемое значение:
//  - Строка - строка.
//  - См. также -- методы работы со строками.
Функция ВозвратСписокСмТакжеДвойнойДефис()
    Возврат "";
КонецФункции

Функция База()
    Возврат 1;
КонецФункции

// Возвращаемое значение:
//  См. База (см. также База)
Функция КопияСПояснениемСмТакже() Экспорт
    Возврат База();
КонецФункции"#;
        assert!(check_ast_diagnostic_with_config(code, enabled_config(), check).is_empty());

        let deprecated_broken = "// См. НетМетода. Устарела.\nПроцедура Копия()\nКонецПроцедуры";
        let diags = check_ast_diagnostic_with_config(deprecated_broken, enabled_config(), check);
        assert_eq!(diags.len(), 1, "unexpected diagnostics: {diags:?}");
        assert!(diags[0].message.contains("НетМетода"), "unexpected message: {}", diags[0].message);

        let one_sided_dash = "// Returns:\n//  - String - text.\n//  - See Missing -description.\nFunction Test()\n    Return Undefined;\nEndFunction";
        let diags = check_ast_diagnostic_with_config(one_sided_dash, enabled_config(), check);
        assert_eq!(diags.len(), 1, "unexpected diagnostics: {diags:?}");
        assert!(diags[0].message.contains("Missing"), "unexpected message: {}", diags[0].message);
    }

    #[test]
    fn validates_all_english_see_members_in_return_union() {
        let code = r#"// Returns:
//  See FirstMissing, See SecondMissing
Function Test()
    Return Undefined;
EndFunction"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        assert_eq!(diags.len(), 2, "unexpected diagnostics: {diags:?}");
    }
}
