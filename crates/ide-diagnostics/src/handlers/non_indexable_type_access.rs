use crate::define_metadata;
use crate::metadata::*;
use crate::{BodyContext, Diagnostic, DiagnosticCode};
use hir::LocalRange;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::All,
    modules: &[],
    minutes_to_fix: 5,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Error, MetadataTag::Suspicious],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub fn check_body(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    let code = DiagnosticCode::NonIndexableTypeAccess;
    if ctx.is_disabled_with_metadata(code) {
        return;
    }
    let source_map = ctx.source_map();
    let locale = ctx.russian_sentence_locale();
    for access in ctx.non_indexable_accesses() {
        let Some(range) = source_map.expr_range(access.expr) else {
            continue;
        };
        let label = ctx.kernel_type_display(access.receiver_ty, locale);
        let message = format!("Тип '{label}' не поддерживает обращение по индексу");
        if let Some(diag) = crate::simple_hir_diagnostic(code, message, range, ctx) {
            acc.push(diag);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::test_utils::{check_file_diagnostics_with_config, check_hir_diagnostic};
    use crate::{DiagnosticCode, DiagnosticsConfig};

    fn non_indexable(code: &str) -> Vec<crate::Diagnostic> {
        check_hir_diagnostic(code)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::NonIndexableTypeAccess)
            .collect()
    }

    #[test]
    fn reports_indexing_on_number_string_date_and_boolean() {
        let code = r#"
Процедура Тест()
    ЧислоЗаказов = 12;
    А = ЧислоЗаказов[0];
    Стр = "привет";
    Б = Стр[0];
    ДатаЗнач = '20260101';
    В = ДатаЗнач[0];
    Флаг = Истина;
    Г = Флаг[0];
КонецПроцедуры
"#;
        let diags = non_indexable(code);
        assert_eq!(diags.len(), 4, "got: {diags:#?}");
    }

    #[test]
    fn reports_indexed_write_and_alias_and_straight_line_reassignment() {
        let code = r#"
Процедура Тест()
    ЧислоЗаказов = 12;
    ЧислоЗаказов[0] = 1;

    БазовоеЧисло = 42;
    Алиас = БазовоеЧисло;
    Х = Алиас[0];

    ПеремЗнач = Новый Массив;
    ПеремЗнач = 42;
    У = ПеремЗнач[0];

    Сумма = 1 + 2;
    З = Сумма[0];
КонецПроцедуры
"#;
        let diags = non_indexable(code);
        assert_eq!(diags.len(), 4, "got: {diags:#?}");
    }

    #[test]
    fn allows_indexable_collections_and_unknown_and_mixed_union() {
        let code = r#"
Процедура Тест(Неизвестный, Флаг)
    Коды = Новый Массив;
    Коды.Добавить(12);
    А = Коды[0];

    Карта = Новый Соответствие;
    Б = Карта["ключ"];

    Стрк = Новый Структура("Поле", 1);
    В = Стрк["Поле"];

    ТЗ = Новый ТаблицаЗначений;
    Г = ТЗ[0];

    СЗ = Новый СписокЗначений;
    Д = СЗ[0];

    Е = Неизвестный[0];

    Если Флаг Тогда
        Смешанный = Новый Массив;
    Иначе
        Смешанный = 12;
    КонецЕсли;
    Ж = Смешанный[0];

    Переназн = 12;
    Переназн = Новый Массив;
    З = Переназн[0];
КонецПроцедуры
"#;
        let diags = non_indexable(code);
        assert!(diags.is_empty(), "expected no diagnostics, got: {diags:#?}");
    }

    #[test]
    fn reports_union_of_only_non_indexable_types_and_no_cascade_on_nested() {
        let code = r#"
Процедура Тест(Флаг)
    Если Флаг Тогда
        Итог = 12;
    Иначе
        Итог = "текст";
    КонецЕсли;
    А = Итог[0];

    Число = 1;
    Б = Число[0][1];
КонецПроцедуры

Процедура БитыйСинтаксис()
    // Битый синтаксис индекса не должен падать или шуметь
    Пустой = 1;
    В = Пустой[];
КонецПроцедуры
"#;
        let diags = non_indexable(code);
        assert_eq!(diags.len(), 2, "expected 1 for union + 1 without cascade, got: {diags:#?}");
    }

    #[test]
    fn reports_indexing_on_catalog_ref() {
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
Процедура Проверить(ИмяРеквизита, Флаг)
    Ссылка = Справочники.Товары.ПустаяСсылка();
    Х = Ссылка[0];
    // Динамическое чтение реквизита ссылки по строковому имени допустимо в 1С
    Имя1 = Ссылка["Наименование"];
    Имя2 = Ссылка[ИмяРеквизита];
    // Вычисляемая конкатенация строк (ветка с числами завершается возвратом)
    Если Флаг Тогда
        НачалоИмени = "Наиме";
        Хвост = "нование";
    Иначе
        НачалоИмени = 1;
        Хвост = 2;
        Возврат;
    КонецЕсли;
    Имя3 = Ссылка[НачалоИмени + Хвост];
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
                .filter(|d| d.code == DiagnosticCode::NonIndexableTypeAccess)
                .collect();
        assert_eq!(diags.len(), 1, "only numeric index on ref should fire, got: {diags:#?}");
    }

    #[test]
    fn respects_disabled_config_and_english_syntax() {
        let code = r#"
Procedure Test()
    Count = 12;
    Value = Count[0];
EndProcedure
"#;
        assert_eq!(non_indexable(code).len(), 1);
        let mut cfg = DiagnosticsConfig::default();
        cfg.disabled.push(DiagnosticCode::NonIndexableTypeAccess);
        let diags: Vec<_> = check_file_diagnostics_with_config(code, cfg)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::NonIndexableTypeAccess)
            .collect();
        assert!(diags.is_empty());
    }

    #[test]
    fn respects_exact_type_guards_after_narrowing() {
        // 1. Multi-path function result guarded by `ТипЗнч(М) = Тип("Массив")` stays silent
        let guarded_array = r#"
Функция Данные(Знач Флаг)
    Если Флаг Тогда
        Рез = Новый Массив(1);
    Иначе
        Рез = 1;
    КонецЕсли;
    Возврат Рез;
КонецФункции

Процедура Тест()
    М = Данные(Истина);
    Если ТипЗнч(М) = Тип("Массив") Тогда
        Элемент = М[0];
    КонецЕсли;
КонецПроцедуры
"#;
        assert!(non_indexable(guarded_array).is_empty());

        // 2. Dead branch with Array + exact guard `ТипЗнч(Д) = Тип("Число")` reports Number
        let guarded_number = r#"
Процедура Тест(Флаг)
    Д = 5;
    Если Флаг Тогда
        Д = Новый Массив;
        Возврат;
    КонецЕсли;
    Если ТипЗнч(Д) = Тип("Число") Тогда
        Р = Д[0];
    КонецЕсли;
КонецПроцедуры
"#;
        assert_eq!(non_indexable(guarded_number).len(), 1);

        // 3. Multiple indexed reads under `ТипЗнч(М) = Тип("Массив")` stay silent
        let repeated_guarded = r#"
Функция Получить()
    Возврат 1;
КонецФункции

Процедура Тест()
    М = Получить();
    Если ТипЗнч(М) = Тип("Массив") Тогда
        А = М[0];
        Б = М[1];
        В = М[2];
    КонецЕсли;
КонецПроцедуры
"#;
        assert!(non_indexable(repeated_guarded).is_empty());

        // 4. Module `Перем` (including by-ref alias write) stays silent
        assert!(non_indexable("Перем М;\nПроцедура Тест()\nМ = 1;\nР = М[0];\nКонецПроцедуры")
            .is_empty());
        assert!(non_indexable(
            "Перем Данные;\nПроцедура Проверить(Приемник)\nДанные = 1;\nПриемник = Новый Массив(1);\nХ = Данные[0];\nКонецПроцедуры\nПроверить(Данные);"
        )
        .is_empty());

        // 5. Mutated array element (`М[0] = Новый Массив(1); Х = М[0][0]`) stays silent
        let mutated_elem = r#"
// Возвращаемое значение:
//   Массив из Число - результат
Функция Числа()
    М = Новый Массив;
    М.Добавить(1);
    Возврат М;
КонецФункции

Процедура Тест()
    М = Числа();
    М[0] = Новый Массив(1);
    Х = М[0][0];
КонецПроцедуры
"#;
        assert!(non_indexable(mutated_elem).is_empty());
        assert!(non_indexable(
            &mutated_elem.replace("Х = М[0][0];", "Элемент = М[0]; Х = Элемент[0];")
        )
        .is_empty());

        // 6. Numeric `Для` loop counter still reports NonIndexableTypeAccess
        assert_eq!(
            non_indexable("Процедура Тест()\nДля Индекс = 1 По 3 Цикл\nХ = Индекс[0];\nКонецЦикла;\nКонецПроцедуры").len(),
            1
        );

        // 7. Inline expression guards (`И`, `?(...)`) narrow mixed unions before index check
        let inline_and_guard = r#"
Процедура Тест(Флаг)
    Если Флаг Тогда
        Д = Новый Массив;
    Иначе
        Д = 5;
    КонецЕсли;
    Р = ТипЗнч(Д) = Тип("Число") И Д[0] = 1;
КонецПроцедуры
"#;
        assert_eq!(non_indexable(inline_and_guard).len(), 1);
        let inline_ternary_guard = r#"
Процедура Тест(Флаг)
    Х = ?(Флаг, Неопределено, Новый Массив(1));
    Р = ?(Х = Неопределено, Х[0], 0);
КонецПроцедуры
"#;
        assert_eq!(non_indexable(inline_ternary_guard).len(), 1);

        // 8. By-ref mutation inside guarded ternary branch cancels the outer guard
        let ternary_rebind = r#"
Функция Сменить(Арг)
    Арг = Новый Массив(1);
    Возврат Истина;
КонецФункции

Процедура Тест()
    Х = 1;
    Р = ?(ТипЗнч(Х) = Тип("Число"), ?(Сменить(Х), Х, 0), 0);
    Итог = Р[0];
КонецПроцедуры
"#;
        assert!(non_indexable(ternary_rebind).is_empty());

        // 9. Nested ternary guards on another variable preserve the outer variable's guard
        let nested_outer_guard = r#"
Процедура Тест(А, Б)
    А = 1;
    Б = Новый Массив(1);
    Р = ?(ТипЗнч(А) = Тип("Массив"), ?(Б <> Неопределено, А, 0), 0);
    Итог = Р[0];
КонецПроцедуры
Х = 0;
Тест(Х, Х);
"#;
        assert!(non_indexable(nested_outer_guard).is_empty());
        assert!(non_indexable(
            &nested_outer_guard.replace("Б <> Неопределено", r#"ТипЗнч(Б) = Тип("Массив")"#,)
        )
        .is_empty());

        // 10. Exact inline guard after an earlier by-ref write still proves the type
        let guard_after_rebind = r#"
Процедура Установить(Арг)
    Арг = 1;
КонецПроцедуры

Процедура Тест()
    Х = Новый Массив(1);
    Установить(Х);
    Р = ?(ТипЗнч(Х) = Тип("Число"), Х[0], 0);
КонецПроцедуры
"#;
        assert_eq!(non_indexable(guard_after_rebind).len(), 1);

        // 11. Deeply nested ternary guard chain remains linear and preserves the narrowed type
        let deep_rhs =
            (0..20).fold("42".to_owned(), |tail, _| format!("?(Х = Неопределено, 0, {tail})"));
        assert_eq!(
            non_indexable(&format!(
                "Процедура Тест(Х)\nР = {deep_rhs};\nИтог = Р[0];\nКонецПроцедуры"
            ))
            .len(),
            1
        );

        // 12. Pure constructor in inner ternary condition preserves the outer guard
        assert!(non_indexable(
            &nested_outer_guard.replace("Б <> Неопределено", "Новый Массив(1) <> Неопределено",)
        )
        .is_empty());

        // 13. By-ref alias write inside guarded ternary branch cancels the outer guard
        let aliased_rebind = r#"
Процедура Установить(П)
    П = 1;
КонецПроцедуры

Функция Сменить(П)
    П = Новый Массив(1);
    Возврат Истина;
КонецФункции

Процедура Тест(А, Б)
    Установить(А);
    Р = ?(ТипЗнч(А) = Тип("Число"), ?(Сменить(Б), А[0], 0), 0);
КонецПроцедуры

Х = 0;
Тест(Х, Х);
"#;
        assert!(non_indexable(aliased_rebind).is_empty());
        assert!(non_indexable(&aliased_rebind.replace(
            r#"Р = ?(ТипЗнч(А) = Тип("Число"), ?(Сменить(Б), А[0], 0), 0);"#,
            r#"Если ТипЗнч(А) = Тип("Число") Тогда Р = ?(Сменить(Б), А[0], 0); КонецЕсли;"#,
        ))
        .is_empty());
        assert!(non_indexable(&aliased_rebind.replace(
            r#"Р = ?(ТипЗнч(А) = Тип("Число"), ?(Сменить(Б), А[0], 0), 0);"#,
            r#"Если ТипЗнч(А) = Тип("Число") Тогда Р = ?(Сменить(Б), А, 0); Итог = Р[0]; КонецЕсли;"#,
        ))
        .is_empty());

        // 14. Exact `Если` guard after an earlier by-ref write still proves the type
        let if_guard_after_rebind = r#"
Процедура Установить(Арг)
    Арг = 1;
КонецПроцедуры

Процедура Тест()
    Х = Новый Массив(1);
    Установить(Х);
    Если ТипЗнч(Х) = Тип("Число") Тогда
        Р = Х[0];
    КонецЕсли;
КонецПроцедуры
"#;
        assert_eq!(non_indexable(if_guard_after_rebind).len(), 1);

        // 15. Repeated by-value calls in ternary conditions do not re-scan collection history
        let rows = (0..16).map(|i| format!("Р{i} = ?(Есть(М), М[{i}], 0);\n")).collect::<String>();
        assert!(non_indexable(&format!(
            "Функция Есть(Знач Арг)\nВозврат Арг.Количество() > 0;\nКонецФункции\nПроцедура Тест()\nМ = Новый Массив(16);\n{rows}КонецПроцедуры"
        ))
        .is_empty());
    }
}
