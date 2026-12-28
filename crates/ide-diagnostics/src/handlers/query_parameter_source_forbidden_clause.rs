use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsConfig, DiagnosticsContext};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Critical,
    scope: DiagnosticScope::All,
    modules: &[],
    minutes_to_fix: 10,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Sql, MetadataTag::Error],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

/// Whether a direct `СтрЗаменить(template, search, replacement)` targets every external source's
/// leading `&` (with a replacement that does not stay an external `&Param`) or overlaps the
/// forbidden clause keyword.
// shortcut: conservative structural check without re-parsing substituted SDBL; self-rewrites
// (`Запрос.Текст = СтрЗаменить(Запрос.Текст, ...)`) are handled via `verdict_depends_on_names`.
pub(crate) fn substitution_targets_source_or_clause(
    query_text: &str,
    source_ranges: &[syntax::TextRange],
    clause_keyword_range: syntax::TextRange,
    search: &str,
    replacement: Option<&str>,
) -> bool {
    if search.is_empty() || replacement == Some(search) {
        return false;
    }
    let covers_byte = |byte_offset: usize| {
        query_text
            .match_indices(search)
            .any(|(start, _)| start <= byte_offset && byte_offset < start + search.len())
    };
    let kw_start = usize::from(clause_keyword_range.start());
    let kw_end = usize::from(clause_keyword_range.end());
    let touches_clause = query_text
        .match_indices(search)
        .any(|(start, _)| start < kw_end && kw_start < start + search.len());
    if touches_clause {
        return true;
    }
    if replacement.is_some_and(|r| r.trim_start().starts_with('&')) {
        return false;
    }
    !source_ranges.is_empty() && source_ranges.iter().all(|sr| covers_byte(usize::from(sr.start())))
}

pub(crate) fn dispatch(
    config: &DiagnosticsConfig,
    diag: &sdbl_hir::SdblDiagnostic,
    mapper: &crate::sdbl_utils::SdblPositionMapper,
    query_text: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    if let sdbl_hir::SdblDiagnostic::ParameterSourceForbiddenClause {
        parameter_name,
        clause,
        range,
        ..
    } = diag
    {
        crate::sdbl_utils::dispatch_simple(
            config,
            DiagnosticCode::QueryParameterSourceForbiddenClause,
            &sdbl_hir::parameter_source_forbidden_clause_message(parameter_name, *clause),
            *range,
            mapper,
            query_text,
            diagnostics,
        );
    }
}

pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    crate::sdbl_utils::collect_sdbl_via_dispatch(
        ctx,
        DiagnosticCode::QueryParameterSourceForbiddenClause,
        dispatch,
    )
}

#[cfg(test)]
mod tests {
    use crate::standalone_query::validate_query_text;
    use crate::test_utils::{check_diagnostics_snapshot_for, format_diags};
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use expect_test::{expect, Expect};

