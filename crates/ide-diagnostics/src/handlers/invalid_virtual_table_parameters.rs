use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsConfig, DiagnosticsContext};
use sdbl_hir;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Blocker,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 5,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Error, MetadataTag::Sql],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub(crate) fn dispatch(
    config: &DiagnosticsConfig,
    diag: &sdbl_hir::SdblDiagnostic,
    mapper: &crate::sdbl_utils::SdblPositionMapper,
    query_text: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    if let sdbl_hir::SdblDiagnostic::InvalidVirtualTableParameters { table_name, problem, range } =
        diag
    {
        let code = DiagnosticCode::InvalidVirtualTableParameters;
        diagnostics.push(Diagnostic {
            code,
            message: sdbl_hir::invalid_virtual_table_parameters_message(table_name, problem),
            severity: config.severity(code),
            range: mapper.map_range(*range, query_text),
            tags: config.tags(code),
            fixes: vec![],
        });
    }
}

pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    crate::sdbl_utils::collect_sdbl_via_dispatch(
        ctx,
        DiagnosticCode::InvalidVirtualTableParameters,
        dispatch,
    )
}

#[cfg(test)]
mod tests {
    use crate::standalone_query::validate_query_text;
    use crate::test_utils::format_diags;
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use expect_test::{expect, Expect};

