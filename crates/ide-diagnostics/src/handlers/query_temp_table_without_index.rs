use crate::define_metadata;
use crate::metadata::*;
use crate::utils::regex_cache::cached_regex;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsConfig, DiagnosticsContext};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Minor,
    scope: DiagnosticScope::All,
    modules: &[],
    minutes_to_fix: 5,
    activated_by_default: false,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Sql, MetadataTag::Performance],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
    parameters: &[
        RuleParameter::non_negative("maxTop"),
        RuleParameter::regex("excludeTableNamePattern"),
    ],
};

const DEFAULT_MAX_TOP: u32 = 1000;

pub(crate) fn dispatch(
    config: &DiagnosticsConfig,
    diag: &sdbl_hir::SdblDiagnostic,
    mapper: &crate::sdbl_utils::SdblPositionMapper,
    query_text: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let sdbl_hir::SdblDiagnostic::TempTableWithoutIndex { table_name, top, range } = diag else {
        return;
    };

    let code = DiagnosticCode::QueryTempTableWithoutIndex;
    let max_top = config
        .get_int(code, "maxTop")
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(DEFAULT_MAX_TOP);

    if let Some(top_value) = *top {
        if top_value < max_top {
            return;
        }
    }

    let exclude_pattern = config.get_string(code, "excludeTableNamePattern").unwrap_or("");
    if !exclude_pattern.is_empty() {
        let pattern = format!("(?i){exclude_pattern}");
        if let Some(re) = cached_regex(&pattern) {
            if re.is_match(table_name) {
                return;
            }
        }
    }

    crate::sdbl_utils::dispatch_simple(
        config,
        code,
        &sdbl_hir::temp_table_without_index_message(table_name),
        *range,
        mapper,
        query_text,
        diagnostics,
    );
}

pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    crate::sdbl_utils::collect_sdbl_via_dispatch(
        ctx,
        DiagnosticCode::QueryTempTableWithoutIndex,
        dispatch,
    )
}

#[cfg(test)]
mod tests {
    use crate::standalone_query::validate_query_text;
    use crate::test_utils::{check_file_diagnostics_with_config, format_diags};
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use expect_test::{expect, Expect};

