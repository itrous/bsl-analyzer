use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};
use hir::docs::{DocSeeLinkSpan, DocTypeSlot, DocTypeSpan};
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
        RuleParameter::text_list("collectionTypes"),
    ],
};

const DEFAULT_COLLECTION_TYPES: &[&str] = &[
    "Массив",
    "ФиксированныйМассив",
    "Соответствие",
    "ФиксированноеСоответствие",
    "СписокЗначений",
    "ФиксированнаяКоллекция",
    "Array",
    "FixedArray",
    "Map",
    "FixedMap",
    "ValueList",
    "FixedCollection",
];

pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let code = DiagnosticCode::DocCommentCollectionItemType;

    if ctx.is_disabled_with_metadata(code) {
        return Vec::new();
    }

    let collection_types = configured_collection_types(ctx, code);
    if collection_types.is_empty() {
        return Vec::new();
    }

    let module_data = ctx.module_data();
    let mut diagnostics = Vec::new();

    for method_id in module_data.procedures.iter().chain(module_data.functions.iter()) {
        let Some(structure) = ctx.method_doc_structure(*method_id) else {
            continue;
        };
        for param in &structure.parameters {
            for slot in &param.slots {
                check_slot(ctx, code, &collection_types, slot, &mut diagnostics);
            }
        }
        for slot in &structure.return_slots {
            check_slot(ctx, code, &collection_types, slot, &mut diagnostics);
        }
    }

    diagnostics
}

fn configured_collection_types(
    ctx: &DiagnosticsContext,
    code: DiagnosticCode,
) -> FxHashSet<String> {
    match ctx.config.get_string_array(code, "collectionTypes") {
        Some(custom) => {
            custom.into_iter().map(|s| s.trim().fold_lower()).filter(|s| !s.is_empty()).collect()
        }
        None => DEFAULT_COLLECTION_TYPES.iter().map(|s| s.fold_lower()).collect(),
    }
}

fn check_slot(
    ctx: &DiagnosticsContext,
    code: DiagnosticCode,
    collection_types: &FxHashSet<String>,
    slot: &DocTypeSlot,
    out: &mut Vec<Diagnostic>,
) {
    let slot_has_element = slot.description_element.is_some();
    let slot_has_link = has_resolvable_see_link(ctx, &slot.description_see_links);
    for ty in &slot.types {
        check_type_span(ctx, code, collection_types, ty, slot_has_element, slot_has_link, out);
    }
    if let Some(elem) = &slot.description_element {
        check_type_span(ctx, code, collection_types, elem, false, false, out);
    }
}

fn check_type_span(
    ctx: &DiagnosticsContext,
    code: DiagnosticCode,
    collection_types: &FxHashSet<String>,
    ty: &DocTypeSpan,
    slot_has_element: bool,
    slot_has_link: bool,
    out: &mut Vec<Diagnostic>,
) {
    if !ty.is_hyperlink
        && !ty.has_element_type
        && !slot_has_element
        && !slot_has_link
        && !(is_map_type(&ty.bare_name) && !ty.map_entries.is_empty())
        && collection_types.contains(&ty.bare_name.fold_lower())
    {
        out.push(Diagnostic {
            code,
            message: format!("Укажите тип элементов коллекции \"{}\"", ty.bare_name),
            severity: ctx.severity(code),
            range: ty.name_range,
            tags: ctx.tags(code),
            fixes: vec![],
        });
    }

    for elem in &ty.element_types {
        check_type_span(ctx, code, collection_types, elem, false, false, out);
    }
    for field in &ty.fields {
        for field_slot in &field.slots {
            check_slot(ctx, code, collection_types, field_slot, out);
        }
    }
    for entry in &ty.map_entries {
        check_slot(ctx, code, collection_types, &entry.slot, out);
    }
}

fn is_map_type(name: &str) -> bool {
    matches!(
        name.fold_lower().as_str(),
        "соответствие" | "фиксированноесоответствие" | "map" | "fixedmap"
    )
}

fn has_resolvable_see_link(ctx: &DiagnosticsContext, links: &[DocSeeLinkSpan]) -> bool {
    links.iter().any(|link| {
        let Some(target) = link.qualified_target.as_ref() else {
            return false;
        };
        !matches!(ctx.resolve_doc_see_target(target), DocSeeTargetResolution::Unresolved)
    })
}

