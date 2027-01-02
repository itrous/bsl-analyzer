//! Detects method parameters and explicit local `Перем`/`Var` declarations in a managed
//! form module that shadow a form attribute or a standard property of the form context.

use crate::define_metadata;
use crate::metadata::*;
use crate::{BodyContext, Diagnostic, DiagnosticCode};
use bsl_metadata::ModuleType;
use hir::LocalRange;
use rustc_hash::FxHashSet;
use stdx::case::fold_lower_per_char;
use syntax::ast::{self, AstNode};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::Bsl,
    modules: &[bsl_metadata::ModuleType::FormModule],
    minutes_to_fix: 5,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Badpractice, MetadataTag::Suspicious],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
    parameters: &[
        RuleParameter::text_list("excludedNames"),
    ],
};

pub fn check_body(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    let code = DiagnosticCode::FormContextShadowing;
    if ctx.is_disabled_with_metadata(code) || ctx.is_module_code() {
        return;
    }

    let metadata = ctx.module_metadata();
    if metadata.module_type != ModuleType::FormModule {
        return;
    }
    let Some(form) = metadata.form.as_deref() else {
        return;
    };
    if !form.is_managed() || !ctx.owner_has_form_context(ctx.owner()) {
        return;
    }

    let shared = ctx.form_body_shared_sets();
    if shared.form_attributes.is_empty() && shared.standard_properties.is_empty() {
        return;
    }

    let excluded: FxHashSet<String> = ctx
        .config
        .get_string_array(code, "excludedNames")
        .unwrap_or_default()
        .into_iter()
        .map(|s| fold_lower_per_char(s.trim()))
        .collect();

    let infer = ctx.infer();
    if infer.owner_is_dead() {
        return;
    }

    let tables = FormShadowTables { excluded, shared };
    let root = ctx.root();

    // 1. Check method parameters.
    let param_list = ast::ProcedureDef::cast(root.clone())
        .and_then(|p| p.param_list())
        .or_else(|| ast::FunctionDef::cast(root.clone()).and_then(|f| f.param_list()));

    if let Some(param_list) = param_list {
        for param in param_list.params() {
            if let Some(name_tok) = param.name() {
                check_decl(
                    name_tok.text(),
                    LocalRange::of_detached_node(name_tok.text_range()),
                    DeclKind::Parameter,
                    &tables,
                    code,
                    ctx,
                    acc,
                );
            }
        }
    }

    // 2. Check explicit local `Перем` / `Var` declarations inside active branches of the body.
    let dead_ranges: Vec<syntax::TextRange> = infer
        .dead_stmts()
        .iter()
        .filter_map(|&stmt_id| ctx.source_map().stmt_range(stmt_id).map(|r| r.in_root()))
        .collect();

    for var_def in root.descendants().filter_map(ast::VarDef::cast) {
        let var_range = var_def.syntax().text_range();
        if dead_ranges.iter().any(|dead| dead.contains_range(var_range)) {
            continue;
        }
        for name_tok in var_def.names() {
            check_decl(
                name_tok.text(),
                LocalRange::of_detached_node(name_tok.text_range()),
                DeclKind::LocalVar,
                &tables,
                code,
                ctx,
                acc,
            );
        }
    }
}

struct FormShadowTables<'a> {
    excluded: FxHashSet<String>,
    shared: &'a ide_db::FormBodySharedSets,
}

#[derive(Clone, Copy)]
enum DeclKind {
    Parameter,
    LocalVar,
}

fn check_decl(
    name: &str,
    range: LocalRange,
    kind: DeclKind,
    tables: &FormShadowTables<'_>,
    code: DiagnosticCode,
    ctx: &BodyContext,
    acc: &mut Vec<Diagnostic<LocalRange>>,
) {
    let lower = fold_lower_per_char(name);
    if tables.excluded.contains(&lower) {
        return;
    }

    let subject = match kind {
        DeclKind::Parameter => "Параметр",
        DeclKind::LocalVar => "Локальная переменная",
    };

    let message = if let Some(attr_name) = tables.shared.form_attributes.get(&lower) {
        format!("{subject} «{name}» скрывает реквизит формы «{attr_name}»")
    } else if tables.shared.standard_properties.contains(&lower) {
        format!("{subject} «{name}» скрывает стандартное свойство контекста формы")
    } else {
        return;
    };

    if let Some(diagnostic) = crate::simple_hir_diagnostic(code, message, range, ctx) {
        acc.push(diagnostic);
    }
}

#[cfg(test)]
mod tests {
    use crate::test_utils::{check_metadata_diagnostic_with_config, format_diags};
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use expect_test::expect;
    use std::sync::Arc;

    fn form_metadata(xml: &str) -> hir::ModuleMetadata {
        let form = bsl_metadata::xml_parser::parse_form_xml(xml).unwrap();
        hir::ModuleMetadata {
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
        }
    }

    fn run(xml: &str, code: &str, config: DiagnosticsConfig) -> Vec<crate::Diagnostic> {
        check_metadata_diagnostic_with_config(form_metadata(xml), code, config, |_, ctx| {
            crate::body::for_each_body_context(ctx, super::check_body)
        })
    }

    const FORM_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">
    <Attributes>
        <Attribute name="Итог" id="1">
            <Type><v8:Type>xs:decimal</v8:Type></Type>
        </Attribute>
    </Attributes>
</Form>"#;

