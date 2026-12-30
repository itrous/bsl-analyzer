use hir::{Expr, ExprId, LocalRange};

use crate::define_metadata;
use crate::metadata::*;
use crate::{BodyContext, Diagnostic, DiagnosticCode};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Critical,
    scope: DiagnosticScope::Bsl,
    modules: &[bsl_metadata::ModuleType::FormModule],
    minutes_to_fix: 5,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Error],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

const MESSAGE_VIA_REF: &str = "У данных формы нет метода Метаданные(): получать метаданные на сервере - через свойство Ссылка в &НаСервере либо Метаданные.<Коллекция>[ИмяОбъекта]";
const MESSAGE_NO_REF: &str = "У данных формы нет метода Метаданные(): получать метаданные на сервере - через Метаданные.<Коллекция>[ИмяОбъекта] либо после преобразования данных формы в объект в &НаСервере";
const MESSAGE_UNKNOWN_REF: &str = "У данных формы нет метода Метаданные(): получать метаданные на сервере - через свойство Ссылка (при наличии) в &НаСервере либо Метаданные.<Коллекция>[ИмяОбъекта]";

/// Reports a call of `Метаданные` / `Metadata` on a receiver whose inferred type is the data of
/// a form's object attribute (`ДанныеФормыСтруктура`): that type has no such method, so the
/// call raises an unknown-method error at runtime.
///
/// The receiver is judged by its TYPE across every executable path reaching the call, never by
/// its name: a parameter called `Объект` that holds a real reference keeps the method, and a
/// receiver of unknown, union or non-reaching form-data type yields nothing.
pub fn check_body(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    let code = DiagnosticCode::FormDataHasNoMetadataMethod;

    if ctx.is_disabled_with_metadata(code)
        || ctx.module_metadata().module_type != bsl_metadata::ModuleType::FormModule
    {
        return;
    }
    let body = ctx.body();
    if body.is_lowering_incomplete() {
        return;
    }

    for entry in ctx.infer().form_data_metadata_calls() {
        let Some(range) = ctx.source_map().expr_range(entry.call) else {
            continue;
        };
        acc.push(Diagnostic {
            code,
            message: diagnostic_message(body, entry.receiver, entry.underlying_has_ref),
            severity: ctx.severity(code),
            range,
            tags: ctx.tags(code),
            fixes: vec![],
        });
    }
}

