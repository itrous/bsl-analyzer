//! Checks that an extension method intercepting or overriding a base method (`&Вместо`,
//! `&Перед`, `&После`, `&ИзменениеИКонтроль`) does not compile in execution environments
//! where the intercepted base method is absent.

use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};
use hir::{ModuleId, SymbolTree};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 5,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Suspicious],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

/// Compare the compilation environments of every extension interceptor/override in `ctx`
/// against its paired base method in `base_module`. Silent when the base method does not
/// resolve, when the weaving annotation itself is inapplicable, or when either module's
/// execution metadata is unknown.
pub fn check(
    ctx: &DiagnosticsContext,
    base_module: ModuleId,
    base_symbols: &SymbolTree,
) -> Vec<Diagnostic> {
    let code = DiagnosticCode::ExtensionMethodVisibleMode;
    if ctx.is_disabled_with_metadata(code) {
        return Vec::new();
    }

    let parse = ctx.parse();
    let ext_symbols = ctx.symbol_tree();
    let ext_metadata = ctx.module_metadata();
    let base_metadata = ctx.module_metadata_for(base_module);
    let opts = ctx.env_options();
    let mut diagnostics = Vec::new();

    for method in ext_symbols.methods() {
        let Some(node) = method.syntax_node(&parse) else {
            continue;
        };

        let (target, weaving_kind) = if let Some(interception) = hir::interceptor_target(&node) {
            (interception.target, Some(interception.kind))
        } else if let Some(cc) = hir::extract_change_and_validate(&node) {
            (cc.target, None)
        } else {
            continue;
        };

        let base_decls: Vec<&hir::MethodDecl> = base_symbols
            .find_methods(&hir::Name::new(&target))
            .into_iter()
            .filter(|base_method| {
                weaving_kind.is_none_or(|kind| hir::interception_applicable(kind, base_method))
            })
            .map(|base_method| &base_method.decl)
            .collect();
        if base_decls.is_empty() {
            continue;
        }

        let extra = hir::extension_method_extra_envs(
            &ext_metadata,
            &method.decl,
            &base_metadata,
            &base_decls,
            &opts,
        ) & opts.checked_environments;
        if extra.is_empty() {
            continue;
        }

        let envs: Vec<&str> = extra.iter().map(|env| env.name_ru()).collect();
        let envs_list = envs.join(", ");
        let message = format!(
            "Контекст выполнения перехватчика «{}» шире перехватываемого метода «{target}»: лишние контексты — {envs_list}",
            method.name.as_str(),
        );
        diagnostics.push(Diagnostic {
            code,
            message,
            severity: ctx.severity(code),
            range: method.name_range,
            tags: ctx.tags(code),
            fixes: vec![],
        });
    }

    diagnostics
}

#[cfg(test)]
mod tests {
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use test_fixture::CfeFixtureBuilder;

    fn run_common_module_cfe(
        base_code: &str,
        ext_code: &str,
        base_flags: &str,
        ext_flags: &str,
    ) -> Vec<crate::Diagnostic> {
        let mut builder = CfeFixtureBuilder::new("");
        builder
            .add_base_module("МодульРасчета", base_code)
            .add_extension("Расширение", "")
            .add_extension_module("Расширение", "МодульРасчета", ext_code);
        let fixture = builder.build();

        let base_xml = format!(
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
<CommonModule uuid="00000000-0000-0000-0000-000000000001"><Properties>
<Name>МодульРасчета</Name>{base_flags}
</Properties></CommonModule></MetaDataObject>"#
        );
        let ext_xml = format!(
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
<CommonModule uuid="00000000-0000-0000-0000-000000000002"><Properties>
<Name>МодульРасчета</Name><ObjectBelonging>Adopted</ObjectBelonging>
<ExtendedConfigurationObject>00000000-0000-0000-0000-000000000001</ExtendedConfigurationObject>
{ext_flags}
</Properties></CommonModule></MetaDataObject>"#
        );
        crate::test_utils::check_cfe_at_with_db(
            "CommonModules/МодульРасчета/Ext/Module.bsl",
            ext_code,
            fixture,
            &[],
            DiagnosticsConfig::all_enabled(),
            move |fixture| {
                std::fs::write(fixture.root().join("CommonModules/МодульРасчета.xml"), base_xml)
                    .unwrap();
                std::fs::write(
                    fixture.extensions()[0].root().join("CommonModules/МодульРасчета.xml"),
                    ext_xml,
                )
                .unwrap();
            },
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        )
        .into_iter()
        .filter(|d| d.code == DiagnosticCode::ExtensionMethodVisibleMode)
        .collect()
    }

    #[test]
    fn reports_interceptor_available_in_extra_preprocessor_context() {
        let base = r#"#Если Сервер Тогда
Процедура Расчет() Экспорт
КонецПроцедуры
#КонецЕсли"#;
        let ext = r#"&Вместо("Расчет")
Процедура Доп_Расчет()
    ПродолжитьВызов();
КонецПроцедуры"#;
        let flags =
            "<Server>true</Server><ClientManagedApplication>true</ClientManagedApplication>";
        let diags = run_common_module_cfe(base, ext, flags, flags);
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(diags[0].message.contains("Доп_Расчет"));
        assert!(diags[0].message.contains("Расчет"));
    }

    #[test]
    fn clean_when_interceptor_is_subset_of_base_context() {
        let base = r#"Процедура Расчет() Экспорт
КонецПроцедуры"#;
        let ext = r#"#Если Сервер Тогда
&Вместо("Расчет")
Процедура Доп_Расчет()
    ПродолжитьВызов();
КонецПроцедуры
#КонецЕсли"#;
        let flags =
            "<Server>true</Server><ClientManagedApplication>true</ClientManagedApplication>";
        let diags = run_common_module_cfe(base, ext, flags, flags);
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn reports_english_instead_with_broader_context() {
        let base = r#"#If Server Then
Procedure Calculate() Export
EndProcedure
#EndIf"#;
        let ext = r#"&Instead("Calculate")
Procedure Ext_Calculate()
    ProceedWithCall();
EndProcedure"#;
        let flags =
            "<Server>true</Server><ClientManagedApplication>true</ClientManagedApplication>";
        let diags = run_common_module_cfe(base, ext, flags, flags);
        assert_eq!(diags.len(), 1, "{diags:?}");
    }

    #[test]
    fn clean_when_base_covers_all_contexts_via_multiple_preproc_variants() {
        let base = r#"#Если Сервер Тогда
Процедура Расчет() Экспорт
КонецПроцедуры
#Иначе
Процедура Расчет() Экспорт
КонецПроцедуры
#КонецЕсли"#;
        let ext = r#"&Вместо("Расчет")
Процедура Доп_Расчет()
    ПродолжитьВызов();
КонецПроцедуры"#;
        let flags =
            "<Server>true</Server><ClientManagedApplication>true</ClientManagedApplication>";
        let diags = run_common_module_cfe(base, ext, flags, flags);
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn ignores_unchecked_environments_outside_env_options_mask() {
        let flags = "<Server>true</Server><ExternalConnection>true</ExternalConnection>";
        let base = r#"#Если Не ВнешнееСоединение Тогда
Процедура Расчет() Экспорт
КонецПроцедуры
#КонецЕсли"#;
        let ext = r#"&Перед("Расчет")
Процедура Доп_Расчет()
КонецПроцедуры"#;
        let diags = run_common_module_cfe(base, ext, flags, flags);
        assert!(diags.is_empty(), "{diags:?}");
    }
}
