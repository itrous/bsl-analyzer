//! Detects managed form commands whose handler modifies data of the form's main
//! attribute (e.g. `Объект.*`) while the command's `ModifiesSavedData` / `ModifiesData`
//! flag is disabled in `Form.xml` / `Form.form`.

use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::Bsl,
    modules: &[bsl_metadata::ModuleType::FormModule],
    minutes_to_fix: 5,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Badpractice],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let code = DiagnosticCode::FormCommandModifiesData;
    if ctx.is_disabled_with_metadata(code) {
        return Vec::new();
    }

    let writes = ctx.form_command_main_attr_writes();
    if writes.is_empty() {
        return Vec::new();
    }

    let line_index = ctx.line_index();
    writes
        .into_iter()
        .map(|write| {
            let write_line = line_index.line_col(write.write_range.start()).line + 1;
            let cmd_label = if write.command_name.is_empty() {
                write.action_name.as_str()
            } else {
                write.command_name.as_str()
            };
            let message = format!(
                "Команда формы «{cmd_label}» изменяет данные основного реквизита «{}» (строка {write_line}), но свойство «Изменяет сохраняемые данные» выключено",
                write.main_attr_name
            );
            Diagnostic {
                code,
                message,
                severity: ctx.severity(code),
                range: write.handler_name_range,
                tags: ctx.tags(code),
                fixes: vec![],
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use crate::test_utils::{check_form_with_form_xml, format_diags};
    use crate::DiagnosticCode;
    use expect_test::expect;

    fn run(xml: &str, code: &str) -> Vec<crate::Diagnostic> {
        check_form_with_form_xml(code, xml)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::FormCommandModifiesData)
            .collect()
    }

    const BASE_ATTRS: &str = r#"
    <Attributes>
        <Attribute name="Объект" id="1">
            <Type><v8:Type>cfg:DocumentObject.Заказ</v8:Type></Type>
            <MainAttribute>true</MainAttribute>
        </Attribute>
    </Attributes>"#;

    #[test]
    fn direct_write_to_main_attribute_with_flag_off_is_reported() {
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">{BASE_ATTRS}
    <Commands>
        <Command name="ЗаполнитьПометку" id="1">
            <Action>ЗаполнитьПометку</Action>
        </Command>
    </Commands>
</Form>"#
        );
        let code = r#"&НаКлиенте
Процедура ЗаполнитьПометку(Команда)
    Объект.Комментарий = "Проверено";
КонецПроцедуры"#;
        let diags = run(&xml, code);
        expect![[r#"
            FormCommandModifiesData @ 2:11..2:27
              message: Команда формы «ЗаполнитьПометку» изменяет данные основного реквизита «Объект» (строка 3), но свойство «Изменяет сохраняемые данные» выключено
              severity: Warning"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn flag_enabled_is_clean() {
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">{BASE_ATTRS}
    <Commands>
        <Command name="ЗаполнитьПометку" id="1">
            <Action>ЗаполнитьПометку</Action>
            <ModifiesSavedData>true</ModifiesSavedData>
        </Command>
    </Commands>
</Form>"#
        );
        let code = r#"&НаКлиенте
Процедура ЗаполнитьПометку(Команда)
    Объект.Комментарий = "Проверено";
КонецПроцедуры"#;
        assert!(run(&xml, code).is_empty());
    }

    #[test]
    fn ui_property_and_local_var_writes_are_clean() {
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">{BASE_ATTRS}
    <Commands>
        <Command name="ОбновитьЗаголовок" id="1">
            <Action>ОбновитьЗаголовок</Action>
        </Command>
    </Commands>
</Form>"#
        );
        let code = r#"&НаКлиенте
Процедура ОбновитьЗаголовок(Команда)
    Элементы.Текст.Заголовок = Объект.Комментарий;
    Временный = Новый Массив;
    Временный.Добавить(1);
КонецПроцедуры"#;
        assert!(run(&xml, code).is_empty());
    }

    #[test]
    fn helper_call_alias_and_shared_handler_are_detected() {
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">{BASE_ATTRS}
    <Commands>
        <Command name="Команда1" id="1"><Action>Обработать</Action></Command>
        <Command name="Команда2" id="2"><Action>Обработать</Action></Command>
        <Command name="Команда3" id="3"><Action>Обработать</Action><ModifiesSavedData>true</ModifiesSavedData></Command>
    </Commands>
</Form>"#
        );
        let code = r#"&НаКлиенте
Процедура Обработать(Команда)
    ИзменитьНаСервере();
КонецПроцедуры

&НаСервере
Процедура ИзменитьНаСервере()
    Строки = Объект.Товары;
    Строки.Добавить();
КонецПроцедуры"#;
        let diags = run(&xml, code);
        assert_eq!(diags.len(), 2, "{diags:?}");
        assert!(diags[0].message.contains("Команда1"));
        assert!(diags[1].message.contains("Команда2"));
    }

    #[test]
    fn mutating_call_inside_assignment_rhs_is_detected() {
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">{BASE_ATTRS}
    <Commands>
        <Command name="ДобавитьСтроку" id="1"><Action>ДобавитьСтроку</Action></Command>
    </Commands>
</Form>"#
        );
        let code = r#"&НаКлиенте
