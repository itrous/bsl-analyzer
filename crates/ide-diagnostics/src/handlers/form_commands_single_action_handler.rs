//! Opt-in style check reporting when a single procedure is assigned as the action handler
//! for multiple commands within the same managed form.

use crate::define_metadata;
use crate::handlers::missing_form_event_handler::first_line_range;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};
use hir::{ModuleMetadata, Name};
use rustc_hash::{FxHashMap, FxHashSet};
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
    let code = DiagnosticCode::FormCommandsSingleActionHandler;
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

    if !form.commands().is_empty() {
        for cmd in form.commands() {
            let mut seen_for_cmd = FxHashSet::default();
            for action in &cmd.actions {
                if action.is_empty() {
                    continue;
                }
                let key = action.fold_lower();
                if !seen_for_cmd.insert(key.clone()) {
                    continue;
                }
                let entry = groups.entry(key.clone()).or_insert_with(|| {
                    order.push(key);
                    (action.as_str(), Vec::new())
                });
                entry.1.push(cmd.name.as_str());
            }
        }
    } else {
        for action in form.command_handlers() {
            if action.is_empty() {
                continue;
            }
            let key = action.fold_lower();
            let entry = groups.entry(key.clone()).or_insert_with(|| {
                order.push(key);
                (action.as_str(), Vec::new())
            });
            entry.1.push("");
        }
    }

    let symbol_tree = ctx.symbol_tree();
    let fallback_range = first_line_range(&ctx.file_text());
    let mut diagnostics = Vec::new();

    for key in order {
        let (action_name, cmd_names) = &groups[&key];
        if cmd_names.len() < 2 {
            continue;
        }
        let range = symbol_tree
            .find_method(&Name::new(action_name))
            .map(|m| m.name_range)
            .unwrap_or(fallback_range);
        let named: Vec<&str> = cmd_names.iter().copied().filter(|n| !n.is_empty()).collect();
        let message = if named.len() == cmd_names.len() {
            format!(
                "Обработчик «{action_name}» назначен нескольким командам формы ({}) — используйте отдельный обработчик для каждой команды",
                named.join(", ")
            )
        } else {
            format!(
                "Обработчик «{action_name}» назначен нескольким командам формы ({}) — используйте отдельный обработчик для каждой команды",
                cmd_names.len()
            )
        };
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
            config.enabled.push(DiagnosticCode::FormCommandsSingleActionHandler);
        }
        check_metadata_diagnostic_with_config(metadata, code, config, super::from_metadata)
    }

    #[test]
    fn duplicate_command_action_handler_is_reported() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.20">
    <Commands>
        <Command name="КомандаА" id="1"><Action>Выполнить</Action></Command>
        <Command name="КомандаБ" id="2"><Action>выполнить</Action></Command>
    </Commands>
</Form>"#;
        let code = "&НаКлиенте\nПроцедура Выполнить(Команда)\nКонецПроцедуры\n";
        let diags = run(xml, code, true);
        expect![[r#"
            FormCommandsSingleActionHandler @ 2:11..2:20
              message: Обработчик «Выполнить» назначен нескольким командам формы (КомандаА, КомандаБ) — используйте отдельный обработчик для каждой команды
              severity: Information"#]]
        .assert_eq(&format_diags(code, &diags));

        assert!(run(xml, code, false).is_empty());
    }

    #[test]
    fn unique_command_handlers_are_clean() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.20">
    <Commands>
        <Command name="КомандаА" id="1"><Action>ВыполнитьА</Action></Command>
        <Command name="КомандаБ" id="2"><Action>ВыполнитьБ</Action></Command>
    </Commands>
</Form>"#;
        let code = "&НаКлиенте\nПроцедура ВыполнитьА(Команда)\nКонецПроцедуры\n";
        assert!(run(xml, code, true).is_empty());
    }

    #[test]
    fn multiple_actions_on_single_command_do_not_false_positive() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.20">
    <Commands>
        <Command name="КомандаА" id="1">
            <Action callType="Before">Расш_Обработать</Action>
            <Action callType="After">Расш_Обработать</Action>
        </Command>
    </Commands>
</Form>"#;
        let code = "&НаКлиенте\nПроцедура Расш_Обработать(Команда)\nКонецПроцедуры\n";
        assert!(run(xml, code, true).is_empty());
    }
}