    /// The parameter lists are fixed by the register KIND, which the query text names, so the
    /// rule needs no metadata: it is checked here without a resolver on purpose.
    fn check(query: &str, expected: Expect) {
        let config = DiagnosticsConfig::all_enabled();
        let diagnostics: Vec<_> = validate_query_text(&config, None, query)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::InvalidVirtualTableParameters)
            .collect();
        expected.assert_eq(&format_diags(query, &diagnostics));
    }

    #[test]
    fn a_condition_split_by_a_comma_overflows_the_parameter_list() {
        check(
            "ВЫБРАТЬ Т.Ресурс1Остаток КАК Ресурс1Остаток ИЗ РегистрБухгалтерии.Бухгалтерия1.Остатки(&Период, Счет = &Счет, , Субконто1 = &Значение1, Субконто2 = &Значение2) КАК Т",
            expect![[r#"
                InvalidVirtualTableParameters @ 1:137..1:159
                  message: Неверные параметры виртуальной таблицы "РегистрБухгалтерии.Бухгалтерия1.Остатки": передано 5, а у таблицы 4 (Период, УсловиеСчета, Субконто, Условие). Условия внутри одного параметра соединяются через И, а не запятой
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn an_account_condition_in_the_ext_dimension_slot_is_a_condition_where_a_value_goes() {
        check(
            "ВЫБРАТЬ Т.Ресурс1Остаток КАК Ресурс1Остаток ИЗ РегистрБухгалтерии.Бухгалтерия1.Остатки(&Период, , Счет = &Счет, ) КАК Т",
            expect![[r#"
                InvalidVirtualTableParameters @ 1:99..1:111
                  message: Неверные параметры виртуальной таблицы "РегистрБухгалтерии.Бухгалтерия1.Остатки": в параметр 3 (Субконто) передано условие, а он принимает значение. Проверьте позицию аргумента: параметры читаются строго по порядку
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn a_parenthesized_condition_in_a_value_slot_is_still_a_condition() {
        check(
            "ВЫБРАТЬ Т.Ресурс1Остаток КАК Ресурс1Остаток ИЗ РегистрБухгалтерии.Бухгалтерия1.Остатки(&Период, Счет = &Счет, (Субконто1 = &Значение), ) КАК Т",
            expect![[r#"
                InvalidVirtualTableParameters @ 1:111..1:134
                  message: Неверные параметры виртуальной таблицы "РегистрБухгалтерии.Бухгалтерия1.Остатки": в параметр 3 (Субконто) передано условие, а он принимает значение. Проверьте позицию аргумента: параметры читаются строго по порядку
                  severity: Blocker"#]],
        );
        check(
            "ВЫБРАТЬ Т.Ресурс1Остаток КАК Ресурс1Остаток ИЗ РегистрБухгалтерии.Бухгалтерия1.Остатки(&Период, Счет = &Счет, (Субконто1 В (&Значение)), ) КАК Т",
            expect![[r#"
                InvalidVirtualTableParameters @ 1:111..1:136
                  message: Неверные параметры виртуальной таблицы "РегистрБухгалтерии.Бухгалтерия1.Остатки": в параметр 3 (Субконто) передано условие, а он принимает значение. Проверьте позицию аргумента: параметры читаются строго по порядку
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn a_hierarchy_or_refs_predicate_in_a_value_slot_is_still_a_condition() {
        check(
            "ВЫБРАТЬ Т.Ресурс1Остаток КАК Ресурс1Остаток ИЗ РегистрБухгалтерии.Бухгалтерия1.Остатки(&Период, Счет = &Счет, Субконто1 В ИЕРАРХИИ (&Значение), ) КАК Т",
            expect![[r#"
                InvalidVirtualTableParameters @ 1:111..1:143
                  message: Неверные параметры виртуальной таблицы "РегистрБухгалтерии.Бухгалтерия1.Остатки": в параметр 3 (Субконто) передано условие, а он принимает значение. Проверьте позицию аргумента: параметры читаются строго по порядку
                  severity: Blocker"#]],
        );
        check(
            "ВЫБРАТЬ Т.Ресурс1Остаток КАК Ресурс1Остаток ИЗ РегистрБухгалтерии.Бухгалтерия1.Остатки(&Период, Счет = &Счет, Субконто1 ССЫЛКА Справочник.Товары, ) КАК Т",
            expect![[r#"
                InvalidVirtualTableParameters @ 1:111..1:145
                  message: Неверные параметры виртуальной таблицы "РегистрБухгалтерии.Бухгалтерия1.Остатки": в параметр 3 (Субконто) передано условие, а он принимает значение. Проверьте позицию аргумента: параметры читаются строго по порядку
                  severity: Blocker"#]],
        );
    }

    #[test]
    fn a_well_formed_call_is_silent() {
        check(
            "ВЫБРАТЬ Т.Ресурс1Остаток КАК Ресурс1Остаток ИЗ РегистрБухгалтерии.Бухгалтерия1.Остатки(&Период, Счет = &Счет, , Субконто1 = &Значение1 И Субконто2 = &Значение2) КАК Т",
            expect![[r#""#]],
        );
        check(
            "ВЫБРАТЬ Т.Ресурс1Оборот КАК К ИЗ РегистрНакопления.Остатки1.Обороты(&Начало, &Конец, Месяц, Измерение1 = &Значение1) КАК Т",
            expect![[r#""#]],
        );
        check(
            "ВЫБРАТЬ Т.Период КАК П ИЗ РегистрБухгалтерии.Бухгалтерия1.ДвиженияССубконто(&Начало, &Конец, Регистратор = &Документ, , ) КАК Т",
            expect![[r#""#]],
        );
        check(
            "ВЫБРАТЬ Т.Ресурс1Остаток КАК Ресурс1Остаток ИЗ РегистрБухгалтерии.Бухгалтерия1.Остатки((&Период), Счет = &Счет, , ) КАК Т",
            expect![[r#""#]],
        );
    }

    #[test]
    fn the_same_suffix_on_a_stored_table_is_not_a_virtual_table_call() {
        check("ВЫБРАТЬ Т.Реквизит1 КАК Н ИЗ Документ.Документ1.Остатки КАК Т", expect![[r#""#]]);
    }

    fn accounting_config(max_ext_dimensions: Option<u32>) -> bsl_metadata::Configuration {
        use bsl_metadata::{Configuration, MdoType, MetadataObject, Register};

        let mut cfg = Configuration::new("Тест");
        let mut coa = MetadataObject::new(MdoType::ChartOfAccounts, "Управленческий");
        coa.set_max_ext_dimension_count(max_ext_dimensions);
        cfg.add_metadata_object(coa);

        let reg = Register::builder()
            .name("Управленческий")
            .mdo_type(MdoType::AccountingRegister)
            .chart_of_accounts(Some("Управленческий".into()))
            .build();
        cfg.add_register(reg);
        cfg
    }

    fn check_with_resolver(
        resolver: &dyn bsl_metadata::QueryMetadataResolver,
        query: &str,
        expected: Expect,
    ) {
        let config = DiagnosticsConfig::all_enabled();
        let diagnostics: Vec<_> = validate_query_text(&config, Some(resolver), query)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::InvalidVirtualTableParameters)
            .collect();
        expected.assert_eq(&format_diags(query, &diagnostics));
    }

    #[test]
    fn accounting_register_without_ext_dimensions_omits_subconto_slots() {
        let cfg = accounting_config(Some(0));

        check_with_resolver(
            &cfg,
            "ВЫБРАТЬ О.СуммаОстаток КАК Сумма ИЗ РегистрБухгалтерии.Управленческий.Остатки(&Момент, Счет = &Счет, , Склад = &Склад) КАК О",
            expect![[r#"
                InvalidVirtualTableParameters @ 1:104..1:118
                  message: Неверные параметры виртуальной таблицы "РегистрБухгалтерии.Управленческий.Остатки": передано 4, а у таблицы 3 (Период, УсловиеСчета, Условие). Условия внутри одного параметра соединяются через И, а не запятой
                  severity: Blocker"#]],
        );

        // 3 parameters: slot 3 is `Условие`, so a condition there is valid.
        check_with_resolver(
            &cfg,
            "ВЫБРАТЬ О.СуммаОстаток КАК Сумма ИЗ РегистрБухгалтерии.Управленческий.Остатки(&Момент, Счет = &Счет, Склад = &Склад) КАК О",
            expect![[r#""#]],
        );

        check_with_resolver(
            &cfg,
            "ВЫБРАТЬ О.СуммаОборот КАК Сумма ИЗ РегистрБухгалтерии.Управленческий.ОборотыДтКт(&Начало, &Конец, , СчетДт = &СчетДт, , СчетКт = &СчетКт, , ) КАК О",
            expect![[r#"
                InvalidVirtualTableParameters @ 1:36..1:142
                  message: Неверные параметры виртуальной таблицы "РегистрБухгалтерии.Управленческий.ОборотыДтКт": передано 8, а у таблицы 6 (НачалоПериода, КонецПериода, Периодичность, УсловиеСчетаДт, УсловиеСчетаКт, Условие). Условия внутри одного параметра соединяются через И, а не запятой
                  severity: Blocker"#]],
        );

        check_with_resolver(
            &cfg,
            "ВЫБРАТЬ О.СуммаОборот КАК Сумма ИЗ РегистрБухгалтерии.Управленческий.ОборотыДтКт(&Начало, &Конец, , СчетДт = &СчетДт, СчетКт = &СчетКт, Склад = &Склад) КАК О",
            expect![[r#""#]],
        );
    }

    #[test]
    fn accounting_register_with_ext_dimensions_or_unknown_count_keeps_full_slots() {
        let with_ext = accounting_config(Some(2));
        check_with_resolver(
            &with_ext,
            "ВЫБРАТЬ О.СуммаОстаток КАК Сумма ИЗ РегистрБухгалтерии.Управленческий.Остатки(&Момент, Счет = &Счет, , Склад = &Склад) КАК О",
            expect![[r#""#]],
        );

        let unknown = accounting_config(None);
        check_with_resolver(
            &unknown,
            "ВЫБРАТЬ О.СуммаОстаток КАК Сумма ИЗ РегистрБухгалтерии.Управленческий.Остатки(&Момент, Счет = &Счет, , Склад = &Склад) КАК О",
            expect![[r#""#]],
        );
        // With unknown MaxExtDimensionCount, a 3-arg call placing a condition in slot 3 is also
        // accepted because the chart of accounts may have no extra dimensions.
        check_with_resolver(
            &unknown,
            "ВЫБРАТЬ О.СуммаОстаток КАК Сумма ИЗ РегистрБухгалтерии.Управленческий.Остатки(&Момент, Счет = &Счет, Склад = &Склад) КАК О",
            expect![[r#""#]],
        );
    }
}
