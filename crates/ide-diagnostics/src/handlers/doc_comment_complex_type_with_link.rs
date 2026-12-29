use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};
use hir::docs::DocTypeSlot;
use hir::DocSeeTargetResolution;
use rustc_hash::FxHashSet;
use stdx::case::CaseExt;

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
        RuleParameter::text_list("complexTypes"),
    ],
};

const DEFAULT_COMPLEX_TYPES: &[&str] = &[
    "Структура",
    "ФиксированнаяСтруктура",
    "Соответствие",
    "ФиксированноеСоответствие",
    "ТаблицаЗначений",
    "ДеревоЗначений",
    "СписокЗначений",
    "Массив",
    "ФиксированныйМассив",
    "Structure",
    "FixedStructure",
    "Map",
    "FixedMap",
    "ValueTable",
    "ValueTree",
    "ValueList",
    "Array",
    "FixedArray",
];

pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let code = DiagnosticCode::DocCommentComplexTypeWithLink;

    if ctx.is_disabled_with_metadata(code) {
        return Vec::new();
    }

    let complex_types = configured_complex_types(ctx, code);
    if complex_types.is_empty() {
        return Vec::new();
    }

    let module_data = ctx.module_data();
    let mut diagnostics = Vec::new();

    for method_id in module_data.procedures.iter().chain(module_data.functions.iter()) {
        let Some(structure) = ctx.method_doc_structure(*method_id) else {
            continue;
        };
        for param in &structure.parameters {
            check_type_slots(ctx, code, &complex_types, &param.slots, &mut diagnostics);
        }
        check_type_slots(ctx, code, &complex_types, &structure.return_slots, &mut diagnostics);
    }

    diagnostics
}

fn configured_complex_types(ctx: &DiagnosticsContext, code: DiagnosticCode) -> FxHashSet<String> {
    match ctx.config.get_string_array(code, "complexTypes") {
        Some(custom) => {
            custom.into_iter().map(|s| s.trim().fold_lower()).filter(|s| !s.is_empty()).collect()
        }
        None => DEFAULT_COMPLEX_TYPES.iter().map(|s| s.fold_lower()).collect(),
    }
}

