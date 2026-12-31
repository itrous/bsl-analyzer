use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};
use hir::{MethodDocs, ModItem, RegionTree};
use ide_db::TextRange;
use stdx::case::CaseExt;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Info,
    scope: DiagnosticScope::All,
    modules: &[],
    minutes_to_fix: 1,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Brainoverload, MetadataTag::Badpractice],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
    clean_code_attribute: CleanCodeAttribute::Intentional,
    parameters: &[
        RuleParameter::boolean("checkAllRegion"),
        RuleParameter::boolean("checkEmptyPurpose"),
    ],
};

pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let code = DiagnosticCode::PublicMethodsDescription;

    if ctx.is_disabled_with_metadata(code) {
        return Vec::new();
    }

    let check_all_region = ctx
        .config
        .get_bool(DiagnosticCode::PublicMethodsDescription, "checkAllRegion")
        .unwrap_or(false);
    let check_empty_purpose = ctx
        .config
        .get_bool(DiagnosticCode::PublicMethodsDescription, "checkEmptyPurpose")
        .unwrap_or(false);

    let region_tree = ctx.region_tree();
    let item_tree = ctx.item_tree();
    let interface = ctx.module_interface();
    let module_data = ctx.module_data();

    let mut diagnostics = Vec::new();

    for method_id in module_data.procedures.iter().chain(module_data.functions.iter()) {
        let Some((is_export, name_range, source_range)) =
            item_tree.item_of(method_id.local_id).and_then(|item| match item {
                ModItem::Function(func_idx) => {
                    let func = item_tree.function(*func_idx);
                    Some((func.is_export, func.name_range, func.source_range))
                }
                ModItem::Procedure(proc_idx) => {
                    let proc = item_tree.procedure(*proc_idx);
                    Some((proc.is_export, proc.name_range, proc.source_range))
                }
                _ => None,
            })
        else {
            continue;
        };
        if !is_export {
            continue;
        }
        let docs =
            interface.find_method_by_key(method_id.local_id).and_then(|decl| decl.docs.as_deref());
        if let Some(diag) = check_method(
            ctx,
            name_range,
            source_range,
            docs,
            &region_tree,
            check_all_region,
            check_empty_purpose,
        ) {
            diagnostics.push(diag);
        }
    }

    diagnostics
}

fn check_method(
    ctx: &DiagnosticsContext,
    name_range: TextRange,
    source_range: TextRange,
    docs: Option<&MethodDocs>,
    region_tree: &RegionTree,
    check_all_region: bool,
    check_empty_purpose: bool,
) -> Option<Diagnostic> {
    let code = DiagnosticCode::PublicMethodsDescription;
    let message = match docs.filter(|docs| !docs.raw.is_empty()) {
        None => "Добавьте описание метода программного интерфейса",
        Some(docs) if check_empty_purpose && lacks_purpose(docs) => {
            "Опишите назначение метода: в его комментарии есть только служебные секции"
        }
        Some(_) => return None,
    };

    if check_all_region {
        return Some(create_diagnostic(name_range, message, code, ctx));
    }

    let region_idx = region_tree.region_containing(source_range)?;
    let root_idx = region_tree.root_ancestor(region_idx);
    let root_region = region_tree.region(root_idx);

    if is_public_api_region(root_region.name.as_str()) {
        return Some(create_diagnostic(name_range, message, code, ctx));
    }

    None
}

/// The comment goes straight to its sections. A `См.` / `See` reference stands for the whole
/// description, and when a comment starts with `Устарела` / `Deprecated` the text after the mark
/// is parsed as the deprecation note, so a purpose written there is not told apart from it.
fn lacks_purpose(docs: &MethodDocs) -> bool {
    docs.purpose.is_none() && !docs.is_hyperlink() && !docs.starts_with_deprecation()
}

fn is_public_api_region(name: &str) -> bool {
    let lower = name.fold_lower();
    lower == "программныйинтерфейс" || lower == "public"
}