#[cfg(test)]
mod tests {
    use super::check;
    use crate::test_utils::{check_ast_diagnostic_with_config, format_diags};
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use expect_test::expect;

    fn enabled_config() -> DiagnosticsConfig {
        let mut config = DiagnosticsConfig::default();
        config.enabled.push(DiagnosticCode::DocCommentCollectionItemType);
        config
    }

    #[test]
    fn disabled_by_default() {
        let code = r#"// Параметры:
//  Список - Массив - элементы.
Процедура Тест(Список)
КонецПроцедуры"#;
        let diags = check_ast_diagnostic_with_config(code, DiagnosticsConfig::default(), check);
        assert!(diags.is_empty());
    }

    #[test]
    fn flags_bare_collections_and_allows_element_types_and_value_tables() {
        let code = r#"// Параметры:
//  А - Массив - без типа элемента.
//  Б - Массив из Строка - корректно.
//  В - Массив из Массив - вложенный без типа.
//  Г - ТаблицаЗначений - не входит в default.
//  Д - ДеревоЗначений - не входит в default.
//  Е - Соответствие - без КлючИЗначение.
//
// Возвращаемое значение:
//  ФиксированныйМассив - возврат без типа элемента.
Функция Тест(А, Б, В, Г, Д, Е)
    Возврат Неопределено;
КонецФункции"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        expect![[r#"
            DocCommentCollectionItemType @ 2:9..2:15
              message: Укажите тип элементов коллекции "Массив"
              severity: Information
            DocCommentCollectionItemType @ 4:19..4:25
              message: Укажите тип элементов коллекции "Массив"
              severity: Information
            DocCommentCollectionItemType @ 7:9..7:21
              message: Укажите тип элементов коллекции "Соответствие"
              severity: Information
            DocCommentCollectionItemType @ 10:5..10:24
              message: Укажите тип элементов коллекции "ФиксированныйМассив"
              severity: Information"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn allows_resolvable_see_link_and_supports_custom_collection_types() {
        let code = r#"// Возвращаемое значение:
//  Массив из Строка - результат.
Функция ПолучитьСписок()
    Возврат Новый Массив;
КонецФункции

// Параметры:
//  А - Массив - см. ПолучитьСписок
//  Б - ТаблицаЗначений - таблица.
Процедура Тест(А, Б)
КонецПроцедуры"#;
        let mut config = enabled_config();
        config.parameters.insert(
            DiagnosticCode::DocCommentCollectionItemType,
            serde_json::json!({"collectionTypes": ["Массив", "ТаблицаЗначений"]}),
        );
        let diags = check_ast_diagnostic_with_config(code, config, check);
        expect![[r#"
            DocCommentCollectionItemType @ 9:9..9:24
              message: Укажите тип элементов коллекции "ТаблицаЗначений"
              severity: Information"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn supports_english_collections_and_quoted_map_entries() {
        let code = r#"// Parameters:
//  Items - Array - missing item type.
//  Typed - Array of String - valid.
//  Keyed - Map:
//   * "Key" - String - valid documented map entry.
//  BareMap - FixedMap - missing item type.
Procedure Test(Items, Typed, Keyed, BareMap)
EndProcedure"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        expect![[r#"
            DocCommentCollectionItemType @ 2:13..2:18
              message: Укажите тип элементов коллекции "Array"
              severity: Information
            DocCommentCollectionItemType @ 6:15..6:23
              message: Укажите тип элементов коллекции "FixedMap"
              severity: Information"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn handles_cross_module_resolved_unresolved_and_unreadable_links() {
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
//  А - Массив - см. Схемы.Создать
//  Б - Массив - см. Схемы.НетМетода
//  В - Массив - см. Закрытый.Создать
Процедура Тест(А, Б, В)
КонецПроцедуры
"#;
        let files = [
            ("Configuration.xml", object("Configuration", "Проверка", 1)),
            ("CommonModules/Схемы.xml", object("CommonModule", "Схемы", 2)),
            ("CommonModules/Закрытый.xml", object("CommonModule", "Закрытый", 3)),
            ("CommonModules/Проверяемый.xml", object("CommonModule", "Проверяемый", 4)),
            (
                "CommonModules/Схемы/Ext/Module.bsl",
                "Функция Создать() Экспорт\n\tВозврат Новый Массив;\nКонецФункции\n".to_owned(),
            ),
            (unreadable, String::new()),
            (checked, source.to_owned()),
        ];
        let files = files.each_ref().map(|(p, t)| (*p, t.as_str()));
        let diags: Vec<_> =
            crate::test_utils::check_config_files_with_unreadable(&files, checked, &[unreadable])
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::DocCommentCollectionItemType)
                .collect();
        expect![[r#"
            DocCommentCollectionItemType @ 3:9..3:15
              message: Укажите тип элементов коллекции "Массив"
              severity: Information"#]]
        .assert_eq(&format_diags(source, &diags));
    }

    #[test]
    fn supports_description_element_unions_map_entry_links_and_multiline_return_see() {
        let code = r#"Функция Список()
    Возврат Новый Массив;
КонецФункции

Функция _Список()
    Возврат Новый Массив;
КонецФункции

// Параметры:
//  А - Массив - из Строка
//  Б - Массив, Неопределено - см. Список
//  В - Соответствие:
//   * "items" - Массив - см. Список
//  Г - Массив - см. _Список
//
// Возвращаемое значение:
//  Массив
//  См. Список
Функция Тест(А, Б, В, Г)
    Возврат Новый Массив;
КонецФункции"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        assert!(diags.is_empty(), "unexpected diagnostics: {:?}", diags);
    }

    #[test]
    fn does_not_exempt_non_map_collection_with_quoted_entries_or_malformed_see() {
        let code = r#"Функция Создать()
    Возврат Новый Массив;
КонецФункции

// Parameters:
//  Items - Array:
//   * "ID" - Number
//  BadLink - Array - см. ..Создать
Procedure Test(Items, BadLink)
EndProcedure"#;
        let diags = check_ast_diagnostic_with_config(code, enabled_config(), check);
        expect![[r#"
            DocCommentCollectionItemType @ 6:13..6:18
              message: Укажите тип элементов коллекции "Array"
              severity: Information
            DocCommentCollectionItemType @ 8:15..8:20
              message: Укажите тип элементов коллекции "Array"
              severity: Information"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn distinguishes_prose_with_iz_handles_fixed_collection_and_deduplicates_union_tail() {
        let prose_code = r#"// Параметры:
//  Данные - Массив - из базы загружаются только активные записи.
Процедура Тест(Данные)
КонецПроцедуры"#;
        let prose_diags = check_ast_diagnostic_with_config(prose_code, enabled_config(), check);
        assert_eq!(prose_diags.len(), 1);

        let fixed_coll = r#"// Parameters:
//  Items - FixedCollection - of String
Procedure Test(Items)
EndProcedure"#;
        assert!(check_ast_diagnostic_with_config(fixed_coll, enabled_config(), check).is_empty());

        let union_tail = r#"// Параметры:
//  А - Массив, ФиксированныйМассив - из Массив
Процедура Тест(А)
КонецПроцедуры"#;
        let union_diags = check_ast_diagnostic_with_config(union_tail, enabled_config(), check);
        assert_eq!(union_diags.len(), 1);

        let lowercase_ref_vs_abbrev = r#"// Параметры:
//  А - Массив - из справочникссылка.товары
//  Б - Массив - из БД.
//  В - Массив - из см. выше
//  Г - Массив - из БД. Описание
Процедура Тест(А, Б, В, Г)
КонецПроцедуры"#;
        let diags =
            check_ast_diagnostic_with_config(lowercase_ref_vs_abbrev, enabled_config(), check);
        expect![[r#"
            DocCommentCollectionItemType @ 3:9..3:15
              message: Укажите тип элементов коллекции "Массив"
              severity: Information
            DocCommentCollectionItemType @ 4:9..4:15
              message: Укажите тип элементов коллекции "Массив"
              severity: Information
            DocCommentCollectionItemType @ 5:9..5:15
              message: Укажите тип элементов коллекции "Массив"
              severity: Information"#]]
        .assert_eq(&format_diags(lowercase_ref_vs_abbrev, &diags));

        let multiline_see_param = r#"Функция Список()
    Возврат Новый Массив;
КонецФункции

// Параметры:
//  Данные - Массив
//    См. Список
Процедура Тест(Данные)
КонецПроцедуры"#;
        assert!(check_ast_diagnostic_with_config(multiline_see_param, enabled_config(), check)
            .is_empty());
    }
}