Процедура ДобавитьСтроку(Команда)
    НоваяСтрока = Объект.Товары.Добавить();
КонецПроцедуры"#;
        let diags = run(&xml, code);
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(diags[0].message.contains("строка 3"), "{diags:?}");
    }

    #[test]
    fn branch_kill_for_loop_shadow_and_no_context_helper_do_not_false_positive() {
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">{BASE_ATTRS}
    <Commands>
        <Command name="ТестУбийствоАлиаса" id="1"><Action>ТестУбийствоАлиаса</Action></Command>
        <Command name="ТестЦикл" id="2"><Action>ТестЦикл</Action></Command>
        <Command name="ТестБезКонтекста" id="3"><Action>ТестБезКонтекста</Action></Command>
    </Commands>
</Form>"#
        );
        let code = r#"&НаКлиенте
Процедура ТестУбийствоАлиаса(Команда)
    Строки = Объект.Товары;
    Если Истина Тогда
        Строки = Новый Массив;
    Иначе
        Строки = Новый Массив;
    КонецЕсли;
    Строки.Добавить(1);
КонецПроцедуры

&НаКлиенте
Процедура ТестЦикл(Команда)
    ЛокальныйСписок = Новый Массив;
    Для Каждого Объект Из ЛокальныйСписок Цикл
        Объект.Комментарий = "Локально";
    КонецЦикла;
КонецПроцедуры

&НаКлиенте
Процедура ТестБезКонтекста(Команда)
    ХелперБезКонтекста();
КонецПроцедуры

&НаСервереБезКонтекста
Процедура ХелперБезКонтекста()
    Объект = Новый Структура("Комментарий");
    Объект.Комментарий = "Локально";
КонецПроцедуры"#;
        assert!(run(&xml, code).is_empty(), "{:?}", run(&xml, code));
    }

    #[test]
    fn shadowed_local_object_parameter_is_not_reported() {
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">{BASE_ATTRS}
    <Commands>
        <Command name="Тест" id="1"><Action>Тест</Action></Command>
    </Commands>
</Form>"#
        );
        let code = r#"&НаКлиенте
Процедура Тест(Команда)
    Перем Объект;
    Объект = Новый Структура("Комментарий");
    Объект.Комментарий = "Локально";
КонецПроцедуры"#;
        assert!(run(&xml, code).is_empty());
    }

    #[test]
    fn dynamic_list_settings_modification_is_not_saved_data() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:cfg="http://v8.1c.ru/8.1/data/enterprise/current-config" version="2.20">
    <Attributes>
        <Attribute name="Список" id="1">
            <Type><v8:Type>cfg:DynamicList</v8:Type></Type>
            <MainAttribute>true</MainAttribute>
        </Attribute>
    </Attributes>
    <Commands>
        <Command name="Сброс" id="1">
            <Action>Сброс</Action>
            <ModifiesSavedData>false</ModifiesSavedData>
        </Command>
    </Commands>
</Form>"#;
        let code = r#"&НаКлиенте
Процедура Сброс(Команда)
    Список.Отбор.Элементы.Очистить();
