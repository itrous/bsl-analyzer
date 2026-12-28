use crate::define_metadata;
use crate::metadata::*;
use crate::AnalysisContext;
use crate::{Diagnostic, DiagnosticCode};
use ide_db::TextRange;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::Bsl,
    modules: &[bsl_metadata::ModuleType::CommonModule],
    minutes_to_fix: 5,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Design, MetadataTag::Unpredictable],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub fn from_hir(name: &str, range: TextRange, ctx: &AnalysisContext) -> Option<Diagnostic> {
    let code = DiagnosticCode::CommonModuleVariables;

    if ctx.is_disabled_with_metadata(code) {
        return None;
    }

    Some(Diagnostic {
        code,
        message: format!(
            "Не рекомендуется объявлять переменную уровня модуля '{name}' в общем модуле"
        ),
        severity: ctx.severity(code),
        range,
        tags: ctx.tags(code),
        fixes: vec![],
    })
}

#[cfg(test)]
mod tests {
    use crate::test_utils::{check_hir_diagnostic_with_fixtures, format_diags};
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use expect_test::expect;

    #[test]
    fn reports_module_level_variables_in_common_module() {
        let code = r#"Перем Счетчик;
Перем Состояние Экспорт;

Процедура Тест()
    Перем Локальная;
    Локальная = 1;
КонецПроцедуры
"#;
        let fixture = format!("//- /CommonModules/ОбщийМодуль/Ext/Module.bsl\n{code}");
        let diagnostics: Vec<_> = check_hir_diagnostic_with_fixtures(&fixture)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::CommonModuleVariables)
            .collect();

        expect![[r#"
            CommonModuleVariables @ 1:7..1:14
              message: Не рекомендуется объявлять переменную уровня модуля 'Счетчик' в общем модуле
              severity: Warning
            CommonModuleVariables @ 2:7..2:16
              message: Не рекомендуется объявлять переменную уровня модуля 'Состояние' в общем модуле
              severity: Warning"#]]
        .assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn reports_duplicate_declarations_across_preprocessor_branches() {
        let code = r#"#Если Сервер Тогда
Перем Состояние;
#Иначе
Перем Состояние;
#КонецЕсли
"#;
        let fixture = format!("//- /CommonModules/ОбщийМодуль/Ext/Module.bsl\n{code}");
        let diagnostics: Vec<_> = check_hir_diagnostic_with_fixtures(&fixture)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::CommonModuleVariables)
            .collect();

        expect![[r#"
            CommonModuleVariables @ 2:7..2:16
              message: Не рекомендуется объявлять переменную уровня модуля 'Состояние' в общем модуле
              severity: Warning
            CommonModuleVariables @ 4:7..4:16
              message: Не рекомендуется объявлять переменную уровня модуля 'Состояние' в общем модуле
              severity: Warning"#]]
        .assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn reports_english_var_declarations_in_common_module() {
        let code = "Var Counter;\n";
        let fixture = format!("//- /CommonModules/MyCommonModule/Ext/Module.bsl\n{code}");
        let diagnostics: Vec<_> = check_hir_diagnostic_with_fixtures(&fixture)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::CommonModuleVariables)
            .collect();

        expect![[r#"
            CommonModuleVariables @ 1:5..1:12
              message: Не рекомендуется объявлять переменную уровня модуля 'Counter' в общем модуле
              severity: Warning"#]]
        .assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn ignores_non_common_modules() {
        let code = "Перем Состояние;\n";
        for path in [
            "Documents/Заказ/Ext/ObjectModule.bsl",
            "Catalogs/Товары/Ext/ManagerModule.bsl",
            "Reports/Продажи/Forms/ФормаОтчета/Ext/Form/Module.bsl",
            "test.bsl",
        ] {
            let diagnostics = check_hir_diagnostic_with_fixtures(&format!("//- /{path}\n{code}"));
            let count = diagnostics
                .iter()
                .filter(|d| d.code == DiagnosticCode::CommonModuleVariables)
                .count();
            assert_eq!(count, 0, "{path}");
        }
    }

    #[test]
    fn respects_disabled_config() {
        use ide_db::base_db::{SourceDatabase, SourceRoot, SourceRootId};
        use ide_db::{RootDatabaseImpl, SalsaProvider};
        use test_fixture::Fixture;

        let fixture =
            Fixture::parse("//- /CommonModules/ОбщийМодуль/Ext/Module.bsl\nПерем Счетчик;\n");
        let mut db = RootDatabaseImpl::new();
        let mut file_set = vfs::FileSet::default();
        for (file_id, file) in &fixture.files {
            file_set.insert(*file_id, file.path.clone());
            db.set_file_text(*file_id, &file.content);
        }
        db.set_source_root(SourceRootId(0), SourceRoot::new_local(file_set));
        let file_id = fixture.first_file().expect("fixture file");
        db.set_file_source_root(file_id, SourceRootId(0));

        let mut config = DiagnosticsConfig::default();
        config.disabled.push(DiagnosticCode::CommonModuleVariables);
        let provider = SalsaProvider::new(&db, None);
        let ctx = crate::DiagnosticsContext::new(&config, file_id, &provider);

        let count = crate::diagnostics(&ctx)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::CommonModuleVariables)
            .count();
        assert_eq!(count, 0);
    }
}
