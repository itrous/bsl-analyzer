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

const MESSAGE_OBJECT: &str = "У данных формы нет метода Метаданные(): получать метаданные на сервере - Объект.Ссылка.Метаданные() в &НаСервере либо Метаданные.<Коллекция>[ИмяОбъекта]";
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
    if receiver_name.is_some_and(|name| stdx::case::eq_ignore_case(name, "Объект")) {
        return MESSAGE_OBJECT.to_string();
    }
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
        assert_eq!(
            d[0].message,
            "У данных формы нет метода Метаданные(): получать метаданные на сервере - Объект.Ссылка.Метаданные() в &НаСервере либо Метаданные.<Коллекция>[ИмяОбъекта]"
        );
        let (line, start, _, end) = range_to_line_col(source, d[0].range);
        assert_eq!((line, start, end), (2, 10, 29), "{:?}", d[0]);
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