    fn check_with_config(config: &DiagnosticsConfig, query: &str, expected: Expect) {
        let diagnostics: Vec<_> = validate_query_text(config, None, query)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::QueryTempTableWithoutIndex)
            .collect();
        expected.assert_eq(&format_diags(query, &diagnostics));
    }

    #[test]
    fn disabled_by_default() {
        let code = r#"
Процедура Тест()
    Запрос = Новый Запрос;
    Запрос.Текст = "ВЫБРАТЬ Т.Код КАК Код ПОМЕСТИТЬ ВТДанные ИЗ Справочник.Товары КАК Т";
КонецПроцедуры
"#;
        let diags = check_file_diagnostics_with_config(code, DiagnosticsConfig::default());
        assert!(
            diags.iter().all(|d| d.code != DiagnosticCode::QueryTempTableWithoutIndex),
            "must stay off by default, got {diags:?}"
        );
    }

    #[test]
    fn fires_without_index_and_silent_with_index_ru_and_en() {
        let config = DiagnosticsConfig::all_enabled();
        check_with_config(
            &config,
            "ВЫБРАТЬ Т.Код КАК Код ПОМЕСТИТЬ ВТДанные ИЗ Справочник.Товары КАК Т",
            expect![[r#"
                QueryTempTableWithoutIndex @ 1:33..1:41
                  message: Временная таблица «ВТДанные» создаётся без индекса: добавьте «ИНДЕКСИРОВАТЬ ПО» по полям соединения и отбора
                  severity: Information"#]],
        );
        check_with_config(
            &config,
            "SELECT T.Code AS Code INTO TempData FROM Catalog.Items AS T",
            expect![[r#"
                QueryTempTableWithoutIndex @ 1:28..1:36
                  message: Временная таблица «TempData» создаётся без индекса: добавьте «ИНДЕКСИРОВАТЬ ПО» по полям соединения и отбора
                  severity: Information"#]],
        );
        check_with_config(
            &config,
            "ВЫБРАТЬ Т.Код КАК Код ПОМЕСТИТЬ ВТДанные ИЗ Справочник.Товары КАК Т ИНДЕКСИРОВАТЬ ПО Код",
            expect![[r#""#]],
        );
        check_with_config(
            &config,
            "SELECT T.Code AS Code INTO TempData FROM Catalog.Items AS T INDEX BY Code",
            expect![[r#""#]],
        );
    }

    #[test]
    fn respects_max_top_boundary_and_union_index() {
        let config = DiagnosticsConfig::all_enabled();
        check_with_config(
            &config,
            "ВЫБРАТЬ ПЕРВЫЕ 999 Т.Код КАК Код ПОМЕСТИТЬ ВТДанные ИЗ Справочник.Товары КАК Т",
            expect![[r#""#]],
        );
        check_with_config(
            &config,
            "ВЫБРАТЬ ПЕРВЫЕ 1000 Т.Код КАК Код ПОМЕСТИТЬ ВТДанные ИЗ Справочник.Товары КАК Т",
            expect![[r#"
                QueryTempTableWithoutIndex @ 1:45..1:53
                  message: Временная таблица «ВТДанные» создаётся без индекса: добавьте «ИНДЕКСИРОВАТЬ ПО» по полям соединения и отбора
                  severity: Information"#]],
        );
        check_with_config(
            &config,
            "ВЫБРАТЬ Т.Код КАК Код ПОМЕСТИТЬ ВТДанные ИЗ Справочник.Товары КАК Т ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ Т2.Код ИЗ Справочник.Услуги КАК Т2 ИНДЕКСИРОВАТЬ ПО Код",
            expect![[r#""#]],
        );
    }

    #[test]
    fn respects_exclude_pattern_and_custom_max_top() {
        let mut config = DiagnosticsConfig::all_enabled();
        config.parameters.insert(
            DiagnosticCode::QueryTempTableWithoutIndex,
            serde_json::json!({
                "maxTop": 50,
                "excludeTableNamePattern": "^ВТ_Настройки$"
            }),
        );
        check_with_config(
            &config,
            "ВЫБРАТЬ Т.Код КАК Код ПОМЕСТИТЬ ВТ_Настройки ИЗ Справочник.Товары КАК Т",
            expect![[r#""#]],
        );
        check_with_config(
            &config,
            "ВЫБРАТЬ ПЕРВЫЕ 49 Т.Код КАК Код ПОМЕСТИТЬ ВТДанные ИЗ Справочник.Товары КАК Т",
            expect![[r#""#]],
        );
        check_with_config(
            &config,
            "ВЫБРАТЬ ПЕРВЫЕ 50 Т.Код КАК Код ПОМЕСТИТЬ ВТДанные ИЗ Справочник.Товары КАК Т",
            expect![[r#"
                QueryTempTableWithoutIndex @ 1:43..1:51
                  message: Временная таблица «ВТДанные» создаётся без индекса: добавьте «ИНДЕКСИРОВАТЬ ПО» по полям соединения и отбора
                  severity: Information"#]],
        );
    }

    #[test]
    fn silent_on_parameterized_top_and_invalid_regex_is_flagged_by_config() {
        let config = DiagnosticsConfig::all_enabled();
        check_with_config(
            &config,
            "ВЫБРАТЬ ПЕРВЫЕ &Количество Т.Код КАК Код ПОМЕСТИТЬ ВТДанные ИЗ Справочник.Товары КАК Т",
            expect![[r#""#]],
        );
        // An unbounded sibling branch in `UNION ALL` still requires an index even if another
        // branch has `TOP &N`, and known literal branches already reaching `maxTop` still fire.
        check_with_config(
            &config,
            "SELECT T.Code AS Code INTO TempData FROM Catalog.Items AS T UNION ALL SELECT TOP &N S.Code AS Code FROM Catalog.Services AS S",
            expect![[r#"
                QueryTempTableWithoutIndex @ 1:28..1:36
                  message: Временная таблица «TempData» создаётся без индекса: добавьте «ИНДЕКСИРОВАТЬ ПО» по полям соединения и отбора
                  severity: Information"#]],
        );
        check_with_config(
            &config,
            "SELECT TOP 1000 T.Code AS Code INTO TempData FROM Catalog.Items AS T UNION ALL SELECT TOP &N S.Code AS Code FROM Catalog.Services AS S",
            expect![[r#"
                QueryTempTableWithoutIndex @ 1:37..1:45
                  message: Временная таблица «TempData» создаётся без индекса: добавьте «ИНДЕКСИРОВАТЬ ПО» по полям соединения и отбора
                  severity: Information"#]],
        );
        check_with_config(
            &config,
            "SELECT TOP 500 T.Code AS Code INTO TempData FROM Catalog.Items AS T UNION ALL SELECT TOP &N S.Code AS Code FROM Catalog.Services AS S",
            expect![[r#""#]],
        );
        assert!(DiagnosticsConfig::ignores_parameters(&serde_json::json!({
            "parameters": {
                "QueryTempTableWithoutIndex": {
                    "excludeTableNamePattern": "["
                }
            }
        })));
    }
}