КонецПроцедуры"#;
        assert!(run(xml, code).is_empty(), "{:?}", run(xml, code));
    }

    #[test]
    fn unreachable_code_after_return_and_dead_preproc_branch_are_ignored() {
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">{BASE_ATTRS}
    <Commands>
        <Command name="ПослеВозврата" id="1"><Action>ПослеВозврата</Action></Command>
        <Command name="МертваяВетка" id="2"><Action>МертваяВетка</Action></Command>
    </Commands>
</Form>"#
        );
        let code = r#"&НаКлиенте
Процедура ПослеВозврата(Команда)
    Возврат;
    Объект.Комментарий = "X";
КонецПроцедуры

&НаКлиенте
Процедура МертваяВетка(Команда)
#Если ВнешнееСоединение Тогда
    Объект.Комментарий = "X";
#КонецЕсли
КонецПроцедуры"#;
        assert!(run(&xml, code).is_empty(), "{:?}", run(&xml, code));
    }

    #[test]
    fn alias_invalidated_by_byref_call_is_not_reported() {
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">{BASE_ATTRS}
    <Commands>
        <Command name="ЗаполнитьПометку" id="1"><Action>ЗаполнитьПометку</Action></Command>
    </Commands>
</Form>"#
        );
        let code = r#"&НаКлиенте
Процедура ЗаполнитьПометку(Команда)
    Строки = Объект.Товары;
    Подготовить(Строки);
    Строки.Добавить(1);
КонецПроцедуры

&НаКлиенте
Процедура Подготовить(Данные)
    Данные = Новый Массив;
КонецПроцедуры"#;
        assert!(run(&xml, code).is_empty(), "{:?}", run(&xml, code));
    }

    #[test]
    fn preproc_second_helper_variant_method_chain_and_param_passing_are_detected() {
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">{BASE_ATTRS}
    <Commands>
        <Command name="ВариантПрепроцессора" id="1"><Action>ВариантПрепроцессора</Action></Command>
        <Command name="ЦепочкаВызовов" id="2"><Action>ЦепочкаВызовов</Action></Command>
        <Command name="ЧерезПараметр" id="3"><Action>ЧерезПараметр</Action></Command>
    </Commands>
</Form>"#
        );
        let code = r#"&НаКлиенте
Процедура ВариантПрепроцессора(Команда)
    ЗаполнитьПоле();
КонецПроцедуры

#Если ТонкийКлиент Тогда
&НаКлиенте
Процедура ЗаполнитьПоле()
КонецПроцедуры
#Иначе
&НаКлиенте
Процедура ЗаполнитьПоле()
    Объект.Комментарий = "X";
КонецПроцедуры
#КонецЕсли

&НаКлиенте
Процедура ЦепочкаВызовов(Команда)
    Объект.Товары.Получить(0).Комментарий = "x";
КонецПроцедуры

&НаКлиенте
Процедура ЧерезПараметр(Команда)
    Изменить(Объект);
КонецПроцедуры

&НаКлиенте
Процедура Изменить(Данные)
    ИзменитьГлубже(Данные);
КонецПроцедуры

&НаКлиенте
Процедура ИзменитьГлубже(ОбъектДанных)
    ОбъектДанных.Комментарий = "x";