fn check_type_slots(
    ctx: &DiagnosticsContext,
    code: DiagnosticCode,
    complex_types: &FxHashSet<String>,
    slots: &[DocTypeSlot],
    out: &mut Vec<Diagnostic>,
) {
    if let [slot] = slots {
        if let [ty] = slot.types.as_slice() {
            if !ty.is_hyperlink
                && !ty.has_element_type
                && slot.description_element.is_none()
                && ty.fields.is_empty()
                && ty.map_entries.is_empty()
                && complex_types.contains(&ty.bare_name.fold_lower())
                && slot.description_see_links.len() == 1
            {
                let link = &slot.description_see_links[0];
                if !link.is_collection_element_link {
                    if let Some(target) = link.qualified_target.as_ref() {
                        if ctx.resolve_doc_see_target(target) == DocSeeTargetResolution::Resolved {
                            out.push(Diagnostic {
                                code,
                                message: format!(
                                    "Уберите избыточный тип \"{}\" перед ссылкой \"{}\"",
                                    ty.bare_name, link.target
                                ),
                                severity: ctx.severity(code),
                                range: ty.name_range,
                                tags: ctx.tags(code),
                                fixes: vec![],
                            });
                        }
                    }
                }
            }
        }
    }

    for slot in slots {
        for ty in &slot.types {
            for field in &ty.fields {
                check_type_slots(ctx, code, complex_types, &field.slots, out);
            }
            for entry in &ty.map_entries {
                check_type_slots(ctx, code, complex_types, std::slice::from_ref(&entry.slot), out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::check;
    use crate::test_utils::{check_ast_diagnostic_with_config, format_diags};
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use expect_test::expect;

    fn enabled_config() -> DiagnosticsConfig {
        let mut config = DiagnosticsConfig::default();
        config.enabled.push(DiagnosticCode::DocCommentComplexTypeWithLink);
        config
    }

    #[test]
    fn disabled_by_default() {
        let code = r#"Функция Создать()
    Возврат Новый Структура;
КонецФункции

// Параметры:
//  Данные - Структура - см. Создать
Процедура Тест(Данные)
КонецПроцедуры"#;
        assert!(
            check_ast_diagnostic_with_config(code, DiagnosticsConfig::default(), check).is_empty()
        );
    }

    #[test]
    fn reports_single_complex_type_with_resolvable_link_and_skips_exceptions() {
        let code = r#"Функция Создать()
    Возврат Новый Структура;
КонецФункции

// Параметры:
//  А - Структура - см. Создать
//  Б - см. Создать
//  В - Структура - см. Несуществующий.Метод
//  Г - Структура, Неопределено - см. Создать
//  Д - Массив из Структура - см. Создать
//  Е - Структура - см. Создать или см. Создать
//  Ж - Структура:
//   * Поле - Структура - см. Создать
//
// Возвращаемое значение:
//  Структура - см. Создать
Функция Тест(А, Б, В, Г, Д, Е, Ж)
    Возврат Неопределено;
КонецФункции"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        expect![[r#"
            DocCommentComplexTypeWithLink @ 6:9..6:18
              message: Уберите избыточный тип "Структура" перед ссылкой "Создать"
              severity: Information
            DocCommentComplexTypeWithLink @ 13:15..13:24
              message: Уберите избыточный тип "Структура" перед ссылкой "Создать"
              severity: Information
            DocCommentComplexTypeWithLink @ 16:5..16:14
              message: Уберите избыточный тип "Структура" перед ссылкой "Создать"
              severity: Information"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn supports_english_and_custom_complex_types() {
        let code = r#"Function Create()
    Return New Structure;
EndFunction

// Parameters:
//  Data - Structure - see Create
//  List - Array - see Create
Procedure Test(Data, List)
EndProcedure"#;
        let mut config = enabled_config();
        config.parameters.insert(
            DiagnosticCode::DocCommentComplexTypeWithLink,
            serde_json::json!({"complexTypes": ["Structure"]}),
        );
        let diags = check_ast_diagnostic_with_config(code, config, check);
        expect![[r#"
            DocCommentComplexTypeWithLink @ 6:12..6:21
              message: Уберите избыточный тип "Structure" перед ссылкой "Create"
              severity: Information"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn resolves_cross_module_target_and_skips_unreadable_module() {
        let object = |kind: &str, name: &str, uuid: u8| {
            format!(
                r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <{kind} uuid="00000000-0000-0000-0000-00000000000{uuid}">
        <Properties><Name>{name}</Name></Properties>
        <ChildObjects>
            <CommonModule>Схемы</CommonModule>
            <CommonModule>Закрытый</CommonModule>
            <CommonModule>Проверяемый</CommonModule>
        </ChildObjects>
    </{kind}>
</MetaDataObject>"#
            )
        };
        let checked = "CommonModules/Проверяемый/Ext/Module.bsl";
        let unreadable = "CommonModules/Закрытый/Ext/Module.bsl";
        let source = r#"// Параметры:
//  А - Структура - см. Схемы.Создать
//  Б - Структура - см. Схемы.НетМетода
//  В - Структура - см. Закрытый.Создать
//  Г - Структура - см. Схемы..Создать
Процедура Тест(А, Б, В, Г)
КонецПроцедуры
"#;
        let files = [
            ("Configuration.xml", object("Configuration", "Проверка", 1)),
            ("CommonModules/Схемы.xml", object("CommonModule", "Схемы", 2)),
            ("CommonModules/Закрытый.xml", object("CommonModule", "Закрытый", 3)),
            ("CommonModules/Проверяемый.xml", object("CommonModule", "Проверяемый", 4)),
            (
                "CommonModules/Схемы/Ext/Module.bsl",
                "Функция Создать() Экспорт\n\tВозврат Новый Структура;\nКонецФункции\n".to_owned(),
            ),
            (unreadable, String::new()),
            (checked, source.to_owned()),
        ];
        let files = files.each_ref().map(|(p, t)| (*p, t.as_str()));
        let diags: Vec<_> =
            crate::test_utils::check_config_files_with_unreadable(&files, checked, &[unreadable])
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::DocCommentComplexTypeWithLink)
                .collect();
        expect![[r#"
            DocCommentComplexTypeWithLink @ 2:9..2:18
              message: Уберите избыточный тип "Структура" перед ссылкой "Схемы.Создать"
              severity: Information"#]]
        .assert_eq(&format_diags(source, &diags));
    }

    #[test]
    fn reports_multiline_return_see_and_quoted_map_entry_link() {
        let code = r#"Функция Создать()
    Возврат Новый Структура;
КонецФункции

// Параметры:
//  Данные - Соответствие:
//   * "Ключ" - Структура - см. Создать
//
// Возвращаемое значение:
//  Структура
//  см. Создать
Функция Тест(Данные)
    Возврат Новый Структура;
КонецФункции"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        expect![[r#"
            DocCommentComplexTypeWithLink @ 7:17..7:26
              message: Уберите избыточный тип "Структура" перед ссылкой "Создать"
              severity: Information
            DocCommentComplexTypeWithLink @ 10:5..10:14
              message: Уберите избыточный тип "Структура" перед ссылкой "Создать"
              severity: Information"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn ignores_malformed_trailing_dots_in_see_link() {
        let code = r#"Функция _Создать()
    Возврат Новый Структура;
КонецФункции

// Параметры:
//  Данные - Структура - см. _Создать..()
Процедура Тест(Данные)
КонецПроцедуры"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        assert!(diags.is_empty(), "unexpected diagnostics: {:?}", diags);
    }

    #[test]
    fn isolates_repeated_returns_sections() {
        let code = r#"Function Create()
    Return New Structure;
EndFunction

// Возвращаемое значение: Структура
// Returns: See Create
Function Test()
    Return New Structure;
EndFunction"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        assert!(diags.is_empty(), "unexpected diagnostics: {:?}", diags);
    }

    #[test]
    fn ignores_element_link_after_iz_for_collection() {
        let code = r#"Функция СоздатьЭлемент()
    Возврат Новый Структура;
КонецФункции

// Параметры:
//  Данные - Массив - из см. СоздатьЭлемент
//  Перенос - Массив - из
//    см. СоздатьЭлемент
Процедура Тест(Данные, Перенос)
КонецПроцедуры"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        assert!(diags.is_empty(), "unexpected diagnostics: {:?}", diags);
    }
}