    #[test]
    fn parameter_and_explicit_var_shadowing_form_attribute_and_standard_property() {
        let code = r#"&НаКлиенте
Процедура Рассчитать(Итог, Параметры)
    Перем Заголовок;
    Итог = 1;
КонецПроцедуры"#;
        let diags = run(FORM_XML, code, DiagnosticsConfig::default());
        expect![[r#"
            FormContextShadowing @ 2:22..2:26
              message: Параметр «Итог» скрывает реквизит формы «Итог»
              severity: Warning
            FormContextShadowing @ 2:28..2:37
              message: Параметр «Параметры» скрывает стандартное свойство контекста формы
              severity: Warning
            FormContextShadowing @ 3:11..3:20
              message: Локальная переменная «Заголовок» скрывает стандартное свойство контекста формы
              severity: Warning"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn bare_assignment_to_form_attribute_is_not_shadowing() {
        let code = r#"&НаКлиенте
Процедура Рассчитать(НовыйИтог)
    Итог = НовыйИтог;
КонецПроцедуры"#;
        assert!(run(FORM_XML, code, DiagnosticsConfig::default()).is_empty());
    }

    #[test]
    fn case_insensitive_and_english_standard_properties() {
        let code = r#"&AtClient
Procedure Calculate(Parameters)
    Var итог;
EndProcedure"#;
        let diags = run(FORM_XML, code, DiagnosticsConfig::default());
        assert_eq!(diags.len(), 2, "{diags:?}");
    }

    #[test]
    fn excluded_names_parameter_suppresses_configured_names() {
        let code = r#"&НаКлиенте
Процедура Рассчитать(Параметры, Итог)
КонецПроцедуры"#;
        let mut config = DiagnosticsConfig::default();
        config.parameters.insert(
            DiagnosticCode::FormContextShadowing,
            serde_json::json!({ "excludedNames": ["Параметры"] }),
        );
        let diags = run(FORM_XML, code, config);
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(diags[0].message.contains("Итог"));
    }

    #[test]
    fn skipped_without_managed_form_metadata() {
        let code = r#"&НаКлиенте
Процедура Рассчитать(Параметры)
КонецПроцедуры"#;
        let no_form = hir::ModuleMetadata {
            module_type: bsl_metadata::ModuleType::FormModule,
            execution_context: None,
            common_module: None,
            mdo: None,
            register: None,
            command: None,
            form: None,
            http_service: None,
            web_service: None,
            integration_service: None,
        };
        let diags = check_metadata_diagnostic_with_config(
            no_form,
            code,
            DiagnosticsConfig::default(),
            |_, ctx| crate::body::for_each_body_context(ctx, super::check_body),
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn skipped_in_no_context_methods() {
        let code = r#"&НаСервереБезКонтекста
Процедура РассчитатьНаСервере(Итог, Параметры)
    Перем Заголовок;
КонецПроцедуры

&НаКлиентеНаСервереБезКонтекста
Процедура ОбщийРасчет(Итог, Заголовок)
    Перем Параметры;
КонецПроцедуры"#;
        assert!(run(FORM_XML, code, DiagnosticsConfig::default()).is_empty());
    }

    #[test]
    fn skipped_in_weaving_interceptor_inheriting_no_context_from_base() {
        use test_fixture::CfeFixtureBuilder;

        let base_code = "&НаСервереБезКонтекста\nПроцедура Тест()\nКонецПроцедуры\n";
        let ext_code =
            "&После(\"Тест\")\nПроцедура Расш_Тест()\n    Перем Заголовок;\nКонецПроцедуры\n";
        let mut builder = CfeFixtureBuilder::new("");
        builder.add_extension("Расширение", "");
        let fixture = builder.build();

        let base_form_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.20"/>"#;
        let ext_form_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.20"><BaseForm version="2.20"/></Form>"#;
        let rel = "CommonForms/Форма1/Ext/Form/Module.bsl";
        let diags: Vec<_> = crate::test_utils::check_cfe_at_with_db(
            rel,
            ext_code,
            fixture,
            &[],
            DiagnosticsConfig::all_enabled(),
            move |fixture| {
                let base_dir = fixture.root().join("CommonForms/Форма1/Ext/Form");
                std::fs::create_dir_all(&base_dir).unwrap();
                std::fs::write(base_dir.join("Module.bsl"), base_code).unwrap();
                std::fs::write(
                    fixture.root().join("CommonForms/Форма1/Ext/Form.xml"),
                    base_form_xml,
                )
                .unwrap();
                let ext_root = fixture.extensions()[0].root();
                let ext_dir = ext_root.join("CommonForms/Форма1/Ext/Form");
                std::fs::create_dir_all(&ext_dir).unwrap();
                std::fs::write(ext_dir.join("Module.bsl"), ext_code).unwrap();
                std::fs::write(ext_root.join("CommonForms/Форма1/Ext/Form.xml"), ext_form_xml)
                    .unwrap();
            },
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        )
        .into_iter()
        .filter(|d| d.code == DiagnosticCode::FormContextShadowing)
        .collect();
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn skipped_for_var_in_dead_preprocessor_branch() {
        let code = r#"&НаСервере
Процедура Тест()
#Если Клиент Тогда
    Перем Заголовок;
#КонецЕсли
КонецПроцедуры"#;
        let diags: Vec<_> = crate::test_utils::check_form_with_form_xml(code, FORM_XML)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::FormContextShadowing)
            .collect();
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn skipped_for_params_in_uncompiled_method() {
        let code =
            "#Если Сервер Тогда\n&НаКлиенте\nПроцедура Тест(Итог)\nКонецПроцедуры\n#КонецЕсли";
        let diags: Vec<_> = crate::test_utils::check_form_with_form_xml(code, FORM_XML)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::FormContextShadowing)
            .collect();
        assert!(diags.is_empty(), "{diags:?}");
    }
}