fn create_diagnostic(
    range: TextRange,
    message: &str,
    code: DiagnosticCode,
    ctx: &DiagnosticsContext,
) -> Diagnostic {
    Diagnostic {
        code,
        message: message.to_string(),
        severity: ctx.severity(code),
        range,
        tags: ctx.tags(code),
        fixes: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::check;
    use crate::test_utils::{
        check_ast_diagnostic, check_ast_diagnostic_with_config, check_diagnostics_snapshot_for,
        format_diags,
    };
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use expect_test::expect;
    #[test]
    fn test_default_mode() {
        let code = r#"#Область ПрограммныйИнтерфейс

#Область ДочерняяОбласть

// Проверяет является ли вид ремонта бесплатным
//
// Параметры:
//  ВидРемонта - СправочникСсылка.ВидыРемонта - Проверяемый вид ремотна.
//
// Возвращаемое значение:
//  Булево.
//  Истина - Вид ремонта бестлатный.
//  Ложь - Вид ремонта платный или пустой.
//
Функция ЭтоБесплатный(ВидРемонта) Экспорт

	Если НЕ ЗначениеЗаполнено(ВидРемонта) Тогда

		Возврат Ложь;

	КонецЕсли;

	Возврат ЭтоКомплектация(ВидРемонта)
		ИЛИ (ОбщегоНазначения.ЗначениеРеквизитаОбъекта(ВидРемонта, "ТипРемонта") = Перечисления.ТипыРемонта.Бесплатный);

КонецФункции

// Проверяет является ли вид ремонта "КомплектацияАвтомобиля"
//
// Параметры:
//  ВидРемонта - СправочникСсылка.ВидыРемонта - Проверяемый вид ремонта.
//
// Возвращаемое значение:
//  Булево.
//
Функция ЭтоКомплектация(ВидРемонта) Экспорт

	Возврат (ВидРемонта = Справочники.ВидыРемонта.КомплектацияАвтомобиля);

КонецФункции

Функция БезОписанияНомер1() Экспорт

    Возврат Неопределено;

КонецФункции

Функция БезОписанияНоНеЭкспортная()

    Возврат Неопределено;

КонецФункции

#КонецОбласти

Функция БезОписанияНомер2() Экспорт

    Возврат Неопределено;

КонецФункции

#КонецОбласти

#Область СлужебныеПроцедурыИФункции

// Набор уровней для запросов в режиме совместимости с КЛАДР.
//
// Возвращаемое значение:
//     ФиксированныйМассив - набор числовых уровней.
//
Функция УровниКлассификатораКЛАДР() Экспорт

	Уровни = Новый Массив;
	Уровни.Добавить(1);
	Уровни.Добавить(3);
	Уровни.Добавить(4);
	Уровни.Добавить(6);
	Уровни.Добавить(7);

	Возврат Новый ФиксированныйМассив(Уровни);
КонецФункции

// Набор уровней для запросов ФИАС.
//
// Возвращаемое значение:
//     ФиксированныйМассив - набор числовых уровней.
//
Функция УровниКлассификатораФИАС() Экспорт

	Уровни = Новый Массив;
	Уровни.Добавить(1);
	Уровни.Добавить(2);
	Уровни.Добавить(3);
	Уровни.Добавить(5);
	Уровни.Добавить(4);
	Уровни.Добавить(6);
	Уровни.Добавить(7);
	Уровни.Добавить(90);
	Уровни.Добавить(91);

	Возврат Новый ФиксированныйМассив(Уровни);
КонецФункции

Функция БезОписанияНомер3() Экспорт

    Возврат Неопределено;

КонецФункции

#КонецОбласти
"#;
        let diagnostics = check_ast_diagnostic(code, check);
        expect![[r#"
            PublicMethodsDescription @ 42:9..42:26
              message: Добавьте описание метода программного интерфейса
              severity: Hint
            PublicMethodsDescription @ 56:9..56:26
              message: Добавьте описание метода программного интерфейса
              severity: Hint"#]]
        .assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_check_all_region() {
        let code = r#"#Область ПрограммныйИнтерфейс

#Область ДочерняяОбласть

// Проверяет является ли вид ремонта бесплатным
//
// Параметры:
//  ВидРемонта - СправочникСсылка.ВидыРемонта - Проверяемый вид ремотна.
//
// Возвращаемое значение:
//  Булево.
//  Истина - Вид ремонта бестлатный.
//  Ложь - Вид ремонта платный или пустой.
//
Функция ЭтоБесплатный(ВидРемонта) Экспорт

	Если НЕ ЗначениеЗаполнено(ВидРемонта) Тогда

		Возврат Ложь;

	КонецЕсли;

	Возврат ЭтоКомплектация(ВидРемонта)
		ИЛИ (ОбщегоНазначения.ЗначениеРеквизитаОбъекта(ВидРемонта, "ТипРемонта") = Перечисления.ТипыРемонта.Бесплатный);

КонецФункции

// Проверяет является ли вид ремонта "КомплектацияАвтомобиля"
//
// Параметры:
//  ВидРемонта - СправочникСсылка.ВидыРемонта - Проверяемый вид ремонта.
//
// Возвращаемое значение:
//  Булево.
//
Функция ЭтоКомплектация(ВидРемонта) Экспорт

	Возврат (ВидРемонта = Справочники.ВидыРемонта.КомплектацияАвтомобиля);

КонецФункции

Функция БезОписанияНомер1() Экспорт

    Возврат Неопределено;

КонецФункции

Функция БезОписанияНоНеЭкспортная()

    Возврат Неопределено;

КонецФункции

#КонецОбласти

Функция БезОписанияНомер2() Экспорт

    Возврат Неопределено;

КонецФункции

#КонецОбласти

#Область СлужебныеПроцедурыИФункции

// Набор уровней для запросов в режиме совместимости с КЛАДР.
//
// Возвращаемое значение:
//     ФиксированныйМассив - набор числовых уровней.
//
Функция УровниКлассификатораКЛАДР() Экспорт

	Уровни = Новый Массив;
	Уровни.Добавить(1);
	Уровни.Добавить(3);
	Уровни.Добавить(4);
	Уровни.Добавить(6);
	Уровни.Добавить(7);

	Возврат Новый ФиксированныйМассив(Уровни);
КонецФункции

// Набор уровней для запросов ФИАС.
//
// Возвращаемое значение:
//     ФиксированныйМассив - набор числовых уровней.
//
Функция УровниКлассификатораФИАС() Экспорт

	Уровни = Новый Массив;
	Уровни.Добавить(1);
	Уровни.Добавить(2);
	Уровни.Добавить(3);
	Уровни.Добавить(5);
	Уровни.Добавить(4);
	Уровни.Добавить(6);
	Уровни.Добавить(7);
	Уровни.Добавить(90);
	Уровни.Добавить(91);

	Возврат Новый ФиксированныйМассив(Уровни);
КонецФункции

Функция БезОписанияНомер3() Экспорт

    Возврат Неопределено;

КонецФункции

#КонецОбласти
"#;

        let mut config = DiagnosticsConfig::default();
        config.parameters.insert(
            DiagnosticCode::PublicMethodsDescription,
            serde_json::json!({"checkAllRegion": true}),
        );

        let diagnostics = check_ast_diagnostic_with_config(code, config, check);
        expect![[r#"
            PublicMethodsDescription @ 42:9..42:26
              message: Добавьте описание метода программного интерфейса
              severity: Hint
            PublicMethodsDescription @ 56:9..56:26
              message: Добавьте описание метода программного интерфейса
              severity: Hint
            PublicMethodsDescription @ 104:9..104:26
              message: Добавьте описание метода программного интерфейса
              severity: Hint"#]]
        .assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_method_with_description() {
        let code = r#"
#Область ПрограммныйИнтерфейс

// Описание метода
Функция СОписанием() Экспорт
    Возврат Неопределено;
КонецФункции

#КонецОбласти
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::PublicMethodsDescription,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_non_export_method() {
        let code = r#"
#Область ПрограммныйИнтерфейс

Функция НеЭкспортная()
    Возврат Неопределено;
КонецФункции

#КонецОбласти
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::PublicMethodsDescription,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_export_outside_api_region() {
        let code = r#"
#Область СлужебныеПроцедурыИФункции

Функция СлужебнаяЭкспортная() Экспорт
    Возврат Неопределено;
КонецФункции

#КонецОбласти
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::PublicMethodsDescription,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_export_outside_api_region_with_check_all() {
        let code = r#"
#Область СлужебныеПроцедурыИФункции

Функция СлужебнаяЭкспортная() Экспорт
    Возврат Неопределено;
КонецФункции

#КонецОбласти
"#;
        let mut config = DiagnosticsConfig::default();
        config.parameters.insert(
            DiagnosticCode::PublicMethodsDescription,
            serde_json::json!({"checkAllRegion": true}),
        );

        let diagnostics = check_ast_diagnostic_with_config(code, config, check);
        expect![[r#"
            PublicMethodsDescription @ 4:9..4:28
              message: Добавьте описание метода программного интерфейса
              severity: Hint"#]]
        .assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_nested_region() {
        let code = r#"
#Область ПрограммныйИнтерфейс

#Область Вложенная

Функция БезОписания() Экспорт
    Возврат Неопределено;
КонецФункции

#КонецОбласти

#КонецОбласти
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::PublicMethodsDescription,
            expect![[r#"
                PublicMethodsDescription @ 6:9..6:20
                  message: Добавьте описание метода программного интерфейса
                  severity: Hint"#]],
        );
    }

    #[test]
    fn test_english_keywords() {
        let code = r#"
#Region Public

Function NoDescription() Export
    Return Undefined;
EndFunction

#EndRegion
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::PublicMethodsDescription,
            expect![[r#"
                PublicMethodsDescription @ 4:10..4:23
                  message: Добавьте описание метода программного интерфейса
                  severity: Hint"#]],
        );
    }

    #[test]
    fn test_internal_region_not_checked() {
        let code = r#"
#Region Internal

Function NoDescription() Export
    Return Undefined;
EndFunction

#EndRegion
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::PublicMethodsDescription,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_service_api_region_not_checked() {
        let code = r#"
#Область СлужебныйПрограммныйИнтерфейс

Функция БезОписания() Экспорт
    Возврат Неопределено;
КонецФункции

#КонецОбласти
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::PublicMethodsDescription,
            expect![[r#""#]],
        );
    }

    fn check_empty_purpose(code: &str) -> String {
        let mut config = DiagnosticsConfig::default();
        config.parameters.insert(
            DiagnosticCode::PublicMethodsDescription,
            serde_json::json!({"checkEmptyPurpose": true}),
        );
        format_diags(code, &check_ast_diagnostic_with_config(code, config, check))
    }

    const WITHOUT_PURPOSE: &str = r#"
#Область ПрограммныйИнтерфейс

// Параметры:
//  Код - Число - Код.
Процедура Обработать(Код) Экспорт
КонецПроцедуры

#КонецОбласти
"#;

    #[test]
    fn test_empty_purpose_is_not_reported_by_default() {
        let diagnostics =
            check_ast_diagnostic_with_config(WITHOUT_PURPOSE, DiagnosticsConfig::default(), check);
        assert_eq!(format_diags(WITHOUT_PURPOSE, &diagnostics), "");
    }

    #[test]
    fn test_empty_purpose() {
        expect![[r#"
            PublicMethodsDescription @ 6:11..6:21
              message: Опишите назначение метода: в его комментарии есть только служебные секции
              severity: Hint"#]]
        .assert_eq(&check_empty_purpose(WITHOUT_PURPOSE));
    }

    #[test]
    fn test_purpose_before_sections() {
        let code = r#"
#Область ПрограммныйИнтерфейс

// Обрабатывает запись с указанным кодом.
// Параметры:
//  Код - Число - Код.
Процедура Обработать(Код) Экспорт
КонецПроцедуры

#КонецОбласти
"#;
        assert_eq!(check_empty_purpose(code), "");
    }

    #[test]
    fn test_purpose_that_starts_with_a_negative_number() {
        let code = r#"
#Region Public

// Returns -1 if A is less than B, 0 if equal, and 1 otherwise.
// Parameters:
//  A - Number - First operand.
//  B - Number - Second operand.
// Returns:
//  Number - Comparison result.
Function CompareNumbers(A, B) Export
    Return ?(A < B, -1, ?(A > B, 1, 0));
EndFunction

#EndRegion
"#;
        assert_eq!(check_empty_purpose(code), "");
    }

    #[test]
    fn test_empty_purpose_english() {
        let code = r#"
#Region PUBLIC

// PARAMETERS:
//  Code - Number - Code.
//
// Returns:
//  Boolean - True if processed.
Function Process(Code) Export
    Return True;
EndFunction

// Processes the record with the given code.
//
// Parameters:
//  Code - Number - Code.
//
// Returns:
//  Boolean - True if processed.
Function ProcessDescribed(Code) Export
    Return True;
EndFunction

#EndRegion
"#;
        expect![[r#"
            PublicMethodsDescription @ 9:10..9:17
              message: Опишите назначение метода: в его комментарии есть только служебные секции
              severity: Hint"#]]
        .assert_eq(&check_empty_purpose(code));
    }

    #[test]
    fn test_empty_purpose_with_other_sections() {
        let code = r#"
#Область ПрограммныйИнтерфейс

//
// Возвращаемое значение:
//  Число - Код.
&НаСервере
Функция Код() Экспорт
    Возврат 1;
КонецФункции

// Пример:
//  Модуль.Выполнить();
Процедура Выполнить() Экспорт
КонецПроцедуры

#КонецОбласти
"#;
        expect![[r#"
            PublicMethodsDescription @ 8:9..8:12
              message: Опишите назначение метода: в его комментарии есть только служебные секции
              severity: Hint
            PublicMethodsDescription @ 14:11..14:20
              message: Опишите назначение метода: в его комментарии есть только служебные секции
              severity: Hint"#]]
        .assert_eq(&check_empty_purpose(code));
    }

    #[test]
    fn test_missing_comment_keeps_its_message_with_empty_purpose_check() {
        let code = r#"
#Область ПрограммныйИнтерфейс

Процедура БезКомментария() Экспорт
КонецПроцедуры

//
Процедура СПустымКомментарием() Экспорт
КонецПроцедуры

#КонецОбласти
"#;
        expect![[r#"
            PublicMethodsDescription @ 4:11..4:25
              message: Добавьте описание метода программного интерфейса
              severity: Hint
            PublicMethodsDescription @ 8:11..8:30
              message: Добавьте описание метода программного интерфейса
              severity: Hint"#]]
        .assert_eq(&check_empty_purpose(code));
    }

    #[test]
    fn test_reference_replaces_purpose() {
        for reference in ["См. ДругойМодуль.Обработать", "See OtherModule.Process"]
        {
            for sections in ["", "// Параметры:\n//  Код - Число - Код.\n"] {
                let code = format!(
                    "#Область Public\n// {reference}\n{sections}\
                     Процедура Обработать(Код) Экспорт\nКонецПроцедуры\n#КонецОбласти\n"
                );
                assert_eq!(check_empty_purpose(&code), "", "{code}");
            }
        }
    }

    #[test]
    fn test_deprecated_method_without_purpose() {
        for deprecation in [
            "Устарела. Следует использовать НовыйМетод.",
            "Устарела.",
            "Deprecated. Use NewMethod instead.",
        ] {
            let code = format!(
                "#Область Public\n// {deprecation}\n// Обрабатывает запись.\n\
                 // Параметры:\n//  Код - Число - Код.\n\
                 Процедура Обработать(Код) Экспорт\nКонецПроцедуры\n#КонецОбласти\n"
            );
            assert_eq!(check_empty_purpose(&code), "", "{code}");
        }
    }

    #[test]
    fn test_deprecated_word_inside_section_does_not_suppress_empty_purpose() {
        let english = r#"
#Region Public

// Parameters:
//  IncludeDeprecated - Boolean - Include obsolete items.
Procedure LoadItems(IncludeDeprecated) Export
EndProcedure

#EndRegion
"#;
        expect![[r#"
            PublicMethodsDescription @ 6:11..6:20
              message: Опишите назначение метода: в его комментарии есть только служебные секции
              severity: Hint"#]]
        .assert_eq(&check_empty_purpose(english));

        let russian = r#"
#Область ПрограммныйИнтерфейс

// Параметры:
//  Код - Число - признак устарела ли запись.
Процедура Обработать(Код) Экспорт
КонецПроцедуры

#КонецОбласти
"#;
        expect![[r#"
            PublicMethodsDescription @ 6:11..6:21
              message: Опишите назначение метода: в его комментарии есть только служебные секции
              severity: Hint"#]]
        .assert_eq(&check_empty_purpose(russian));
    }

    #[test]
    fn test_suppression_directive_is_not_an_empty_purpose() {
        for directive in ["BSLLS:MethodSize-off", "bsl-analyzer:off MethodSize"] {
            let code = format!(
                "#Область Public\n// {directive}\n\
                 Процедура Обработать() Экспорт\nКонецПроцедуры\n#КонецОбласти\n"
            );
            assert_eq!(check_empty_purpose(&code), "", "{code}");
        }
    }

    #[test]
    fn test_empty_purpose_non_export_method() {
        let code = WITHOUT_PURPOSE.replace(" Экспорт", "");
        assert_eq!(check_empty_purpose(&code), "");
    }

    #[test]
    fn test_empty_purpose_follows_check_all_region() {
        let code = WITHOUT_PURPOSE.replace("ПрограммныйИнтерфейс", "СлужебныеПроцедурыИФункции");
        assert_eq!(check_empty_purpose(&code), "");

        let mut config = DiagnosticsConfig::default();
        config.parameters.insert(
            DiagnosticCode::PublicMethodsDescription,
            serde_json::json!({"checkAllRegion": true, "checkEmptyPurpose": true}),
        );
        let diagnostics = check_ast_diagnostic_with_config(&code, config, check);
        expect![[r#"
            PublicMethodsDescription @ 6:11..6:21
              message: Опишите назначение метода: в его комментарии есть только служебные секции
              severity: Hint"#]]
        .assert_eq(&format_diags(&code, &diagnostics));
    }
}
