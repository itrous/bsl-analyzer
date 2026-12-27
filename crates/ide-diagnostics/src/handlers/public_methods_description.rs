use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};
use hir::{MethodId, ModItem, RegionTree};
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

    let region_tree = ctx.region_tree();
    let item_tree = ctx.item_tree();
    let module_data = ctx.module_data();

    let mut diagnostics = Vec::new();

    for method_id in module_data.procedures.iter().chain(module_data.functions.iter()) {
        if let Some(diag) =
            check_method(ctx, *method_id, &item_tree, &region_tree, check_all_region, code)
        {
            diagnostics.push(diag);
        }
    }

    diagnostics
}

fn check_method(
    ctx: &DiagnosticsContext,
    method_id: MethodId,
    item_tree: &hir::ItemTree,
    region_tree: &RegionTree,
    check_all_region: bool,
    code: DiagnosticCode,
) -> Option<Diagnostic> {
    let (is_export, name_range, source_range) =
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
        })?;

    if !is_export {
        return None;
    }

    let docs = ctx.method_docs(method_id);
    let has_description = docs.as_ref().is_some_and(|d| !d.raw.is_empty());

    if has_description {
        return None;
    }

    if check_all_region {
        return Some(create_diagnostic(name_range, code, ctx));
    }

    let region_idx = region_tree.region_containing(source_range)?;
    let root_idx = region_tree.root_ancestor(region_idx);
    let root_region = region_tree.region(root_idx);

    if is_public_api_region(root_region.name.as_str()) {
        return Some(create_diagnostic(name_range, code, ctx));
    }

    None
}

fn is_public_api_region(name: &str) -> bool {
    let lower = name.fold_lower();
    lower == "программныйинтерфейс" || lower == "public"
}

fn create_diagnostic(
    range: TextRange,
    code: DiagnosticCode,
    ctx: &DiagnosticsContext,
) -> Diagnostic {
    Diagnostic {
        code,
        message: "Добавьте описание метода программного интерфейса".to_string(),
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
}