КонецПроцедуры"#;
        let diags = run(&xml, code);
        assert_eq!(diags.len(), 3, "{diags:?}");
    }

    #[test]
    fn dead_preproc_alias_same_expr_byref_find_rows_and_diamond_recursion() {
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">{BASE_ATTRS}
    <Commands>
        <Command name="МертвыйАлиас" id="1"><Action>МертвыйАлиас</Action></Command>
        <Command name="ПодменаВВыражении" id="2"><Action>ПодменаВВыражении</Action></Command>
        <Command name="ОчисткаВыборки" id="3"><Action>ОчисткаВыборки</Action></Command>
        <Command name="ЗаписьВСтрокуВыборки" id="4"><Action>ЗаписьВСтрокуВыборки</Action></Command>
        <Command name="РомбРекурсия" id="5"><Action>РомбРекурсия</Action></Command>
    </Commands>
</Form>"#
        );

        let mut code = String::from(
            r#"&НаКлиенте
Процедура МертвыйАлиас(Команда)
    Строки = Новый Массив;
#Если ВнешнееСоединение Тогда
    Строки = Объект.Товары;
#КонецЕсли
    Строки.Добавить(1);
КонецПроцедуры

&НаКлиенте
Процедура ПодменаВВыражении(Команда)
    Данные = Объект;
    Результат = Подменить(Данные) И ИзменитьКопию(Данные);
КонецПроцедуры

&НаКлиенте
Функция Подменить(Данные)
    Данные = Новый Структура("Комментарий");
    Возврат Истина;
КонецФункции

&НаКлиенте
Функция ИзменитьКопию(Знач Данные)
    Данные.Комментарий = "X";
    Возврат Истина;
КонецФункции

&НаКлиенте
Процедура ОчисткаВыборки(Команда)
    Отбор = Новый Структура("Количество", 0);
    Выборка = Объект.Товары.НайтиСтроки(Отбор);
    Выборка.Очистить();
КонецПроцедуры

&НаКлиенте
Процедура ЗаписьВСтрокуВыборки(Команда)
    Отбор = Новый Структура("Количество", 0);
    Выборка = Объект.Товары.НайтиСтроки(Отбор);
    Выборка[0].Количество = 1;
КонецПроцедуры

&НаКлиенте
Процедура РомбРекурсия(Команда)
    Шаг0(1);
КонецПроцедуры
"#,
        );
        for i in 0..20 {
            let j = i + 1;
            code.push_str(&format!(
                "&НаКлиенте\nПроцедура Шаг{i}(Знач Н)\n    Если Н > 0 Тогда\n        Шаг{j}(Н - 1);\n    Иначе\n        Шаг{j}(Н + 1);\n    КонецЕсли;\nКонецПроцедуры\n"
            ));
        }
        code.push_str(
            "&НаКлиенте\nПроцедура Шаг20(Знач Н)\n    Если Н > 0 Тогда\n        Шаг20(Н - 1);\n    КонецЕсли;\nКонецПроцедуры\n",
        );

        let diags = run(&xml, &code);
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(diags[0].message.contains("ЗаписьВСтрокуВыборки"), "{diags:?}");
    }

    #[test]
    fn env_scoped_helpers_branch_merge_mutated_find_rows_conditional_var_and_write_method() {
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">{BASE_ATTRS}
    <Commands>
        <Command name="РазныеСреды" id="1"><Action>РазныеСреды</Action></Command>
        <Command name="СлияниеВеток" id="2"><Action>СлияниеВеток</Action></Command>
        <Command name="ВставкаВВыборку" id="3"><Action>ВставкаВВыборку</Action></Command>
        <Command name="УсловныйПерем" id="4"><Action>УсловныйПерем</Action></Command>
        <Command name="ЗаписатьОбъект" id="5"><Action>ЗаписатьОбъект</Action></Command>
    </Commands>
</Form>"#
        );
        let code = r#"&НаКлиенте
Процедура РазныеСреды(Команда)
    Строки = Объект.Товары;
#Если ТонкийКлиент Тогда
    Подменить(Строки);
#КонецЕсли
    ОчиститьДанные(Строки);
КонецПроцедуры

&НаКлиенте
Процедура Подменить(Данные)
    Данные = Новый Массив;
КонецПроцедуры

&НаКлиенте
Процедура ОчиститьДанные(Знач Данные)
#Если ТонкийКлиент Тогда
    Данные.Очистить();
#КонецЕсли
КонецПроцедуры

&НаКлиенте
Процедура СлияниеВеток(Команда)
    Строки = Объект.Товары;
    Если Объект.ПометкаУдаления Тогда
        Данные = Строки.НайтиСтроки(Новый Структура("Количество", 0));
    Иначе
        Данные = Строки;
    КонецЕсли;
    Данные.Очистить();
КонецПроцедуры

&НаКлиенте
Процедура ВставкаВВыборку(Команда)
    Выборка = Объект.Товары.НайтиСтроки(Новый Структура("Количество", 0));
    Выборка.Вставить(0, Новый Структура("Количество", 0));
    Выборка[0].Количество = 1;
КонецПроцедуры

&НаКлиенте
Процедура УсловныйПерем(Команда)
#Если ТонкийКлиент Тогда
    Перем Объект;
#Иначе
    Объект.Комментарий = "X";
#КонецЕсли
КонецПроцедуры

&НаСервере
Процедура ЗаписатьОбъект(Команда)
    Объект.Записать();
