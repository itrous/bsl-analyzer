//! Recommends `&ИзменениеИКонтроль` (`&ChangeAndValidate`) over `&Вместо` (`&Instead`)
//! on platform 8.3.16+ when the interceptor does not invoke `ПродолжитьВызов`
//! (`ProceedWithCall`). Replacing a base method wholesale without delegating to the
//! original hides base configuration updates; `&ИзменениеИКонтроль` preserves base code
//! visibility during upgrades.

use crate::define_metadata;
use crate::metadata::*;
use crate::{BodyContext, Diagnostic, DiagnosticCode};
use hir::{Expr, InterceptionKind, LocalRange, PlatformVersion};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Minor,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 10,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::since(8, 3, 16),
    tags: &[MetadataTag::Standard, MetadataTag::Design],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

const CHANGE_AND_VALIDATE_MIN_VERSION: PlatformVersion =
    PlatformVersion { major: 8, minor: 3, patch: 16, build: None };

pub fn check_body(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    let code = DiagnosticCode::ChangeAndValidateInsteadOfAround;
    if ctx.is_disabled_with_metadata(code) || ctx.is_module_code() {
        return;
    }

    let compat_version = ctx.compatibility_mode().or_else(|| {
        ctx.main_configuration()
            .and_then(|cfg| hir::compat_mode::effective_mode(cfg.compatibility_mode()))
    });
    let too_old = [compat_version, ctx.min_platform_version()]
        .into_iter()
        .flatten()
        .any(|version| CHANGE_AND_VALIDATE_MIN_VERSION.release_newer_than(version));
    if too_old {
        return;
    }

    let Some(interception) = hir::interceptor_target(ctx.root()) else {
        return;
    };
    if interception.kind != InterceptionKind::Around {
        return;
    }

    let body = ctx.body();
    let calls_proceed = body.exprs_iter().any(|(_, expr)| {
        let Expr::Call { callee, .. } = expr else {
            return false;
        };
        matches!(body.expr_idx(*callee), Expr::Path(name) if hir::is_proceed_with_call(name.as_str()))
    });
    if calls_proceed {
        return;
    }

    let Some(range) = ctx.method_name_range() else {
        return;
    };
    let target = &interception.target;
    let message = format!(
        "Перехватчик «&Вместо(\"{target}\")» не вызывает «ПродолжитьВызов»: рассмотрите использование аннотации «&ИзменениеИКонтроль»"
    );
    if let Some(diagnostic) = crate::simple_hir_diagnostic(code, message, range, ctx) {
        acc.push(diagnostic);
    }
}

#[cfg(test)]
mod tests {
    use crate::test_utils::{
        check_body_diagnostic, check_body_diagnostic_with_config, check_with_config_xml,
        format_diags,
    };
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use expect_test::expect;

    #[test]
    fn around_without_proceed_with_call_is_reported() {
        let code = r#"&Вместо("Вычислить")
Функция Доп_Вычислить()
    Возврат 1;
КонецФункции"#;
        let diagnostics = check_body_diagnostic(code, super::check_body);
        expect![[r#"
            ChangeAndValidateInsteadOfAround @ 2:9..2:22
              message: Перехватчик «&Вместо("Вычислить")» не вызывает «ПродолжитьВызов»: рассмотрите использование аннотации «&ИзменениеИКонтроль»
              severity: Information"#]]
        .assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn around_with_proceed_with_call_is_clean() {
        let code = r#"&Вместо("Вычислить")
Функция Доп_Вычислить()
    Возврат ПродолжитьВызов();
КонецФункции"#;
        let diagnostics = check_body_diagnostic(code, super::check_body);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
    }

    #[test]
    fn english_instead_and_proceed_with_call() {
        let bad = r#"&Instead("Calculate")
Function Ext_Calculate()
    Return 1;
EndFunction"#;
        let diagnostics = check_body_diagnostic(bad, super::check_body);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code, DiagnosticCode::ChangeAndValidateInsteadOfAround);

        let good = r#"&Instead("Calculate")
Function Ext_Calculate()
    Return ProceedWithCall();
EndFunction"#;
        assert!(check_body_diagnostic(good, super::check_body).is_empty());
    }

    #[test]
    fn proceed_with_call_in_string_or_comment_does_not_suppress() {
        let code = r#"&Вместо("Вычислить")
Процедура Доп_Вычислить()
    // ПродолжитьВызов();
    Текст = "ПродолжитьВызов()";
КонецПроцедуры"#;
        let diagnostics = check_body_diagnostic(code, super::check_body);
        assert_eq!(diagnostics.len(), 1);
    }

    #[test]
    fn before_after_and_change_and_validate_are_ignored() {
        let code = r#"&Перед("Вычислить")
Процедура Доп_Перед()
КонецПроцедуры

&После("Вычислить")
Процедура Доп_После()
КонецПроцедуры

&ИзменениеИКонтроль("Вычислить")
Процедура Доп_Изменение()
КонецПроцедуры"#;
        assert!(check_body_diagnostic(code, super::check_body).is_empty());
    }

    #[test]
    fn excluded_below_8_3_16_compatibility_mode() {
        let code = r#"&Вместо("Вычислить")
Функция Доп_Вычислить()
    Возврат 1;
КонецФункции"#;
        let config_xml_8315 = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Configuration uuid="00000000-0000-0000-0000-000000000001">
        <Properties>
            <Name>Тест</Name>
            <CompatibilityMode>Version8_3_15</CompatibilityMode>
        </Properties>
    </Configuration>
</MetaDataObject>"#;
        let diagnostics: Vec<_> = check_with_config_xml(code, config_xml_8315, &[])
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::ChangeAndValidateInsteadOfAround)
            .collect();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");

        let config_xml_8316 = config_xml_8315.replace("Version8_3_15", "Version8_3_16");
        let diagnostics: Vec<_> = check_with_config_xml(code, &config_xml_8316, &[])
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::ChangeAndValidateInsteadOfAround)
            .collect();
        assert_eq!(diagnostics.len(), 1);
    }

