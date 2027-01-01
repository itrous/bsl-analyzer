use crate::define_metadata;
use crate::metadata::*;
use crate::AnalysisContext;
use crate::{Diagnostic, DiagnosticCode};
use hir::{LocalRange, TypeId};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::All,
    modules: &[],
    minutes_to_fix: 5,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Error, MetadataTag::Standard],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub fn from_hir(
    actual: TypeId,
    is_english: bool,
    range: LocalRange,
    ctx: &AnalysisContext,
) -> Option<Diagnostic<LocalRange>> {
    let actual_label = ctx.kernel_type_display(actual, ctx.russian_sentence_locale());
    let (used, recommended) =
        if is_english { ("Type()", "TypeOf()") } else { ("Тип()", "ТипЗнч()") };
    let message = format!(
        "Используйте '{recommended}' вместо '{used}' для получения типа значения (передан аргумент типа '{actual_label}' вместо строкового имени типа)"
    );
    crate::simple_hir_diagnostic(DiagnosticCode::WrongTypeFunctionUsage, message, range, ctx)
}

#[cfg(test)]
mod tests {
    use crate::test_utils::{check_file_diagnostics_with_config, check_hir_diagnostic};
    use crate::{DiagnosticCode, DiagnosticsConfig};

    fn wrong_type_diags(code: &str) -> Vec<crate::Diagnostic> {
        check_hir_diagnostic(code)
            .into_iter()
            .filter(|d| {
                matches!(
                    d.code,
                    DiagnosticCode::WrongTypeFunctionUsage | DiagnosticCode::TypeMismatch
                )
            })
            .collect()
    }

    #[test]
    fn reports_non_string_argument_and_deduplicates_type_mismatch() {
        let code = r#"
Процедура Тест()
    Значение = 123;
    Т1 = Тип(Значение);
    Стрк = Новый Структура;
    Т2 = Тип(Стрк);
    Т3 = Тип("Строка");
    ИмяТипа = "Число";
    Т4 = Тип(ИмяТипа);
КонецПроцедуры
"#;
        let diags = wrong_type_diags(code);
        assert_eq!(diags.len(), 2, "got: {diags:#?}");
        assert!(diags.iter().all(|d| d.code == DiagnosticCode::WrongTypeFunctionUsage));
        assert!(diags[0].message.contains("ТипЗнч()"));
    }

    #[test]
    fn supports_english_and_ignores_shadowed_or_unknown_or_narrowed_string() {
        let code = r#"
Procedure Test(UnknownVal, MaybeStr)
    Num = 5;
    T1 = Type(Num);
    T2 = Type("Number");
    T3 = Type(UnknownVal);
    If TypeOf(MaybeStr) = Type("String") Then
        T4 = Type(MaybeStr);
    EndIf;
EndProcedure
"#;
        let diags = wrong_type_diags(code);
        assert_eq!(diags.len(), 1, "got: {diags:#?}");
        assert_eq!(diags[0].code, DiagnosticCode::WrongTypeFunctionUsage);
        assert!(diags[0].message.contains("TypeOf()"));

        let shadowed = r#"
Функция Тип(Значение)
    Возврат Значение;
КонецФункции

Процедура Тест()
    Х = Тип(123);
КонецПроцедуры
"#;
        assert!(wrong_type_diags(shadowed).is_empty());
    }

    #[test]
    fn respects_disabled_config_and_silent_on_union_overlapping_string() {
        let code = r#"
Процедура Тест(Флаг)
    Значение = 123;
    Т1 = Тип(Значение);

    Если Флаг Тогда
        МожетСтрока = "Число";
    Иначе
        МожетСтрока = 123;
    КонецЕсли;
    Т2 = Тип(МожетСтрока);
КонецПроцедуры
"#;
        let diags = wrong_type_diags(code);
        assert_eq!(diags.len(), 1, "only guaranteed non-string should fire, got: {diags:#?}");
        assert_eq!(diags[0].code, DiagnosticCode::WrongTypeFunctionUsage);

        let mut cfg = DiagnosticsConfig::default();
        cfg.disabled.push(DiagnosticCode::WrongTypeFunctionUsage);
        let disabled_diags: Vec<_> = check_file_diagnostics_with_config(code, cfg)
            .into_iter()
            .filter(|d| {
                matches!(
                    d.code,
                    DiagnosticCode::WrongTypeFunctionUsage | DiagnosticCode::TypeMismatch
                )
            })
            .collect();
        assert!(disabled_diags.is_empty(), "got: {disabled_diags:#?}");
    }