fn diagnostic_message(
    body: &hir::Body,
    receiver: ExprId,
    underlying_has_ref: Option<bool>,
) -> String {
    let receiver_name = match body.expr(receiver) {
        Expr::Path(name) => Some(name.as_str()),
        _ => None,
    };
    match underlying_has_ref {
        Some(true) => match receiver_name {
            Some(name) => format!(
                "У данных формы нет метода Метаданные(): получать метаданные на сервере - {name}.Ссылка.Метаданные() в &НаСервере либо Метаданные.<Коллекция>[ИмяОбъекта]"
            ),
            None => MESSAGE_VIA_REF.to_string(),
        },
        Some(false) => MESSAGE_NO_REF.to_string(),
        None => MESSAGE_UNKNOWN_REF.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use crate::test_utils::{check_diagnostics_for, check_form_with_owner_xml, range_to_line_col};
    use crate::DiagnosticCode;

    const OWNER_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:xs="http://www.w3.org/2001/XMLSchema" version="2.10">
    <DataProcessor uuid="00000000-0000-0000-0000-000000000101">
        <Properties><Name>Товары</Name></Properties>
        <ChildObjects>
            <Attribute uuid="00000000-0000-0000-0000-000000000104">
                <Properties><Name>Реквизит</Name><Type><v8:Type>xs:string</v8:Type></Type></Properties>
            </Attribute>
        </ChildObjects>
    </DataProcessor>
</MetaDataObject>"#;

    const FORM_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:cfg="http://v8.1c.ru/8.1/data/enterprise/current-config" xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:xs="http://www.w3.org/2001/XMLSchema" version="2.10">
    <Attributes>
        <Attribute name="Объект" id="1">
            <Type><v8:Type>cfg:DataProcessorObject.Товары</v8:Type></Type>
            <MainAttribute>true</MainAttribute>
        </Attribute>
        <Attribute name="Второй" id="2">
            <Type><v8:Type>cfg:DataProcessorObject.Товары</v8:Type></Type>
        </Attribute>
    </Attributes>
</Form>"#;

    fn run_in_form(body: &str) -> Vec<crate::Diagnostic> {
        check_form_with_owner_xml(body, FORM_XML, OWNER_XML)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::FormDataHasNoMetadataMethod)
            .collect()
    }

    /// Any attribute of an object type holds form data, the main one or not; its fields
    /// stay those of the object.
    #[test]
    fn metadata_call_on_another_object_attribute_of_a_form_is_flagged() {
        let source = "&НаСервере
Процедура Тест()
    Имя = Второй.Метаданные().Имя;
    Значение = Второй.Реквизит;
    ЕстьСвойство = Второй.Свойство(\"Реквизит\");
КонецПроцедуры
";
        let all = check_form_with_owner_xml(source, FORM_XML, OWNER_XML);
        let codes: Vec<DiagnosticCode> = all
            .iter()
            .map(|d| d.code)
            .filter(|code| {
                matches!(
                    code,
                    DiagnosticCode::FormDataHasNoMetadataMethod | DiagnosticCode::UnresolvedField
                )
            })
            .collect();
        assert_eq!(codes, [DiagnosticCode::FormDataHasNoMetadataMethod], "{all:?}");
        let msg = &all
            .iter()
            .find(|d| d.code == DiagnosticCode::FormDataHasNoMetadataMethod)
            .unwrap()
            .message;
        assert!(
            !msg.contains("Объект.Ссылка.Метаданные()") && !msg.contains(".Ссылка."),
            "data processor attribute has no Ref and is not Объект: {msg}"
        );
    }

    #[test]
    fn missing_members_on_non_main_object_attribute_keep_unresolved_diagnostics() {
        let source = "&НаСервере
Процедура Тест()
    Х = Второй.Реквизт;
    Второй.НетТакогоМетода();
    Второй.Свойство(\"Реквизит\");
КонецПроцедуры
";
        let all = check_form_with_owner_xml(source, FORM_XML, OWNER_XML);
        let unresolved: Vec<DiagnosticCode> = all
            .iter()
            .map(|d| d.code)
            .filter(|code| {
                matches!(
                    code,
                    DiagnosticCode::UnresolvedField | DiagnosticCode::UnresolvedMethodCall
                )
            })
            .collect();
        assert_eq!(
            unresolved,
            [DiagnosticCode::UnresolvedField, DiagnosticCode::UnresolvedMethodCall],
            "{all:?}"
        );
    }

    #[test]
    fn unreachable_form_data_write_does_not_flag_metadata_call_on_reference() {
        let xml = r#"<Form xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:cfg="http://v8.1c.ru/8.1/data/enterprise/current-config">
            <Attributes>
                <Attribute name="СсылкаЗаказа" id="1"><Type><v8:Type>cfg:DocumentRef.Заказ</v8:Type></Type></Attribute>
                <Attribute name="ДанныеЗаказа" id="2"><Type><v8:Type>cfg:DocumentObject.Заказ</v8:Type></Type></Attribute>
            </Attributes>
        </Form>"#;
        let returning_branch = "&НаСервере
Процедура Тест(Флаг)
    ЛокПолучатель = СсылкаЗаказа;
    Если Флаг Тогда
        ЛокПолучатель = ДанныеЗаказа;
        Сообщить(ЛокПолучатель.Дата);
        Возврат;
    КонецЕсли;
    Имя = ЛокПолучатель.Метаданные().Имя;
КонецПроцедуры
";
        let ds = check_form_with_owner_xml(returning_branch, xml, OWNER_XML);
        assert_eq!(
            ds.iter().filter(|d| d.code == DiagnosticCode::FormDataHasNoMetadataMethod).count(),
            0,
            "returning branch write does not reach Метаданные(): {ds:?}"
        );

        let mixed_paths = "&НаСервере
Процедура Тест(Флаг)
    ЛокПолучатель = СсылкаЗаказа;
    Если Флаг Тогда
        ЛокПолучатель = ДанныеЗаказа;
    КонецЕсли;
    Имя = ЛокПолучатель.Метаданные().Имя;
КонецПроцедуры
";
        let ds = check_form_with_owner_xml(mixed_paths, xml, OWNER_XML);
        assert_eq!(
            ds.iter().filter(|d| d.code == DiagnosticCode::FormDataHasNoMetadataMethod).count(),
            0,
            "mixed reference/form-data paths must stay silent: {ds:?}"
        );

        let straight_line = "&НаСервере
Процедура Тест()
    ЛокПолучатель = СсылкаЗаказа;
    ЛокПолучатель = ДанныеЗаказа;
    Имя = ЛокПолучатель.Метаданные().Имя;
КонецПроцедуры
";
        let ds = check_form_with_owner_xml(straight_line, xml, OWNER_XML);
        let flagged: Vec<_> =
            ds.iter().filter(|d| d.code == DiagnosticCode::FormDataHasNoMetadataMethod).collect();
        assert_eq!(flagged.len(), 1, "straight-line reassignment reaches as form data: {ds:?}");
        assert!(
            flagged[0].message.contains("ЛокПолучатель.Ссылка.Метаданные()"),
            "should name the actual receiver: {}",
            flagged[0].message
        );
    }

    #[test]
    fn message_for_non_main_reference_object_attribute_names_its_receiver() {
        let xml = FORM_XML.replace(
            "name=\"Второй\" id=\"2\">\n            <Type><v8:Type>cfg:DataProcessorObject.Товары",
            "name=\"Второй\" id=\"2\">\n            <Type><v8:Type>cfg:DocumentObject.Заказ",
        );
        let ds = check_form_with_owner_xml(
            "&НаСервере\nПроцедура Тест()\n    Имя = Второй.Метаданные().Имя;\nКонецПроцедуры\n",
            &xml,
            OWNER_XML,
        );
        let d = ds.iter().find(|d| d.code == DiagnosticCode::FormDataHasNoMetadataMethod).unwrap();
        assert!(
            !d.message.contains("Объект.Ссылка.Метаданные()"),
            "must not point to Объект: {}",
            d.message
        );
        assert!(
            d.message.contains("Второй.Ссылка.Метаданные()"),
            "should point to Второй.Ссылка.Метаданные(): {}",
            d.message
        );
    }

    #[test]
    fn metadata_call_on_the_object_attribute_of_a_form_is_flagged() {
        let source = "&НаКлиенте
Процедура Тест()
    Имя = Объект.Метаданные().Имя;
КонецПроцедуры
";
        let d = run_in_form(source);
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(d[0].message, super::MESSAGE_NO_REF);
        assert!(
            !d[0].message.contains("Объект.Ссылка.Метаданные()"),
            "data processor has no Ref: {}",
            d[0].message
        );
        let (line, start, _, end) = range_to_line_col(source, d[0].range);
        assert_eq!((line, start, end), (2, 10, 29), "{:?}", d[0]);

        let doc_form =
            FORM_XML.replace("cfg:DataProcessorObject.Товары", "cfg:DocumentObject.Заказ");
        let doc_diags = check_form_with_owner_xml(source, &doc_form, OWNER_XML);
        let doc_codes: Vec<_> = doc_diags
            .iter()
            .filter(|d| {
                matches!(
                    d.code,
                    DiagnosticCode::FormDataHasNoMetadataMethod
                        | DiagnosticCode::UnresolvedMethodCall
                )
            })
            .collect();
        assert_eq!(
            doc_codes.len(),
            1,
            "must not duplicate with UnresolvedMethodCall: {doc_diags:?}"
        );
        assert_eq!(doc_codes[0].code, DiagnosticCode::FormDataHasNoMetadataMethod);
        assert_eq!(
            doc_codes[0].message,
            "У данных формы нет метода Метаданные(): получать метаданные на сервере - Объект.Ссылка.Метаданные() в &НаСервере либо Метаданные.<Коллекция>[ИмяОбъекта]"
        );
    }

    #[test]
    fn by_ref_rebind_ternary_open_result_reverse_reach_and_record_manager_are_handled() {
        let by_ref = "&НаСервере
Процедура Подменить(Приемник)
    Приемник = Новый Структура(\"Маркер\", 1);
КонецПроцедуры

&НаСервере
Процедура Тест()
    ЛокДанные = Объект;
    Подменить(ЛокДанные);
    Х = ЛокДанные.Маркер;
    ЛокДанные.Вставить(\"Другой\", 2);
КонецПроцедуры
";
        let ds = check_form_with_owner_xml(by_ref, FORM_XML, OWNER_XML);
        assert!(
            !ds.iter().any(|d| matches!(
                d.code,
                DiagnosticCode::UnresolvedField | DiagnosticCode::UnresolvedMethodCall
            )),
            "by-ref call may rebind local: {ds:?}"
        );

        let xml = r#"<Form xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:cfg="http://v8.1c.ru/8.1/data/enterprise/current-config">
            <Attributes>
                <Attribute name="СсылкаЗаказа" id="1"><Type><v8:Type>cfg:DocumentRef.Заказ</v8:Type></Type></Attribute>
                <Attribute name="ДанныеЗаказа" id="2"><Type><v8:Type>cfg:DocumentObject.Заказ</v8:Type></Type></Attribute>
            </Attributes>
        </Form>"#;

        let ternary_unreachable = "&НаСервере
Процедура Тест(Флаг, Выбор)
    Левый = СсылкаЗаказа;
    Правый = СсылкаЗаказа;
    Если Флаг Тогда
        Левый = ДанныеЗаказа;
        Правый = ДанныеЗаказа;
        Возврат;
    КонецЕсли;
    Имя = ?(Выбор, Левый, Правый).Метаданные().Имя;
КонецПроцедуры
";
        let ds = check_form_with_owner_xml(ternary_unreachable, xml, OWNER_XML);
        assert!(
            !ds.iter().any(|d| d.code == DiagnosticCode::FormDataHasNoMetadataMethod),
            "unreachable writes in ternary branches must not flag: {ds:?}"
        );

        let open_result = "&НаСервере
Функция ПолучательДляТеста(Флаг, Запасной)
    Если Флаг Тогда
        Возврат ДанныеЗаказа;
    КонецЕсли;
    Возврат Запасной;
КонецФункции

&НаСервере
Процедура Тест()
    Имя = ПолучательДляТеста(Ложь, СсылкаЗаказа).Метаданные().Имя;
КонецПроцедуры
";
        let ds = check_form_with_owner_xml(open_result, xml, OWNER_XML);
        assert!(
            !ds.iter().any(|d| d.code == DiagnosticCode::FormDataHasNoMetadataMethod),
            "open function result is not proven form data: {ds:?}"
        );

        let reverse_unreachable = "&НаСервере
Процедура Тест(Флаг)
    ЛокПолучатель = ДанныеЗаказа;
    Если Флаг Тогда
        ЛокПолучатель = СсылкаЗаказа;
        Возврат;
    КонецЕсли;
    Имя = ЛокПолучатель.Метаданные().Имя;
КонецПроцедуры
";
        let ds = check_form_with_owner_xml(reverse_unreachable, xml, OWNER_XML);
        assert_eq!(
            ds.iter().filter(|d| d.code == DiagnosticCode::FormDataHasNoMetadataMethod).count(),
            1,
            "unreachable ref write must not hide reachable form data: {ds:?}"
        );

        let record_xml = FORM_XML
            .replace("cfg:DataProcessorObject.Товары", "cfg:InformationRegisterRecordManager.Цены")
            .replace("Второй", "Запись");
        let ds = check_form_with_owner_xml(
            "&НаСервере\nПроцедура Тест()\n    Имя = Запись.Метаданные().Имя;\nКонецПроцедуры\n",
            &record_xml,
            OWNER_XML,
        );
        let d = ds.iter().find(|d| d.code == DiagnosticCode::FormDataHasNoMetadataMethod).unwrap();
        assert!(
            !d.message.contains("Запись.Ссылка."),
            "record manager has no Ref property: {}",
            d.message
        );

        let dead_preproc = "&НаСервере
Процедура Тест()
    ЛокДанные = Объект;
#Если Сервер И Не Сервер Тогда
    Х = ЛокДанные.Метаданные();
#КонецЕсли
КонецПроцедуры
";
        assert!(run_in_form(dead_preproc).is_empty(), "dead preprocessor branch must stay silent");

        let ternary_by_ref = "&НаСервере
Процедура Подменить(Приемник)
    Приемник = Новый Структура(\"Маркер\", 1);
КонецПроцедуры

&НаСервере
Процедура Тест(Флаг)
    ЛокДанные = ?(Флаг, РеквизитФормыВЗначение(\"Объект\"), РеквизитФормыВЗначение(\"Второй\"));
    Подменить(ЛокДанные);
    Х = ЛокДанные.Маркер;
КонецПроцедуры
";
        let ds = check_form_with_owner_xml(ternary_by_ref, FORM_XML, OWNER_XML);
        assert!(
            !ds.iter().any(|d| d.code == DiagnosticCode::UnresolvedField),
            "ternary object local rebound by-ref must stay silent: {ds:?}"
        );

        let direct_ternary_miss = "&НаСервере
Процедура Тест(Флаг)
    Левый = РеквизитФормыВЗначение(\"Объект\");
    Правый = РеквизитФормыВЗначение(\"Второй\");
    Х = ?(Флаг, Левый, Правый).Реквизт;
КонецПроцедуры
";
        let ds = check_form_with_owner_xml(direct_ternary_miss, FORM_XML, OWNER_XML);
        assert_eq!(
            ds.iter().filter(|d| d.code == DiagnosticCode::UnresolvedField).count(),
            1,
            "direct ternary over closed object locals must keep UnresolvedField: {ds:?}"
        );

        let open_in_try_except = "&НаСервере
Функция ПолучательДляТеста(Флаг, Запасной)
    Если Флаг Тогда
        Возврат ДанныеЗаказа;
    КонецЕсли;
    Возврат Запасной;
КонецФункции

&НаСервере
Процедура Тест(Пропустить)
    ЛокПолучатель = ДанныеЗаказа;
    Попытка
        ЛокПолучатель = ПолучательДляТеста(Ложь, СсылкаЗаказа);
        Частное = 1 / 0;
    Исключение
        Если Пропустить Тогда
            ЛокПолучатель = СсылкаЗаказа;
            Возврат;
        КонецЕсли;
        Имя = ЛокПолучатель.Метаданные().Имя;
    КонецПопытки;
КонецПроцедуры
";
        let ds = check_form_with_owner_xml(open_in_try_except, xml, OWNER_XML);
        assert!(
            !ds.iter().any(|d| d.code == DiagnosticCode::FormDataHasNoMetadataMethod),
            "open function result reaching Except must not flag: {ds:?}"
        );
    }

    #[test]
    // Not flagged because the receiver is a reference, not form data. Whether this call WORKS
    // depends on where it runs: `Метаданные()` is a server-side method (refused on the thin client).
    fn metadata_call_on_a_reference_receiver_is_outside_the_scope_of_the_diagnostic() {
        let d = run_in_form(
            "&НаСервере
Процедура Тест()
    Имя = Объект.Ссылка.Метаданные().Имя;
КонецПроцедуры
",
        );
        assert!(d.is_empty(), "{d:?}");
    }

    #[test]
    fn parameter_named_object_holding_a_reference_is_not_flagged_but_the_attribute_still_is() {
        let source = "&НаКлиентеНаСервереБезКонтекста
Функция ИмяОбъекта(Объект)
    Возврат Объект.Метаданные().Имя;
КонецФункции

&НаКлиенте
Процедура Тест()
    Имя = Объект.Метаданные().Имя;
КонецПроцедуры
";
        let d = run_in_form(source);
        assert_eq!(d.len(), 1, "{d:?}");
        let (line, _, _, _) = range_to_line_col(source, d[0].range);
        assert_eq!(line, 7, "only the call on the form attribute is reported: {:?}", d[0]);
    }

    #[test]
    fn metadata_call_on_a_receiver_of_unknown_type_is_not_flagged() {
        let d = run_in_form(
            "&НаКлиенте
Процедура Тест(Параметр)
    Параметр.Метаданные();
    Неизвестно.Метаданные();
    Чужой().Метаданные();
КонецПроцедуры
",
        );
        assert!(d.is_empty(), "{d:?}");
    }

    #[test]
    fn metadata_call_outside_a_form_module_is_not_flagged() {
        let d = check_diagnostics_for(
            "Процедура Тест()
    Имя = Объект.Метаданные().Имя;
КонецПроцедуры
",
            DiagnosticCode::FormDataHasNoMetadataMethod,
        );
        assert!(d.is_empty(), "{d:?}");
    }

    #[test]
    fn english_spelling_of_the_method_is_flagged_the_same_way() {
        let d = run_in_form(
            "&AtClient
Procedure Test()
    Name = Объект.Metadata().Name;
EndProcedure
",
        );
        assert_eq!(d.len(), 1, "{d:?}");
    }
}