    #[test]
    fn excluded_when_min_platform_version_below_8_3_16_even_with_newer_compat_mode() {
        use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
        use ide_db::RootDatabaseImpl;
        use vfs::{FileId, FileSet, VfsPath};

        let code = r#"&Вместо("Вычислить")
Функция Доп_Вычислить()
    Возврат 1;
КонецФункции"#;
        let mut db = RootDatabaseImpl::new();
        let file_id = FileId(0);
        let mut file_set = FileSet::default();
        file_set.insert(file_id, VfsPath::new("/test.bsl"));
        db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
        db.set_file_source_root(file_id, SourceRootId(0));
        db.set_file_text(file_id, code);
        db.set_compatibility_mode(Some("Version8_3_20".into()));
        db.set_min_platform_version(Some("8.3.15".into()));

        let provider = ide_db::SalsaProvider::new(&db, None);
        let config = DiagnosticsConfig::default();
        let ctx = crate::DiagnosticsContext::new(&config, file_id, &provider);
        let diags = crate::body::for_each_body_context(&ctx, super::check_body);
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn extension_inherits_base_configuration_compat_mode_below_8_3_16() {
        use test_fixture::CfeFixtureBuilder;

        let base_code = "Процедура Вычислить() Экспорт\nКонецПроцедуры\n";
        let ext_code =
            "&Вместо(\"Вычислить\")\nФункция Расш_Вычислить()\n    Возврат 1;\nКонецФункции\n";
        let mut builder = CfeFixtureBuilder::new("");
        builder
            .add_base_module("М", base_code)
            .add_extension("Расширение", "")
            .add_extension_module("Расширение", "М", ext_code);
        let fixture = builder.build();
        let diags: Vec<_> = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/М/Ext/Module.bsl",
            ext_code,
            fixture,
            &[],
            DiagnosticsConfig::all_enabled(),
            |fixture| {
                let cfg_path = fixture.root().join("Configuration.xml");
                let cfg = std::fs::read_to_string(&cfg_path).unwrap().replace(
                    "</Properties>",
                    "<CompatibilityMode>Version8_3_15</CompatibilityMode></Properties>",
                );
                std::fs::write(cfg_path, cfg).unwrap();
            },
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        )
        .into_iter()
        .filter(|d| d.code == DiagnosticCode::ChangeAndValidateInsteadOfAround)
        .collect();
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn disabled_rule_produces_nothing() {
        let code = r#"&Вместо("Вычислить")
Функция Доп_Вычислить()
    Возврат 1;
КонецФункции"#;
        let mut config = DiagnosticsConfig::default();
        config.disabled.push(DiagnosticCode::ChangeAndValidateInsteadOfAround);
        assert!(check_body_diagnostic_with_config(code, config, super::check_body).is_empty());
    }
}
