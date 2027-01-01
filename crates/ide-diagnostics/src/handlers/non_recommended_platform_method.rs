use crate::define_metadata;
use crate::metadata::*;
use crate::{BodyContext, Diagnostic, DiagnosticCode};
use hir::platform_facts::{self, Lookup};
use hir::{Expr, LocalRange};
use rustc_hash::FxHashSet;
use stdx::case::CaseExt;

use super::deprecated_platform_api;

const NON_RECOMMENDED_METHODS_PARAM: &str = "nonRecommendedMethods";

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Minor,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 5,
    activated_by_default: false,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Badpractice],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
    parameters: &[
        RuleParameter::text_list(NON_RECOMMENDED_METHODS_PARAM),
    ],
};

pub fn check_body(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    let code = DiagnosticCode::NonRecommendedPlatformMethod;

    if ctx.is_disabled_with_metadata(code) {
        return;
    }

    let Some(configured) = ctx.config.get_string_array(code, NON_RECOMMENDED_METHODS_PARAM) else {
        return;
    };
    if configured.is_empty() {
        return;
    }

    let configured_folded = build_configured_set(&configured);
    if configured_folded.is_empty() {
        return;
    }

    let platform_calls = ctx.policy_platform_global_calls();
    if platform_calls.is_empty() {
        return;
    }

    let body = ctx.body();
    let infer = ctx.infer();
    let dead_stmts: FxHashSet<_> = infer.dead_stmts().iter().copied().collect();
    let enclosing_stmt = (!dead_stmts.is_empty()).then(|| body.build_enclosing_stmt_index());
    let is_dead_expr = |callee: hir::ExprId| -> bool {
        enclosing_stmt.as_ref().is_some_and(|idx| {
            idx.get(callee.into_raw().into_u32() as usize)
                .copied()
                .flatten()
                .is_some_and(|stmt| dead_stmts.contains(&stmt))
        })
    };

    let source_map = ctx.source_map();
    let deprecated_enabled = !ctx.is_disabled_with_metadata(DiagnosticCode::DeprecatedPlatformApi);
    let get_form_enabled = !ctx.is_disabled_with_metadata(DiagnosticCode::GetFormMethod)
        && !ctx.is_ordinary_form_module();

    let mut matched_callees: Vec<(LocalRange, &str)> = Vec::new();
    for callee in platform_calls {
        if is_dead_expr(callee) {
            continue;
        }
        let Expr::Path(name) = body.expr(callee) else {
            continue;
        };
        let raw_name = name.as_str();
        if !matches_configured(raw_name, &configured_folded) {
            continue;
        }
        if is_covered_by_specialized_diagnostic(
            raw_name,
            deprecated_enabled,
            get_form_enabled,
            ctx.config,
        ) {
            continue;
        }
        let Some(range) = source_map.expr_range(callee) else {
            continue;
        };
        matched_callees.push((range, raw_name));
    }

    matched_callees.sort_by_key(|(range, _)| (range.start(), range.end()));
    for (range, raw_name) in matched_callees {
        let message = format!(
            "Использование глобального платформенного метода '{}' не рекомендуется политикой проекта",
            raw_name
        );
        if let Some(diag) = crate::simple_hir_diagnostic(code, message, range, ctx) {
            acc.push(diag);
        }
    }
}

fn build_configured_set(configured: &[String]) -> FxHashSet<String> {
    let mut set = FxHashSet::default();
    for raw in configured {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        set.insert(trimmed.fold_lower());
        if let Some((ru, en)) = platform_facts::global_function_names(trimmed) {
            if !ru.is_empty() {
                set.insert(ru.fold_lower());
            }
            if !en.is_empty() {
                set.insert(en.fold_lower());
            }
        }
    }
    set
}

fn matches_configured(call_name: &str, configured: &FxHashSet<String>) -> bool {
    if configured.contains(&call_name.fold_lower()) {
        return true;
    }
    platform_facts::global_function_names(call_name).is_some_and(|(ru, en)| {
        (!ru.is_empty() && configured.contains(&ru.fold_lower()))
            || (!en.is_empty() && configured.contains(&en.fold_lower()))
    })
}