КонецПроцедуры"#;
        let diags = run(&xml, code);
        assert_eq!(diags.len(), 3, "{diags:?}");
        assert!(diags.iter().any(|d| d.message.contains("СлияниеВеток")));
        assert!(diags.iter().any(|d| d.message.contains("УсловныйПерем")));
        assert!(diags.iter().any(|d| d.message.contains("ЗаписатьОбъект")));
    }

    #[test]
    fn dual_context_local_client_call_ordered_and_alias_mutations_and_cyclic_graph() {
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">{BASE_ATTRS}
    <Commands>
        <Command name="ЛокальныйВызовКлиента" id="1"><Action>ЛокальныйВызовКлиента</Action></Command>
        <Command name="СерверныйВызовДвухконтекстного" id="2"><Action>СерверныйВызовДвухконтекстного</Action></Command>
        <Command name="МутацияПослеЧтения" id="3"><Action>МутацияПослеЧтения</Action></Command>
        <Command name="УдалениеИзВыборкиДоЧтения" id="4"><Action>УдалениеИзВыборкиДоЧтения</Action></Command>
        <Command name="МутацияВДругойВетке" id="5"><Action>МутацияВДругойВетке</Action></Command>
        <Command name="ПереприсваиваниеПослеМутации" id="6"><Action>ПереприсваиваниеПослеМутации</Action></Command>
        <Command name="МутацияЧерезАлиас" id="7"><Action>МутацияЧерезАлиас</Action></Command>
        <Command name="СтрокаДоМутации" id="8"><Action>СтрокаДоМутации</Action></Command>
        <Command name="ЦиклическийОбход" id="9"><Action>ЦиклическийОбход</Action></Command>
        <Command name="ЦепочкаРомбов" id="10"><Action>ЦепочкаРомбов</Action></Command>
        <Command name="ЗаменаЧерезУстановить" id="11"><Action>ЗаменаЧерезУстановить</Action></Command>
        <Command name="АлиасПредыдущейИтерации" id="12"><Action>АлиасПредыдущейИтерации</Action></Command>
        <Command name="МногоЗаписейПослеВставки" id="13"><Action>МногоЗаписейПослеВставки</Action></Command>
    </Commands>
</Form>"#
        );
        let mut code = String::from(
            r#"&НаКлиенте
Процедура ЛокальныйВызовКлиента(Команда)
    ОбработатьДвухконтекстно(Объект.Товары);
КонецПроцедуры

&НаКлиенте
Процедура СерверныйВызовДвухконтекстного(Команда)
    СервернаяПрослойка();
КонецПроцедуры

&НаСервере
Процедура СервернаяПрослойка()
    ОбработатьДвухконтекстно(Объект.Товары);
КонецПроцедуры

&НаКлиентеНаСервереБезКонтекста
Процедура ОбработатьДвухконтекстно(Знач Строки)
#Если Сервер Тогда
    Строки.Очистить();
#КонецЕсли
КонецПроцедуры

&НаКлиенте
Процедура МутацияПослеЧтения(Команда)
    Выборка = Объект.Товары.НайтиСтроки(Новый Структура("Количество", 0));
    Выборка[0].Количество = 1;
    Выборка.Вставить(0, Новый Структура("Количество", 0));
КонецПроцедуры

&НаКлиенте
Процедура УдалениеИзВыборкиДоЧтения(Команда)
    Выборка = Объект.Товары.НайтиСтроки(Новый Структура("Количество", 0));
    Выборка.Удалить(0);
    Выборка[0].Количество = 1;
КонецПроцедуры

&НаКлиенте
Процедура МутацияВДругойВетке(Команда)
    Выборка = Объект.Товары.НайтиСтроки(Новый Структура("Количество", 0));
    Если Параметры.Флаг Тогда
        Выборка.Вставить(0, Новый Структура("Количество", 0));
    Иначе
        Выборка[0].Количество = 1;
    КонецЕсли;
КонецПроцедуры

&НаКлиенте
Процедура ПереприсваиваниеПослеМутации(Команда)
    Выборка = Объект.Товары.НайтиСтроки(Новый Структура("Количество", 0));
    Выборка.Вставить(0, Новый Структура("Количество", 0));
    Выборка = Объект.Товары.НайтиСтроки(Новый Структура("Количество", 1));
    Выборка[0].Количество = 2;
КонецПроцедуры

&НаКлиенте
Процедура МутацияЧерезАлиас(Команда)
    Выборка = Объект.Товары.НайтиСтроки(Новый Структура("Количество", 0));
    Алиас = Выборка;
    Алиас.Вставить(0, Новый Структура("Количество", 0));
    Выборка[0].Количество = 1;
КонецПроцедуры

&НаКлиенте
Процедура СтрокаДоМутации(Команда)
    Выборка = Объект.Товары.НайтиСтроки(Новый Структура("Количество", 0));
    Строка = Выборка[0];
    Выборка.Вставить(0, Новый Структура("Количество", 0));
    Строка.Количество = 1;
КонецПроцедуры

&НаКлиенте
Процедура ЗаменаЧерезУстановить(Команда)
    Выборка = Объект.Товары.НайтиСтроки(Новый Структура("Количество", 0));
    Выборка.Удалить(0);
    Выборка.Установить(0, Новый Структура("Количество", 0));
    Выборка[0].Количество = 1;
КонецПроцедуры

&НаКлиенте
Процедура АлиасПредыдущейИтерации(Команда)
    Предыдущая = Новый Массив;
    Для Номер = 1 По 2 Цикл
        Выборка = Объект.Товары.НайтиСтроки(Новый Структура("Количество", 0));
        Если Номер > 1 Тогда
            Предыдущая[0].Количество = 1;
        КонецЕсли;
        Выборка.Вставить(0, Новый Структура("Количество", 0));
        Предыдущая = Выборка;
    КонецЦикла;
КонецПроцедуры

&НаКлиенте
Процедура ЦиклическийОбход(Команда)
    Узел = Параметры.Дерево;
    Для Каждого Шаг Из Параметры.Путь Цикл
        Если Шаг = 1 Тогда Узел = Узел.Родитель;
        ИначеЕсли Шаг = 2 Тогда Узел = Узел.Владелец;
        ИначеЕсли Шаг = 3 Тогда Узел = Узел.Основание;
        ИначеЕсли Шаг = 4 Тогда Узел = Узел.Источник;
        ИначеЕсли Шаг = 5 Тогда Узел = Узел.Приемник;
        ИначеЕсли Шаг = 6 Тогда Узел = Узел.Склад;
        ИначеЕсли Шаг = 7 Тогда Узел = Узел.Подразделение;
        ИначеЕсли Шаг = 8 Тогда Узел = Узел.Организация;
        ИначеЕсли Шаг = 9 Тогда Узел = Узел.Контрагент;
        ИначеЕсли Шаг = 10 Тогда Узел = Узел.Договор;
        ИначеЕсли Шаг = 11 Тогда Узел = Узел.Заказ;
        Иначе Узел = Узел.Документ;
        КонецЕсли;
    КонецЦикла;
    Узел.Пометка = Истина;
КонецПроцедуры

&НаКлиенте
Процедура ЦепочкаРомбов(Команда)
    А0 = Новый Массив;
"#,
        );
        for i in 1..=30 {
            code.push_str(&format!(
                "    Если Параметры.Флаг Тогда А{i} = А{}; Иначе А{i} = А{}; КонецЕсли;\n",
                i - 1,
                i - 1
            ));
        }
        code.push_str("    А30.Добавить(1);\nКонецПроцедуры\n");
        code.push_str(
            "&НаКлиенте\nПроцедура МногоЗаписейПослеВставки(Команда)\n    Выборка = Объект.Товары.НайтиСтроки(Новый Структура(\"Количество\", 0));\n    Выборка.Вставить(0, Новый Структура(\"Количество\", 0));\n",
        );
        for _ in 0..32 {
            code.push_str("    Выборка[0].Количество = 1;\n");
        }
        code.push_str("КонецПроцедуры\n");

        let diags = run(&xml, &code);
        assert_eq!(diags.len(), 6, "{diags:?}");
        for expected in [
            "СерверныйВызовДвухконтекстного",
            "МутацияПослеЧтения",
            "УдалениеИзВыборкиДоЧтения",
            "МутацияВДругойВетке",
            "ПереприсваиваниеПослеМутации",
            "СтрокаДоМутации",
        ] {
            assert!(
                diags.iter().any(|d| d.message.contains(expected)),
                "missing expected diagnostic for {expected}: {diags:?}"
            );
        }
    }
}
