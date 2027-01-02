//! Opt-in check detecting direct programmatic invocations of procedures bound as managed
//! form event handlers in `Form.xml` / `Form.form`. Calling a form event handler directly
//! couples business logic to event signatures; shared logic should live in a dedicated
//! helper procedure called by both the event handler and other callers.

use crate::define_metadata;
use crate::metadata::*;
use crate::{BodyContext, Diagnostic, DiagnosticCode};
use bsl_metadata::ModuleType;
use hir::{CandidateId, LocalRange, MethodId};
use stdx::case::CaseExt;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Minor,
    scope: DiagnosticScope::Bsl,
    modules: &[bsl_metadata::ModuleType::FormModule],
    minutes_to_fix: 10,
    activated_by_default: false,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Design],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub fn check_body(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    let code = DiagnosticCode::InvocationFormEventHandler;
    if ctx.is_disabled_with_metadata(code) {
        return;
    }

    let metadata = ctx.module_metadata();
    if metadata.module_type != ModuleType::FormModule {
        return;
    }
    let Some(form) = metadata.form.as_deref() else {
        return;
    };
    if !form.is_managed() || form.has_base_form() {
        return;
    }

    let bound_events = &ctx.form_body_shared_sets().bound_event_handlers;
    if bound_events.is_empty() {
        return;
    }

    let module_id = ctx.module_id();
    let source_map = ctx.source_map();
    let infer = ctx.infer();

    for binding in infer.call_arg_bindings() {
        if binding.in_dead_branch {
            continue;
        }
        let Some(target_method) =
            binding.candidate.candidates.as_slice().iter().find_map(|sig| match sig.id {
                CandidateId::User { method, .. } => {
                    let id = MethodId::from(method);
                    (id.module == module_id).then_some(id)
                }
                _ => None,
            })
        else {
            continue;
        };

        let Some(decl) = ctx.interface_method(target_method) else {
            continue;
        };
        if !bound_events.contains(&decl.name.as_str().fold_lower()) {
            continue;
        }

        let Some(range) = source_map.expr_range(binding.call_expr) else {
            continue;
        };
        let message = format!(
            "Прямой вызов обработчика события формы «{}»: вынесите общую логику в отдельную служебную процедуру",
            decl.name.as_str()
        );
        if let Some(diagnostic) = crate::simple_hir_diagnostic(code, message, range, ctx) {
            acc.push(diagnostic);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::test_utils::{check_config_files_with_config, check_form_with_form_xml};
    use crate::{DiagnosticCode, DiagnosticsConfig};

    fn run(xml: &str, code: &str) -> Vec<crate::Diagnostic> {
        check_form_with_form_xml(code, xml)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::InvocationFormEventHandler)
            .collect()
    }

    const FORM_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.20">
    <Events>
        <Event name="OnOpen">ПриОткрытии</Event>
    </Events>
    <Commands>
        <Command name="Обновить" id="1">
            <Action>Обновить</Action>
        </Command>
    </Commands>
</Form>"#;

    #[test]
    fn direct_call_to_bound_event_handler_is_reported() {
        let code = r#"&НаКлиенте
Процедура ПриОткрытии(Отказ)
КонецПроцедуры

&НаКлиенте
Процедура Обновить(Команда)
    ПриОткрытии(Неопределено);
КонецПроцедуры"#;
        let diags = run(FORM_XML, code);
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0].code, DiagnosticCode::InvocationFormEventHandler);
        assert!(diags[0].message.contains("ПриОткрытии"));
    }

    #[test]
    fn disabled_by_default() {
        let code = r#"&НаКлиенте
Процедура ПриОткрытии(Отказ)
КонецПроцедуры

&НаКлиенте
Процедура Обновить(Команда)
    ПриОткрытии(Неопределено);
КонецПроцедуры"#;
        let cfg_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Configuration uuid="00000000-0000-0000-0000-000000000001">
        <Properties><Name>Тест</Name></Properties>
    </Configuration>
</MetaDataObject>"#;
        let diags: Vec<_> = check_config_files_with_config(
            &[
                ("Configuration.xml", cfg_xml),
                ("Catalogs/Товары/Forms/ФормаЭлемента/Ext/Form.xml", FORM_XML),
                ("Catalogs/Товары/Forms/ФормаЭлемента/Ext/Form/Module.bsl", code),
            ],
            "Catalogs/Товары/Forms/ФормаЭлемента/Ext/Form/Module.bsl",
            &DiagnosticsConfig::default(),
        )
        .into_iter()
        .filter(|d| d.code == DiagnosticCode::InvocationFormEventHandler)
        .collect();
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn unbound_method_with_event_like_name_is_not_reported() {
        let empty_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.20"/>"#;
        let code = r#"&НаКлиенте
Процедура ПриОткрытии(Отказ)
КонецПроцедуры

&НаКлиенте
Процедура Обновить(Команда)
    ПриОткрытии(Неопределено);
КонецПроцедуры"#;
        assert!(run(empty_xml, code).is_empty());
    }

    #[test]
    fn calling_helper_another_module_shadowed_receiver_or_string_callback_is_clean() {
        let code = r#"&НаКлиенте
Процедура ПриОткрытии(Отказ)
    ПодготовитьФорму();
КонецПроцедуры

&НаКлиенте
Процедура ПодготовитьФорму()
КонецПроцедуры

&НаКлиенте
Процедура Вызвать(ЭтаФорма)
    ЭтаФорма.ПриОткрытии(Неопределено);
КонецПроцедуры

&НаКлиенте
Процедура Обновить(Команда)
    ПодготовитьФорму();
    ДругойМодуль.ПриОткрытии(Неопределено);
    Оповещение = Новый ОписаниеОповещения("ПриОткрытии", ЭтотОбъект);
КонецПроцедуры"#;
        assert!(run(FORM_XML, code).is_empty());
    }

    #[test]
    fn english_and_this_object_calls_are_reported() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.20">
    <Events>
        <Event name="OnOpen">OnOpen</Event>
    </Events>
</Form>"#;
        let code = r#"&AtClient
Procedure OnOpen(Cancel) Export
EndProcedure

&AtClient
Procedure Command1(Command)
    ThisObject.OnOpen(Undefined);
EndProcedure"#;
        let diags = run(xml, code);
        assert_eq!(diags.len(), 1, "{diags:?}");
    }

    #[test]
    fn dead_preprocessor_branch_call_is_ignored() {
        let code = r#"&НаКлиенте
Процедура ПриОткрытии(Отказ)
КонецПроцедуры

&НаСервере
Процедура Подготовить()
#Если Клиент Тогда
    ПриОткрытии(Неопределено);
#КонецЕсли
КонецПроцедуры"#;
        assert!(run(FORM_XML, code).is_empty());
    }
}