fn is_covered_by_specialized_diagnostic(
    call_name: &str,
    deprecated_enabled: bool,
    get_form_enabled: bool,
    config: &crate::DiagnosticsConfig,
) -> bool {
    if deprecated_enabled
        && !deprecated_platform_api::is_excluded(config, call_name)
        && platform_facts::deprecated_entry(Lookup::global_method(call_name)).is_some()
    {
        return true;
    }
    if get_form_enabled
        && platform_facts::global_function_names(call_name)
            .is_some_and(|(_, en)| en.eq_ignore_ascii_case("GetForm"))
    {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use crate::test_utils::check_file_diagnostics_with_config;
    use crate::{DiagnosticCode, DiagnosticsConfig};

    fn config_with_methods(methods: &[&str]) -> DiagnosticsConfig {
        let mut cfg = DiagnosticsConfig::default();
        cfg.enabled.push(DiagnosticCode::NonRecommendedPlatformMethod);
        cfg.parameters.insert(
            DiagnosticCode::NonRecommendedPlatformMethod,
            serde_json::json!({ "nonRecommendedMethods": methods }),
        );
        cfg
    }

    fn non_recommended(code: &str, cfg: DiagnosticsConfig) -> Vec<crate::Diagnostic> {
        check_file_diagnostics_with_config(code, cfg)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::NonRecommendedPlatformMethod)
            .collect()
    }

    #[test]
    fn disabled_by_default_and_silent_when_list_empty() {
        let code = r#"
Процедура Тест()
    ПолучитьФайл("http://example.com");
КонецПроцедуры
"#;
        let default_diags: Vec<_> =
            check_file_diagnostics_with_config(code, DiagnosticsConfig::default())
                .into_iter()
                .filter(|d| d.code == DiagnosticCode::NonRecommendedPlatformMethod)
                .collect();
        assert!(default_diags.is_empty());
        assert!(non_recommended(code, config_with_methods(&[])).is_empty());
    }

    #[test]
    fn reports_bilingual_and_case_insensitive_platform_globals_only() {
        let code = r#"
Процедура Тест(Объект)
    ПолучитьФайл("http://example.com");
    GetFile("http://example.com");
    Объект.ПолучитьФайл("http://example.com");
КонецПроцедуры
"#;
        let diags = non_recommended(code, config_with_methods(&["получитьфайл"]));
        assert_eq!(diags.len(), 2, "got: {diags:#?}");

        let diags_en = non_recommended(code, config_with_methods(&["getfile"]));
        assert_eq!(diags_en.len(), 2, "got: {diags_en:#?}");
    }

    #[test]
    fn ignores_shadowed_local_procedure_and_deduplicates_specialized_diagnostics() {
        let shadowed = r#"
Процедура ПолучитьФайл(Адрес)
КонецПроцедуры

Процедура Тест()
    ПолучитьФайл("http://example.com");
КонецПроцедуры
"#;
        assert!(non_recommended(shadowed, config_with_methods(&["ПолучитьФайл"])).is_empty());

        let specialized = r#"
Процедура Тест()
    Д = ТекущаяДата();
    Ф = ПолучитьФорму("Справочник.Товары.ФормаСписка");
КонецПроцедуры
"#;
        assert!(non_recommended(
            specialized,
            config_with_methods(&["ТекущаяДата", "ПолучитьФорму"])
        )
        .is_empty());

        let mut cfg = config_with_methods(&["ТекущаяДата", "ПолучитьФорму"]);
        cfg.disabled.push(DiagnosticCode::DeprecatedPlatformApi);
        cfg.disabled.push(DiagnosticCode::GetFormMethod);
        assert_eq!(non_recommended(specialized, cfg).len(), 2);
    }

    #[test]
    fn ignores_dead_preproc_incomplete_workspace_and_extension_base_shadow_and_supports_catalog_only(
    ) {
        let dead = r#"
Процедура Тест()
    #Если Сервер И Не Сервер Тогда
        ПолучитьФайл("http://example.com");
    #КонецЕсли
КонецПроцедуры
"#;
        assert!(non_recommended(dead, config_with_methods(&["ПолучитьФайл"])).is_empty());

        // Catalog-only platform global without HBK signature
        let catalog_only = r#"
Процедура Тест()
    ПолучитьИнформациюОСетевыхАдаптерах();
КонецПроцедуры
"#;
        assert_eq!(
            non_recommended(
                catalog_only,
                config_with_methods(&["ПолучитьИнформациюОСетевыхАдаптерах"])
            )
            .len(),
            1
        );

        // Incomplete workspace load must not claim platform ownership
        {
            let (mut db, id) = crate::test_utils::create_test_db(
                "Процедура Тест()\n    ПолучитьФайл(\"x\");\nКонецПроцедуры",
            );
            db.set_workspace_load_complete(false);
            let diags = crate::file_diagnostics(&db, id, &config_with_methods(&["GetFile"]));
            assert!(
                !diags.iter().any(|d| d.code == DiagnosticCode::NonRecommendedPlatformMethod),
                "got: {diags:#?}"
            );
        }

        // Extension interceptor shadowed by base module's own `Функция Тип(Х)`
        let mut fixture = test_fixture::CfeFixtureBuilder::new("");
        fixture
            .add_base_module(
                "Caller",
                "Процедура Test() Экспорт\nКонецПроцедуры\nФункция Тип(Х)\nВозврат Х;\nКонецФункции",
            )
            .add_extension("Own", "");
        let diags = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            "&После(\"Test\")\nПроцедура Changed()\nОтвет = Тип(123);\nКонецПроцедуры",
            fixture.build(),
            &[],
            config_with_methods(&["Тип"]),
            |_| {},
            |db, ctx| {
                assert!(ide_db::weaving_target(db, ctx.file_id).is_some());
                crate::file_diagnostics(db, ctx.file_id, ctx.config)
            },
        );
        assert!(
            !diags.iter().any(|d| matches!(
                d.code,
                DiagnosticCode::WrongTypeFunctionUsage
                    | DiagnosticCode::NonRecommendedPlatformMethod
            )),
            "base module shadows Тип(): got {diags:#?}"
        );

        // Preprocessor-torn method header in ManagedApplicationModule shadows platform global
        let torn_src = "#Если ВнешнееСоединение Тогда\nФункция ДругойТест(А, Б)\n#Иначе\nФункция СтрНачинаетсяС(А, Б)\n#КонецЕсли\nВозврат Ложь;\nКонецФункции\nПроцедура Проба()\nОтвет = СтрНачинаетсяС(\"А\", \"А\");\nКонецПроцедуры";
        let torn_diags = crate::test_utils::check_cfe_at_with_db(
            "Ext/ManagedApplicationModule.bsl",
            torn_src,
            test_fixture::CfeFixtureBuilder::new("").build(),
            &[],
            config_with_methods(&["СтрНачинаетсяС"]),
            |_| {},
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        );
        assert!(
            !torn_diags.iter().any(|d| d.code == DiagnosticCode::NonRecommendedPlatformMethod),
            "torn preprocessor header must block platform ownership proof: {torn_diags:#?}"
        );
    }
}