    #[test]
    fn reports_catalog_ref_passed_to_type_function() {
        let xml_cfg = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.18">
  <Configuration uuid="00000000-0000-0000-0000-000000000001">
    <Properties><Name>Test</Name></Properties>
    <ChildObjects>
      <Catalog>Товары</Catalog>
      <CommonModule>Тест</CommonModule>
    </ChildObjects>
  </Configuration>
</MetaDataObject>"#;
        let catalog_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.18">
  <Catalog uuid="00000000-0000-0000-0000-000000000010">
    <Properties><Name>Товары</Name></Properties>
  </Catalog>
</MetaDataObject>"#;
        let mod_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.18">
  <CommonModule uuid="00000000-0000-0000-0000-000000000020">
    <Properties>
      <Name>Тест</Name>
      <Global>false</Global>
      <ClientManagedApplication>false</ClientManagedApplication>
      <ClientOrdinaryApplication>false</ClientOrdinaryApplication>
      <Server>true</Server>
      <ExternalConnection>false</ExternalConnection>
      <ServerCall>false</ServerCall>
      <Privileged>false</Privileged>
      <ReturnValuesReuse>DontUse</ReturnValuesReuse>
    </Properties>
  </CommonModule>
</MetaDataObject>"#;
        let code = r#"
Процедура Проверить()
    Ссылка = Справочники.Товары.ПустаяСсылка();
    Т = Тип(Ссылка);
КонецПроцедуры
"#;
        let fixtures = [
            ("Configuration.xml", xml_cfg),
            ("Catalogs/Товары.xml", catalog_xml),
            ("CommonModules/Тест.xml", mod_xml),
            ("CommonModules/Тест/Ext/Module.bsl", code),
        ];
        let diags: Vec<_> =
            crate::test_utils::check_config_files(&fixtures, "CommonModules/Тест/Ext/Module.bsl")
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::WrongTypeFunctionUsage)
                .collect();
        assert_eq!(diags.len(), 1, "got: {diags:#?}");
    }

    #[test]
    fn silent_when_early_return_branch_leaves_only_computed_string_or_open_user_result() {
        let early_return = r#"
Процедура Тест(Флаг)
    Если Флаг Тогда
        Имя = "Чис" + "ло";
    Иначе
        Имя = 42;
        Возврат;
    КонецЕсли;
    Т = Тип(Имя);
КонецПроцедуры
"#;
        assert!(wrong_type_diags(early_return).is_empty(), "computed string reaches Тип(Имя)");

        let open_result = r#"
Функция ВыборЗначения(Флаг, Вход)
    Если Флаг Тогда
        Возврат 1;
    КонецЕсли;
    Возврат Вход;
КонецФункции

Процедура Тест()
    Т = Тип(ВыборЗначения(Ложь, "Число"));
    Копия = ВыборЗначения(Ложь, "Число");
    Т2 = Тип(Копия);
КонецПроцедуры
"#;
        assert!(
            wrong_type_diags(open_result).is_empty(),
            "open user result may return String at runtime"
        );

        // Polymorphic `+` where only string branch reaches `Тип(...)`
        let computed_concat = r#"
Процедура Тест(Флаг)
    Если Флаг Тогда
        НачалоИмени = "Чис";
        Хвост = "ло";
    Иначе
        НачалоИмени = 1;
        Хвост = 2;
        Возврат;
    КонецЕсли;
    Т = Тип(НачалоИмени + Хвост);
КонецПроцедуры
"#;
        assert!(
            wrong_type_diags(computed_concat).is_empty(),
            "computed string concatenation reaches Тип(...)"
        );

        // First-argument-typed builtin (`Макс`/`Мин`) propagating open user result
        let max_open = r#"
Функция ВыборЗначения(Флаг, Вход)
    Если Флаг Тогда
        Возврат 1;
    КонецЕсли;
    Возврат Вход;
КонецФункции

Процедура Тест()
    Имя = ВыборЗначения(Ложь, "Число");
    Т = Тип(Макс(Имя, Имя));
КонецПроцедуры
"#;
        assert!(wrong_type_diags(max_open).is_empty(), "Max of open result stays silent");

        // `type_narrowing = false` still proves unambiguous local variables
        {
            let (mut db, id) = crate::test_utils::create_test_db(
                "Процедура Тест()\nЧислоЗаказов = 42;\nТ = Тип(ЧислоЗаказов);\nТ2 = Тип(42);\nКонецПроцедуры",
            );
            db.set_type_narrowing_enabled(false);
            let diags = crate::file_diagnostics(&db, id, &DiagnosticsConfig::default());
            assert_eq!(
                diags.iter().filter(|d| d.code == DiagnosticCode::WrongTypeFunctionUsage).count(),
                2,
                "got: {diags:#?}"
            );
        }
    }

    #[test]
    fn respects_extension_weaving_proceed_with_call_and_effective_narrowing() {
        // 1. Base shadows `СтрДлина` to return String -> weaving narrowing must keep String
        let mut f1 = test_fixture::CfeFixtureBuilder::new("");
        f1.add_base_module(
            "Caller",
            "Процедура Test() Экспорт\nКонецПроцедуры\nФункция СтрДлина(Знач Арг)\nВозврат \"Число\";\nКонецФункции",
        )
        .add_extension("Own", "");
        let d1 = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            "&После(\"Test\")\nПроцедура Changed()\nИмя = СтрДлина(\"x\");\nТ = Тип(Имя);\nКонецПроцедуры",
            f1.build(),
            &[],
            DiagnosticsConfig::default(),
            |_| {},
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        );
        assert!(
            !d1.iter().any(|d| d.code == DiagnosticCode::WrongTypeFunctionUsage),
            "weaving narrowing must not overwrite base return with standalone builtin: {d1:#?}"
        );

        // 2. `&Вместо` calling `ПродолжитьВызов` whose base method has `open_result = true`
        let mut f2 = test_fixture::CfeFixtureBuilder::new("");
        f2.add_base_module(
            "Caller",
            "Функция Test(Флаг, Вход) Экспорт\nЕсли Флаг Тогда\nВозврат 1;\nКонецЕсли;\nВозврат Вход;\nКонецФункции",
        )
        .add_extension("Own", "");
        let d2 = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            "&Вместо(\"Test\")\nФункция Changed(Флаг, Вход)\nВозврат Тип(ПродолжитьВызов(Ложь, \"Число\"));\nКонецФункции",
            f2.build(),
            &[],
            DiagnosticsConfig::default(),
            |_| {},
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        );
        assert!(
            !d2.iter().any(|d| d.code == DiagnosticCode::WrongTypeFunctionUsage),
            "ProceedWithCall open_result must silence WrongTypeFunctionUsage: {d2:#?}"
        );

        // 3. `&ИзменениеИКонтроль` `#Вставка` keeps narrowing active (`<> Неопределено`)
        let mut f3 = test_fixture::CfeFixtureBuilder::new("");
        f3.add_base_module(
            "Caller",
            "Функция Найти(Флаг) Экспорт\nЕсли Флаг Тогда\nВозврат 1;\nКонецЕсли;\nВозврат Неопределено;\nКонецФункции\nПроцедура Test() Экспорт\nКонецПроцедуры",
        )
        .add_extension("Own", "");
        let d3 = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            "&ИзменениеИКонтроль(\"Test\")\nПроцедура Расш_Test()\n#Вставка\nИндекс = Найти(Истина);\nЕсли Индекс <> Неопределено Тогда\nС = Лев(\"abc\", Индекс);\nКонецЕсли;\n#КонецВставки\nКонецПроцедуры",
            f3.build(),
            &[],
            DiagnosticsConfig::all_enabled(),
            |_| {},
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        );
        assert!(
            !d3.iter().any(|d| matches!(
                d.code,
                DiagnosticCode::PossiblyUndefinedValue
                    | DiagnosticCode::TypeMismatch
                    | DiagnosticCode::TypeMismatchByDocComment
            )),
            "effective pass must keep narrowing active inside #Вставка: {d3:#?}"
        );

        // 4. File-level `infer_weaving` passes `proceed_base` so indexing `ПродолжитьВызов` of open base stays silent
        let mut f4 = test_fixture::CfeFixtureBuilder::new("");
        f4.add_base_module(
            "Caller",
            "Функция Test(Флаг, Вход) Экспорт\nЕсли Флаг Тогда\nВозврат 1;\nКонецЕсли;\nВозврат Вход;\nКонецФункции",
        )
        .add_extension("Own", "");
        let d4 = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            "&Вместо(\"Test\")\nФункция Changed(Флаг, Вход)\nМ = ПродолжитьВызов(Ложь, Новый Массив);\nМ.Добавить(1);\nВозврат М[0];\nКонецФункции",
            f4.build(),
            &[],
            DiagnosticsConfig::default(),
            |_| {},
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        );
        assert!(
            !d4.iter().any(|d| d.code == DiagnosticCode::NonIndexableTypeAccess),
            "file-level weaving must preserve ProceedWithCall open_result: {d4:#?}"
        );

        // 5. `&ИзменениеИКонтроль` `#Вставка` invalidates base-module `Перем` across calls
        let mut f5 = test_fixture::CfeFixtureBuilder::new("");
        f5.add_base_module(
            "Caller",
            "Перем ИмяТипа;\nПроцедура Проверить() Экспорт\nКонецПроцедуры\nПроцедура ЗаполнитьИмя()\nИмяТипа = \"Число\";\nКонецПроцедуры",
        )
        .add_extension("Own", "");
        let d5 = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            "&ИзменениеИКонтроль(\"Проверить\")\nПроцедура Расш_Проверить()\n#Вставка\nИмяТипа = 1;\nЗаполнитьИмя();\nТ = Тип(ИмяТипа);\n#КонецВставки\nКонецПроцедуры",
            f5.build(),
            &[],
            DiagnosticsConfig::default(),
            |_| {},
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        );
        assert!(
            !d5.iter().any(|d| d.code == DiagnosticCode::WrongTypeFunctionUsage),
            "effective narrowing must invalidate base module Перем across calls: {d5:#?}"
        );
    }

    #[test]
    fn sound_operator_ternary_opaque_and_torn_header_cases() {
        // 1. Add with string rhs & arithmetic with non-numeric operand stay silent
        assert!(
            wrong_type_diags("Процедура Тест()\nТ = Тип(1 + \"2\");\nКонецПроцедуры").is_empty()
        );
        assert!(
            wrong_type_diags("Процедура Тест()\nТ = Тип(\"abc\" * 2);\nКонецПроцедуры").is_empty()
        );

        // 2. Ternary with unknown branch stays silent (`union` must not absorb Unknown)
        assert!(wrong_type_diags(
            "Процедура Тест(Флаг, Знач Вход)\nТ = Тип(?(Флаг, Вход, 1));\nКонецПроцедуры"
        )
        .is_empty());

        // 3. Intermediate computed RHS behind dead branch stays silent (never trust Opaque)
        let intermediate = r#"
Процедура Тест(Флаг)
    Если Флаг Тогда
        А = "Чи"; Б = "с";
    Иначе
        А = 1; Б = 2; Возврат;
    КонецЕсли;
    Имя = А + Б;
    Т1 = Тип(Имя);
    Т2 = Тип(Имя + "ло");
КонецПроцедуры
"#;
        assert!(wrong_type_diags(intermediate).is_empty());

        // 4. Date minus seconds yields Date, not Number
        let date_sub =
            wrong_type_diags("Процедура Тест()\nТ = Тип('20260102' - 86400);\nКонецПроцедуры");
        assert_eq!(date_sub.len(), 1);
        assert!(date_sub[0].message.contains("Дата"), "got: {}", date_sub[0].message);

        // 5. Comparison over open user call still has fixed Boolean result
        let open_cmp = r#"
Функция ВыборЗначения(Флаг, Вход)
    Если Флаг Тогда
        Возврат 1;
    КонецЕсли;
    Возврат Вход;
КонецФункции

Процедура Тест()
    Т = Тип(ВыборЗначения(Истина, 0) = 1);
КонецПроцедуры
"#;
        assert_eq!(wrong_type_diags(open_cmp).len(), 1);

        // 6. Torn preprocessor header `Функция Тип(А)` blocks platform `Тип(...)` proof
        let torn_src = r#"
#Если ВнешнееСоединение Тогда
Функция ДругойТест(А)
#Иначе
Функция Тип(А)
#КонецЕсли
    Возврат А;
КонецФункции

Процедура Проба(Флаг)
    Ответ = Тип(?(Флаг, 1, Ложь));
КонецПроцедуры
"#;
        let diags = crate::test_utils::check_cfe_at_with_db(
            "Ext/ManagedApplicationModule.bsl",
            torn_src,
            test_fixture::CfeFixtureBuilder::new("").build(),
            &[],
            DiagnosticsConfig::default(),
            |_| {},
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        );
        assert!(
            !diags.iter().any(|d| d.code == DiagnosticCode::WrongTypeFunctionUsage),
            "torn header must silence WrongTypeFunctionUsage: {diags:#?}"
        );

        // 7. `complement_of` after `<> Неопределено` on computed RHS behind dead branch must not fire
        let opaque_after_guard = r#"
Процедура Тест(Флаг, Сброс)
    Если Флаг Тогда
        А = "Чис"; Б = "ло";
    Иначе
        А = 1; Б = 2; Возврат;
    КонецЕсли;
    Имя = А + Б;
    Если Сброс Тогда
        Имя = Неопределено;
    КонецЕсли;
    Если Имя <> Неопределено Тогда
        Т = Тип(Имя);
    КонецЕсли;
КонецПроцедуры
"#;
        assert!(wrong_type_diags(opaque_after_guard).is_empty());
        assert!(wrong_type_diags(&format!("Перем Имя;\n{opaque_after_guard}")).is_empty());

        // 7b. Multi-branch loop concatenations converge in linear time (both narrowing on & off)
        let mut loop_concat =
            String::from("Процедура Тест(Части)\nИмя = \"\";\nДля Каждого Код Из Части Цикл\n");
        for i in 1..=12 {
            loop_concat
                .push_str(&format!("Если Код = {i} Тогда Имя = Имя + \"{i}\"; КонецЕсли;\n"));
        }
        loop_concat.push_str("КонецЦикла;\nТ = Тип(Имя);\nКонецПроцедуры");
        assert!(wrong_type_diags(&loop_concat).is_empty());
        {
            let (mut db, id) = crate::test_utils::create_test_db(&loop_concat);
            db.set_type_narrowing_enabled(false);
            let diags = crate::file_diagnostics(&db, id, &DiagnosticsConfig::default());
            assert!(!diags.iter().any(|d| d.code == DiagnosticCode::WrongTypeFunctionUsage));
        }

        // 7c. Unknown `+` result with closed operands preserves `open_result`
        let unknown_add_return = r#"
Функция Часть(Знач Код)
    Если Код = 0 Тогда Возврат Неопределено; КонецЕсли;
    Если Код = 1 Тогда Возврат "Чис"; КонецЕсли;
    Возврат "ло";
КонецФункции

Функция Имя(Знач Флаг)
    Если Флаг Тогда Возврат 1; КонецЕсли;
    Возврат Часть(1) + Часть(2);
КонецФункции

Процедура Тест()
    Т = Тип(Имя(Ложь));
КонецПроцедуры
"#;
        assert!(wrong_type_diags(unknown_add_return).is_empty());

        // 7d. Guarded ternary RHS narrows `Х` inside true branch (`?(ТипЗнч(Х)=Тип("Строка"), Х, Неопределено)`)
        let guarded_ternary = r#"
Функция Данные(Знач Флаг)
    Если Флаг Тогда Рез = "Число"; Иначе Рез = 1; КонецЕсли;
    Возврат Рез;
КонецФункции

Процедура Тест()
    Х = Данные(Истина);
    Имя = ?(ТипЗнч(Х) = Тип("Строка"), Х, Неопределено);
    Если Имя <> Неопределено Тогда
        Т = Тип(Имя);
    КонецЕсли;
КонецПроцедуры
"#;
        assert!(wrong_type_diags(guarded_ternary).is_empty());

        // 7e. User-shadowed `Макс` returning Number reports both direct and variable calls
        let shadowed_max = r#"
Функция Макс(Знач Текст)
    Возврат 1;
КонецФункции

Процедура Тест()
    Р = Макс("Число");
    Т1 = Тип(Р);
    Т2 = Тип(Макс("Число"));
КонецПроцедуры
"#;
        assert_eq!(wrong_type_diags(shadowed_max).len(), 2);

        // 7f. Recursive numeric `+` does not pin transient Unknown as `open_result`
        let recursive_add = r#"
Функция Глубина(Знач Н)
    Если Н <= 0 Тогда Возврат 0; КонецЕсли;
    Возврат Глубина(Н - 1) + 1;
КонецФункции

Процедура Тест()
    Т = Тип(Глубина(2));
КонецПроцедуры
"#;
        assert_eq!(wrong_type_diags(recursive_add).len(), 1);

        // 8. Open `+` inside `Макс` stays silent; `Макс(1, Вход)` proves first-arg Number
        let max_open_add = r#"
Функция ВыбратьЧасть(Флаг, Знач Вход)
    Если Флаг Тогда
        Возврат 1;
    КонецЕсли;
    Возврат Вход;
КонецФункции

Процедура Тест()
    Т = Тип(Макс(ВыбратьЧасть(Ложь, "Чис") + ВыбратьЧасть(Ложь, "ло"), ВыбратьЧасть(Ложь, "Чис") + ВыбратьЧасть(Ложь, "ло")));
КонецПроцедуры
"#;
        assert!(wrong_type_diags(max_open_add).is_empty());
        assert_eq!(
            wrong_type_diags("Процедура Тест(Знач Вход)\nТ = Тип(Макс(1, Вход));\nКонецПроцедуры")
                .len(),
            1
        );

        // 9. Date arithmetic is consistent between direct expression and local variable
        let date_local = wrong_type_diags(
            "Процедура Тест()\nХ = '20260102' - 86400;\nТ = Тип(Х);\nКонецПроцедуры",
        );
        assert_eq!(date_local.len(), 1);
        assert!(date_local[0].message.contains("Дата"), "got: {}", date_local[0].message);

        // 10. Contradictory `#Если Сервер И Не Сервер` `Функция Тип` must not shadow platform guard
        let dead_type_shadow = r#"
#Если Сервер И Не Сервер Тогда
Функция Тип(Знач Имя)
    Возврат Имя;
КонецФункции
#КонецЕсли
Процедура Тест(Условие)
    Позиция = Неопределено;
    Если Условие Тогда
        Позиция = 5;
    КонецЕсли;
    Если ТипЗнч(Позиция) = Тип("Число") Тогда
        Результат = Лев("abc", Позиция);
    КонецЕсли;
КонецПроцедуры
"#;
        let dead_shadow_diags = crate::test_utils::check_file_diagnostics_with_config(
            dead_type_shadow,
            DiagnosticsConfig::all_enabled(),
        );
        assert!(
            !dead_shadow_diags.iter().any(|d| d.code == DiagnosticCode::PossiblyUndefinedValue),
            "contradictory preproc method must not shadow platform Тип guard: {dead_shadow_diags:#?}"
        );

        // 11. Torn `Тип` in base module suppresses guard narrowing in weaving extension
        let mut f_torn_base = test_fixture::CfeFixtureBuilder::new("");
        f_torn_base
            .add_base_module(
                "Caller",
                "#Если ВнешнееСоединение Тогда\nФункция Другая(Знач А)\n#Иначе\nФункция Тип(Знач А)\n#КонецЕсли\nВозврат ТипЗнч(Новый Массив);\nКонецФункции\nПроцедура Test() Экспорт\nКонецПроцедуры",
            )
            .add_extension("Own", "");
        let d_torn_base = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            "&После(\"Test\")\nПроцедура Changed()\nМ = Новый Массив(1);\nЕсли ТипЗнч(М) = Тип(\"Число\") Тогда\nР = М[0];\nКонецЕсли;\nКонецПроцедуры",
            f_torn_base.build(),
            &[],
            DiagnosticsConfig::default(),
            |_| {},
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        );
        assert!(
            !d_torn_base.iter().any(|d| d.code == DiagnosticCode::NonIndexableTypeAccess),
            "torn base Тип must suppress guard narrowing in extension: {d_torn_base:#?}"
        );
    }
}
