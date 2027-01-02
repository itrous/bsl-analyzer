//! Opt-in style check reporting when a single procedure is assigned as the event handler
//! for multiple events/items within the same managed form.

use crate::define_metadata;
use crate::handlers::missing_form_event_handler::first_line_range;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};
use hir::{ModuleMetadata, Name};
use rustc_hash::FxHashMap;
use stdx::case::CaseExt;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Minor,
    scope: DiagnosticScope::Bsl,
    modules: &[bsl_metadata::ModuleType::FormModule],
    minutes_to_fix: 5,
    activated_by_default: false,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Design],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub fn from_metadata(metadata: &ModuleMetadata, ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let code = DiagnosticCode::FormItemsSingleEventHandler;
    if ctx.is_disabled_with_metadata(code) {
        return Vec::new();
    }

    if metadata.module_type != bsl_metadata::ModuleType::FormModule {
        return Vec::new();
    }
    let Some(form) = metadata.form.as_deref() else {
        return Vec::new();
    };
    if !form.is_managed() || form.has_base_form() {
        return Vec::new();
    }

    let mut groups: FxHashMap<String, (&str, Vec<&str>)> = FxHashMap::default();
    let mut order: Vec<String> = Vec::new();
    for handler in form.event_handlers() {
        if handler.is_unnamed_event() || handler.handler_name.is_empty() {
            continue;
        }
        let key = handler.handler_name.fold_lower();
        let entry = groups.entry(key.clone()).or_insert_with(|| {
            order.push(key);
            (handler.handler_name.as_str(), Vec::new())
        });
        entry.1.push(handler.event_type.as_str());
    }

    let symbol_tree = ctx.symbol_tree();
    let fallback_range = first_line_range(&ctx.file_text());
    let mut diagnostics = Vec::new();

    for key in order {
        let (handler_name, events) = &groups[&key];
        if events.len() < 2 {
            continue;
        }
        let range = symbol_tree
            .find_method(&Name::new(handler_name))
            .map(|m| m.name_range)
            .unwrap_or(fallback_range);
        let message = format!(
            "Обработчик «{handler_name}» назначен нескольким событиям формы ({}) — используйте отдельный обработчик для каждого события",
            events.len()
        );
        diagnostics.push(Diagnostic {
            code,
            message,
            severity: ctx.severity(code),
            range,
            tags: ctx.tags(code),
            fixes: vec![],
        });
    }

    diagnostics
}

#[cfg(test)]
mod tests {
    use crate::test_utils::{check_metadata_diagnostic_with_config, format_diags};
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use expect_test::expect;
    use std::sync::Arc;

    fn run(xml: &str, code: &str, enabled: bool) -> Vec<crate::Diagnostic> {
        let form = bsl_metadata::xml_parser::parse_form_xml(xml).unwrap();
        let metadata = hir::ModuleMetadata {
            module_type: bsl_metadata::ModuleType::FormModule,
            execution_context: None,
            common_module: None,
            mdo: None,
            register: None,
            command: None,
            form: Some(Arc::new(form)),
            http_service: None,
            web_service: None,
            integration_service: None,
        };
        let mut config = DiagnosticsConfig::default();
        if enabled {
            config.enabled.push(DiagnosticCode::FormItemsSingleEventHandler);
        }
        check_metadata_diagnostic_with_config(metadata, code, config, super::from_metadata)
    }

    #[test]
    fn duplicate_item_event_handler_is_reported_case_insensitively() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.20">
    <ChildItems>
        <InputField name="Цена" id="1">
            <Events><Event name="OnChange">ОбщийОбработчик</Event></Events>
        </InputField>
        <InputField name="Количество" id="2">
            <Events><Event name="OnChange">общийобработчик</Event></Events>
        </InputField>
    </ChildItems>
</Form>"#;
        let code = "&НаКлиенте\nПроцедура ОбщийОбработчик(Элемент)\nКонецПроцедуры\n";
        let diags = run(xml, code, true);
        expect![[r#"
            FormItemsSingleEventHandler @ 2:11..2:26
              message: Обработчик «ОбщийОбработчик» назначен нескольким событиям формы (2) — используйте отдельный обработчик для каждого события
              severity: Information"#]]
        .assert_eq(&format_diags(code, &diags));

        assert!(run(xml, code, false).is_empty());
    }

    #[test]
    fn unique_handlers_are_clean() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.20">
    <ChildItems>
        <InputField name="Цена" id="1">
            <Events><Event name="OnChange">ЦенаПриИзменении</Event></Events>
        </InputField>
        <InputField name="Количество" id="2">
            <Events><Event name="OnChange">КоличествоПриИзменении</Event></Events>
        </InputField>
    </ChildItems>
</Form>"#;
        let code = "&НаКлиенте\nПроцедура ЦенаПриИзменении(Элемент)\nКонецПроцедуры\n";
        assert!(run(xml, code, true).is_empty());
    }
}