    fn check_query(query: &str, expected: Expect) {
        let config = DiagnosticsConfig::all_enabled();
        let diagnostics: Vec<_> = validate_query_text(&config, None, query)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::QueryParameterSourceForbiddenClause)
            .collect();
        expected.assert_eq(&format_diags(query, &diagnostics));
    }

    #[test]
    fn fires_on_group_by_with_parameter_source_into() {
        let code = r#"
Процедура Тест(Товары)
    Запрос = Новый Запрос;
    Запрос.Текст =
    "ВЫБРАТЬ
    |   Блоки.Номенклатура КАК СистемныйБлок,
    |   СУММА(Блоки.Количество) КАК Количество
    |ПОМЕСТИТЬ ВтБлоки
    |ИЗ
    |   &Блоки КАК Блоки
    |СГРУППИРОВАТЬ ПО
    |   Блоки.Номенклатура";
    Запрос.УстановитьПараметр("Блоки", Товары.Выгрузить());
    Запрос.Выполнить();
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::QueryParameterSourceForbiddenClause,
            expect![[r#"
                QueryParameterSourceForbiddenClause @ 11:6..11:22
                  message: Предложение «СГРУППИРОВАТЬ» нельзя использовать в запросе, который помещает во временную таблицу внешний источник &Блоки: поместите данные во временную таблицу без «СГРУППИРОВАТЬ» и выполните обработку следующим запросом пакета
                  severity: Critical"#]],
        );
    }

    #[test]
    fn fires_on_having_and_for_update_in_russian_and_english() {
        check_query(
            "ВЫБРАТЬ Т.Код КАК Код, СУММА(Т.Сумма) КАК Сумма ПОМЕСТИТЬ ВТ ИЗ &Таблица КАК Т СГРУППИРОВАТЬ ПО Т.Код ИМЕЮЩИЕ СУММА(Т.Сумма) > 0 ДЛЯ ИЗМЕНЕНИЯ",
            expect![[r#"
                QueryParameterSourceForbiddenClause @ 1:80..1:96
                  message: Предложение «СГРУППИРОВАТЬ» нельзя использовать в запросе, который помещает во временную таблицу внешний источник &Таблица: поместите данные во временную таблицу без «СГРУППИРОВАТЬ» и выполните обработку следующим запросом пакета
                  severity: Critical
                QueryParameterSourceForbiddenClause @ 1:103..1:110
                  message: Предложение «ИМЕЮЩИЕ» нельзя использовать в запросе, который помещает во временную таблицу внешний источник &Таблица: поместите данные во временную таблицу без «ИМЕЮЩИЕ» и выполните обработку следующим запросом пакета
                  severity: Critical
                QueryParameterSourceForbiddenClause @ 1:130..1:143
                  message: Предложение «ДЛЯ ИЗМЕНЕНИЯ» нельзя использовать в запросе, который помещает во временную таблицу внешний источник &Таблица: поместите данные во временную таблицу без «ДЛЯ ИЗМЕНЕНИЯ» и выполните обработку следующим запросом пакета
                  severity: Critical"#]],
        );

        check_query(
            "SELECT T.Code AS Code, SUM(T.Amount) AS Amount INTO Temp FROM &Items AS T GROUP BY T.Code HAVING SUM(T.Amount) > 0 FOR UPDATE",
            expect![[r#"
                QueryParameterSourceForbiddenClause @ 1:75..1:83
                  message: Предложение «СГРУППИРОВАТЬ» нельзя использовать в запросе, который помещает во временную таблицу внешний источник &Items: поместите данные во временную таблицу без «СГРУППИРОВАТЬ» и выполните обработку следующим запросом пакета
                  severity: Critical
                QueryParameterSourceForbiddenClause @ 1:91..1:97
                  message: Предложение «ИМЕЮЩИЕ» нельзя использовать в запросе, который помещает во временную таблицу внешний источник &Items: поместите данные во временную таблицу без «ИМЕЮЩИЕ» и выполните обработку следующим запросом пакета
                  severity: Critical
                QueryParameterSourceForbiddenClause @ 1:116..1:126
                  message: Предложение «ДЛЯ ИЗМЕНЕНИЯ» нельзя использовать в запросе, который помещает во временную таблицу внешний источник &Items: поместите данные во временную таблицу без «ДЛЯ ИЗМЕНЕНИЯ» и выполните обработку следующим запросом пакета
                  severity: Critical"#]],
        );
    }

    #[test]
    fn silent_on_two_step_batch_and_regular_tables() {
        check_query(
            "ВЫБРАТЬ Б.Номенклатура КАК Номенклатура, Б.Количество КАК Количество ПОМЕСТИТЬ ВтБлоки ИЗ &Блоки КАК Б;\nВЫБРАТЬ Б.Номенклатура КАК Номенклатура, СУММА(Б.Количество) КАК Количество ПОМЕСТИТЬ ВтИтог ИЗ ВтБлоки КАК Б СГРУППИРОВАТЬ ПО Б.Номенклатура",
            expect![[r#""#]],
        );

        check_query(
            "ВЫБРАТЬ Т.Номенклатура КАК Номенклатура, СУММА(Т.Количество) КАК Количество ПОМЕСТИТЬ ВтТовары ИЗ Документ.Заказ.Товары КАК Т СГРУППИРОВАТЬ ПО Т.Номенклатура",
            expect![[r#""#]],
        );
    }

    #[test]
    fn silent_when_statement_has_no_into() {
        check_query(
            "ВЫБРАТЬ Б.Номенклатура КАК Номенклатура, СУММА(Б.Количество) КАК Количество ИЗ &Блоки КАК Б СГРУППИРОВАТЬ ПО Б.Номенклатура",
            expect![[r#""#]],
        );
    }

    #[test]
    fn fires_on_group_by_in_other_union_member() {
        check_query(
            "ВЫБРАТЬ Т.Код КАК Код ПОМЕСТИТЬ ВТ ИЗ &Таблица КАК Т ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ Т2.Код КАК Код ИЗ Справочник.Товары КАК Т2 СГРУППИРОВАТЬ ПО Т2.Код",
            expect![[r#"
                QueryParameterSourceForbiddenClause @ 1:120..1:136
                  message: Предложение «СГРУППИРОВАТЬ» нельзя использовать в запросе, который помещает во временную таблицу внешний источник &Таблица: поместите данные во временную таблицу без «СГРУППИРОВАТЬ» и выполните обработку следующим запросом пакета
                  severity: Critical"#]],
        );
    }

    #[test]
    fn silent_on_str_replace_template_in_bsl() {
        let code = r#"
Процедура Тест()
    Запрос = Новый Запрос;
    Запрос.Текст = СтрЗаменить("ВЫБРАТЬ Т.Код КАК Код ПОМЕСТИТЬ ВТ ИЗ &Источник КАК Т СГРУППИРОВАТЬ ПО Т.Код", "&Источник", "Справочник.Товары");
    Запрос.Выполнить();
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::QueryParameterSourceForbiddenClause,
            expect![[r#""#]],
        );
        // Direct handler `check` must apply the same template exclusion as the full runner.
        assert!(crate::test_utils::check_ast_diagnostic(code, super::check).is_empty());

        // Replacing a wider fragment covering the external source (`ИЗ &Источник`).
        let wider = r#"
Процедура Тест()
    Запрос = Новый Запрос;
    Запрос.Текст = СтрЗаменить("ВЫБРАТЬ Т.Код КАК Код ПОМЕСТИТЬ ВТ ИЗ &Источник КАК Т СГРУППИРОВАТЬ ПО Т.Код", "ИЗ &Источник", "ИЗ Справочник.Товары");
    Запрос.Выполнить();
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            wider,
            DiagnosticCode::QueryParameterSourceForbiddenClause,
            expect![[r#""#]],
        );

        let via_var = r#"
Процедура Тест()
    Шаблон = "ВЫБРАТЬ Т.Код КАК Код ПОМЕСТИТЬ ВТ ИЗ &Источник КАК Т СГРУППИРОВАТЬ ПО Т.Код";
    Запрос = Новый Запрос;
    Запрос.Текст = СтрЗаменить(Шаблон, "&Источник", "Справочник.Товары");
    Запрос.Выполнить();
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            via_var,
            DiagnosticCode::QueryParameterSourceForbiddenClause,
            expect![[r#""#]],
        );
    }

    #[test]
    fn fires_when_str_replace_does_not_remove_violation() {
        // Renaming one external parameter to another preserves the violation.
        let rename_param = r#"
Процедура Тест(Данные)
    Запрос = Новый Запрос;
    Запрос.Текст = СтрЗаменить("ВЫБРАТЬ Т.Код КАК Код ПОМЕСТИТЬ ВТ ИЗ &Источник КАК Т СГРУППИРОВАТЬ ПО Т.Код", "&Источник", "&Данные");
    Запрос.УстановитьПараметр("Данные", Данные);
    Запрос.Выполнить();
КонецПроцедуры
"#;
        assert_eq!(
            crate::test_utils::check_diagnostics_for(
                rename_param,
                DiagnosticCode::QueryParameterSourceForbiddenClause,
            )
            .len(),
            1
        );

        // Unrelated replacement containing substring `group` must not silence the error.
        let unrelated_group = r#"
Процедура Тест()
    Запрос = Новый Запрос;
    Запрос.Текст = СтрЗаменить("ВЫБРАТЬ Т.Код КАК Код ПОМЕСТИТЬ ВТ ИЗ &Таблица КАК Т ГДЕ Т.Сумма > &Group СГРУППИРОВАТЬ ПО Т.Код", "&Group", "0");
    Запрос.Выполнить();
КонецПроцедуры
"#;
        assert_eq!(
            crate::test_utils::check_diagnostics_for(
                unrelated_group,
                DiagnosticCode::QueryParameterSourceForbiddenClause,
            )
            .len(),
            1
        );

        // `СтрЗаменить` is case-sensitive: wrong case does not replace `&Источник`.
        let wrong_case = r#"
Процедура Тест()
    Запрос = Новый Запрос;
    Запрос.Текст = СтрЗаменить("ВЫБРАТЬ Т.Код КАК Код ПОМЕСТИТЬ ВТ ИЗ &Источник КАК Т СГРУППИРОВАТЬ ПО Т.Код", "&источник", "Справочник.Товары");
    Запрос.Выполнить();
КонецПроцедуры
"#;
        assert_eq!(
            crate::test_utils::check_diagnostics_for(
                wrong_case,
                DiagnosticCode::QueryParameterSourceForbiddenClause,
            )
            .len(),
            1
        );

        // Rewritten query templates (`Запрос.Текст = СтрЗаменить(Запрос.Текст, ...)`,
        // `Новый Запрос("...")`, `.Text`, benign `УстановитьПараметр`, chained rewrites) are
        // suppressed consistently via `verdict_depends_on_names` / `is_rewritten_from_itself`.
        let self_fix = r#"
Процедура Тест()
    Запрос = Новый Запрос;
    Запрос.Текст = "ВЫБРАТЬ Т.Код КАК Код ПОМЕСТИТЬ ВТ ИЗ &Источник КАК Т СГРУППИРОВАТЬ ПО Т.Код";
    Запрос.Текст = СтрЗаменить(Запрос.Текст, "&Источник", "Справочник.Товары");
    Запрос.Выполнить();
КонецПроцедуры
"#;
        assert!(crate::test_utils::check_diagnostics_for(
            self_fix,
            DiagnosticCode::QueryParameterSourceForbiddenClause,
        )
        .is_empty());

        // Constructor `Новый Запрос("...")`, `.Text` spelling, benign `УстановитьПараметр`,
        // and sequential self-rewrite chains before execution are all recognized.
        let ctor_fix = r#"
Процедура Тест()
    Запрос = Новый Запрос("ВЫБРАТЬ Т.Код КАК Код ПОМЕСТИТЬ ВТ ИЗ &Источник КАК Т СГРУППИРОВАТЬ ПО Т.Код");
    Запрос.УстановитьПараметр("П", 1);
    Запрос.Text = СтрЗаменить(Запрос.Text, "&Источник", "Справочник.Товары");
    Запрос.Выполнить();
КонецПроцедуры
"#;
        assert!(crate::test_utils::check_diagnostics_for(
            ctor_fix,
            DiagnosticCode::QueryParameterSourceForbiddenClause,
        )
        .is_empty());

        let chained_fix = r#"
Процедура Тест()
    Запрос = Новый Запрос;
    Запрос.Текст = "ВЫБРАТЬ Т.Код КАК Код ПОМЕСТИТЬ ВТШаблон ИЗ &Источник КАК Т СГРУППИРОВАТЬ ПО Т.Код";
    Запрос.Текст = СтрЗаменить(Запрос.Текст, "ВТШаблон", "ВТТовары");
    Запрос.Текст = СтрЗаменить(Запрос.Текст, "&Источник", "Справочник.Товары");
    Запрос.Выполнить();
КонецПроцедуры
"#;
        assert!(crate::test_utils::check_diagnostics_for(
            chained_fix,
            DiagnosticCode::QueryParameterSourceForbiddenClause,
        )
        .is_empty());

        // Dynamic suffix replacement keeps the leading `&`, so the source stays external.
        let suffix_replace = r#"
Процедура Тест(Флаг, Данные)
    Запрос = Новый Запрос;
    Запрос.Текст = СтрЗаменить("ВЫБРАТЬ Т.Код КАК Код ПОМЕСТИТЬ ВТ ИЗ &ДанныеМетка КАК Т СГРУППИРОВАТЬ ПО Т.Код", "Метка", ?(Флаг, "А", "Б"));
    Запрос.УстановитьПараметр(?(Флаг, "ДанныеА", "ДанныеБ"), Данные);
    Запрос.Выполнить();
КонецПроцедуры
"#;
        assert_eq!(
            crate::test_utils::check_diagnostics_for(
                suffix_replace,
                DiagnosticCode::QueryParameterSourceForbiddenClause,
            )
            .len(),
            1
        );

        // Multi-statement batch: clearing statement 1 must not hide statement 2, which still
        // has another external source `&Другие` in its UNION branch.
        let batch_partial = r#"
Процедура Тест(Другие)
    Запрос = Новый Запрос;
    Запрос.Текст = СтрЗаменить("ВЫБРАТЬ Т.Код КАК Код ПОМЕСТИТЬ ВТ1 ИЗ &Источник КАК Т СГРУППИРОВАТЬ ПО Т.Код; ВЫБРАТЬ Т.Код КАК Код ПОМЕСТИТЬ ВТ2 ИЗ &Источник КАК Т СГРУППИРОВАТЬ ПО Т.Код ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ Д.Код КАК Код ИЗ &Другие КАК Д", "ИЗ &Источник", "ИЗ Справочник.Товары");
    Запрос.УстановитьПараметр("Другие", Другие);
    Запрос.Выполнить();
КонецПроцедуры
"#;
        assert_eq!(
            crate::test_utils::check_diagnostics_for(
                batch_partial,
                DiagnosticCode::QueryParameterSourceForbiddenClause,
            )
            .len(),
            1
        );
    }
}
