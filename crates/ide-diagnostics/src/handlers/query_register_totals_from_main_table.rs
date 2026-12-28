use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsConfig, DiagnosticsContext};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::All,
    modules: &[],
    minutes_to_fix: 15,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Sql, MetadataTag::Performance],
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
    if let sdbl_hir::SdblDiagnostic::RegisterTotalsFromMainTable { table_name, mdo_type, range } =
        diag
    {
        crate::sdbl_utils::dispatch_simple(
            config,
            DiagnosticCode::QueryRegisterTotalsFromMainTable,
            &sdbl_hir::register_totals_from_main_table_message(table_name, *mdo_type),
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
        DiagnosticCode::QueryRegisterTotalsFromMainTable,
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
            .filter(|d| d.code == DiagnosticCode::QueryRegisterTotalsFromMainTable)
            .collect();
        expected.assert_eq(&format_diags(query, &diagnostics));
    }

    #[test]
    fn fires_on_accounting_register_main_table_aggregation() {
        let code = r#"
Процедура Тест()
    Запрос = Новый Запрос;
    Запрос.Текст = "ВЫБРАТЬ Заказано КАК Номенклатура, НоменклатураКт КАК Продано,
    |СУММА(КоличествоКт) КАК Количество, СУММА(Сумма) КАК Себестоимость
    |ИЗ РегистрБухгалтерии.Учет
    |ГДЕ Период МЕЖДУ &Начало И &Конец И Активность
    |  И СчетДт = ЗНАЧЕНИЕ(ПланСчетов.Управленческий.ПрибылиУбытки)
    |  И СчетКт = ЗНАЧЕНИЕ(ПланСчетов.Управленческий.Товары)
    |СГРУППИРОВАТЬ ПО Заказано, НоменклатураКт";
КонецПроцедуры
"#;
        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::QueryRegisterTotalsFromMainTable,
            expect![[r#"
                QueryRegisterTotalsFromMainTable @ 6:9..6:32
                  message: Итоги агрегируются по основной таблице регистра «РегистрБухгалтерии.Учет» вместо виртуальной таблицы (Остатки, Обороты, ОстаткиИОбороты или ОборотыДтКт)
                  severity: Warning"#]],
        );
    }

    #[test]
    fn fires_on_accumulation_register_russian_and_english() {
        check_query(
            "ВЫБРАТЬ Т.Номенклатура КАК Номенклатура, СУММА(Т.Количество) КАК Количество ИЗ РегистрНакопления.Товары КАК Т ГДЕ Т.Период МЕЖДУ &Начало И &Конец СГРУППИРОВАТЬ ПО Т.Номенклатура",
            expect![[r#"
                QueryRegisterTotalsFromMainTable @ 1:80..1:104
                  message: Итоги агрегируются по основной таблице регистра «РегистрНакопления.Товары» вместо виртуальной таблицы (Остатки, Обороты или ОстаткиИОбороты)
                  severity: Warning"#]],
        );

        check_query(
            "SELECT T.Item AS Item, SUM(T.Quantity) AS Quantity FROM AccumulationRegister.Stock AS T WHERE T.Period BETWEEN &Start AND &End GROUP BY T.Item",
            expect![[r#"
                QueryRegisterTotalsFromMainTable @ 1:57..1:83
                  message: Итоги агрегируются по основной таблице регистра «AccumulationRegister.Stock» вместо виртуальной таблицы (Остатки, Обороты или ОстаткиИОбороты)
                  severity: Warning"#]],
        );
    }

    #[test]
    fn silent_when_filtered_by_recorder_or_projecting_recorder() {
        check_query(
            "ВЫБРАТЬ Т.Номенклатура КАК Номенклатура, СУММА(Т.Количество) КАК Количество ИЗ РегистрНакопления.Товары КАК Т ГДЕ Т.Регистратор = &Ссылка СГРУППИРОВАТЬ ПО Т.Номенклатура",
            expect![[r#""#]],
        );

        check_query(
            "SELECT T.Item AS Item, SUM(T.Quantity) AS Quantity FROM AccumulationRegister.Stock AS T WHERE T.Recorder IN (&Docs) GROUP BY T.Item",
            expect![[r#""#]],
        );

        check_query(
            "ВЫБРАТЬ Т.Регистратор КАК Регистратор, СУММА(Т.Количество) КАК Количество ИЗ РегистрНакопления.Товары КАК Т СГРУППИРОВАТЬ ПО Т.Регистратор",
            expect![[r#""#]],
        );
    }

    #[test]
    fn fires_when_recorder_is_negated_or_behind_or() {
        check_query(
            "ВЫБРАТЬ Т.Номенклатура КАК Номенклатура, СУММА(Т.Количество) КАК Количество ИЗ РегистрНакопления.Товары КАК Т ГДЕ Т.Регистратор <> &Ссылка СГРУППИРОВАТЬ ПО Т.Номенклатура",
            expect![[r#"
                QueryRegisterTotalsFromMainTable @ 1:80..1:104
                  message: Итоги агрегируются по основной таблице регистра «РегистрНакопления.Товары» вместо виртуальной таблицы (Остатки, Обороты или ОстаткиИОбороты)
                  severity: Warning"#]],
        );

        check_query(
            "ВЫБРАТЬ Т.Номенклатура КАК Номенклатура, СУММА(Т.Количество) КАК Количество ИЗ РегистрНакопления.Товары КАК Т ГДЕ Т.Период >= &Начало ИЛИ Т.Регистратор = &Ссылка СГРУППИРОВАТЬ ПО Т.Номенклатура",
            expect![[r#"
                QueryRegisterTotalsFromMainTable @ 1:80..1:104
                  message: Итоги агрегируются по основной таблице регистра «РегистрНакопления.Товары» вместо виртуальной таблицы (Остатки, Обороты или ОстаткиИОбороты)
                  severity: Warning"#]],
        );
    }

    #[test]
    fn silent_on_virtual_tables_other_mdo_kinds_and_non_aggregated_queries() {
        check_query(
            "ВЫБРАТЬ О.Номенклатура КАК Номенклатура, СУММА(О.КоличествоОборот) КАК Количество ИЗ РегистрНакопления.Товары.Обороты(&Начало, &Конец) КАК О СГРУППИРОВАТЬ ПО О.Номенклатура",
            expect![[r#""#]],
        );
        check_query(
            "ВЫБРАТЬ Т.Номенклатура КАК Номенклатура, Т.Количество КАК Количество ИЗ РегистрНакопления.Товары КАК Т",
            expect![[r#""#]],
        );
        check_query(
            "ВЫБРАТЬ Т.Номенклатура КАК Номенклатура, СУММА(Т.Цена) КАК Сумма ИЗ РегистрСведений.Цены КАК Т СГРУППИРОВАТЬ ПО Т.Номенклатура",
            expect![[r#""#]],
        );
    }

    #[test]
    fn unaliased_register_short_and_full_names_and_active_and_const_count() {
        // Unaliased register filtered by `Stock.Recorder` stays silent.
        check_query(
            "SELECT SUM(Quantity) AS Qty FROM AccumulationRegister.Stock WHERE Stock.Recorder = &Doc",
            expect![[r#""#]],
        );
        // Unaliased register qualified by short name without recorder filter fires.
        check_query(
            "ВЫБРАТЬ Товары.Номенклатура КАК Номенклатура, СУММА(Товары.Количество) КАК Количество ИЗ РегистрНакопления.Товары ГДЕ Товары.Период МЕЖДУ &Начало И &Конец СГРУППИРОВАТЬ ПО Товары.Номенклатура",
            expect![[r#"
                QueryRegisterTotalsFromMainTable @ 1:90..1:114
                  message: Итоги агрегируются по основной таблице регистра «РегистрНакопления.Товары» вместо виртуальной таблицы (Остатки, Обороты или ОстаткиИОбороты)
                  severity: Warning"#]],
        );
        // Grouping by `Активность` or filtering inactive records stays silent.
        check_query(
            "ВЫБРАТЬ Т.Активность КАК Активность, СУММА(Т.Сумма) КАК Сумма ИЗ РегистрБухгалтерии.Учет КАК Т СГРУППИРОВАТЬ ПО Т.Активность",
            expect![[r#""#]],
        );
        check_query(
            "ВЫБРАТЬ СУММА(Т.Сумма) КАК Сумма ИЗ РегистрБухгалтерии.Учет КАК Т ГДЕ НЕ Т.Активность",
            expect![[r#""#]],
        );
        // Constant COUNT(1) over a single register source fires.
        check_query(
            "SELECT COUNT(1) AS Qty FROM AccumulationRegister.Stock AS T",
            expect![[r#"
                QueryRegisterTotalsFromMainTable @ 1:29..1:55
                  message: Итоги агрегируются по основной таблице регистра «AccumulationRegister.Stock» вместо виртуальной таблицы (Остатки, Обороты или ОстаткиИОбороты)
                  severity: Warning"#]],
        );
    }

    #[test]
    fn inactive_filters_with_russian_literals_negation_and_having() {
        // Uppercase Russian boolean literals (`ЛОЖЬ`, `ИСТИНА`) must be recognized.
        check_query(
            "ВЫБРАТЬ СУММА(Т.Сумма) КАК Сумма ИЗ РегистрБухгалтерии.Учет КАК Т ГДЕ Т.Активность = ЛОЖЬ",
            expect![[r#""#]],
        );
        check_query(
            "ВЫБРАТЬ СУММА(Т.Сумма) КАК Сумма ИЗ РегистрБухгалтерии.Учет КАК Т ГДЕ Т.Активность <> ИСТИНА",
            expect![[r#""#]],
        );
        // Polarity under `NOT`: `NOT (Active = TRUE)` selects inactive; `NOT (Active = FALSE)` selects active.
        check_query(
            "SELECT SUM(T.Quantity) AS Qty FROM AccumulationRegister.Stock AS T WHERE NOT (T.Active = TRUE)",
            expect![[r#""#]],
        );
        check_query(
            "SELECT SUM(T.Quantity) AS Qty FROM AccumulationRegister.Stock AS T WHERE NOT (T.Active = FALSE)",
            expect![[r#"
                QueryRegisterTotalsFromMainTable @ 1:36..1:62
                  message: Итоги агрегируются по основной таблице регистра «AccumulationRegister.Stock» вместо виртуальной таблицы (Остатки, Обороты или ОстаткиИОбороты)
                  severity: Warning"#]],
        );
        // De Morgan compound negations that can pass inactive rows must stay silent,
        // while `NOT (Active = FALSE OR Item = 1)` forces `Active = TRUE` and fires.
        check_query(
            "SELECT SUM(T.Quantity) AS Qty FROM AccumulationRegister.Stock AS T WHERE NOT (T.Active = FALSE AND T.Item = 1)",
            expect![[r#""#]],
        );
        check_query(
            "SELECT SUM(T.Quantity) AS Qty FROM AccumulationRegister.Stock AS T WHERE NOT (T.Active <> TRUE AND T.Item = 1)",
            expect![[r#""#]],
        );
        check_query(
            "SELECT SUM(T.Quantity) AS Qty FROM AccumulationRegister.Stock AS T WHERE NOT (T.Active = FALSE) OR T.Item = 1",
            expect![[r#""#]],
        );
        check_query(
            "SELECT SUM(T.Quantity) AS Qty FROM AccumulationRegister.Stock AS T WHERE NOT (T.Active = FALSE OR T.Item = 1)",
            expect![[r#"
                QueryRegisterTotalsFromMainTable @ 1:36..1:62
                  message: Итоги агрегируются по основной таблице регистра «AccumulationRegister.Stock» вместо виртуальной таблицы (Остатки, Обороты или ОстаткиИОбороты)
                  severity: Warning"#]],
        );
        // `IN` lists over boolean literals evaluate cleanly too.
        check_query(
            "SELECT SUM(T.Quantity) AS Qty FROM AccumulationRegister.Stock AS T WHERE T.Active IN (TRUE)",
            expect![[r#"
                QueryRegisterTotalsFromMainTable @ 1:36..1:62
                  message: Итоги агрегируются по основной таблице регистра «AccumulationRegister.Stock» вместо виртуальной таблицы (Остатки, Обороты или ОстаткиИОбороты)
                  severity: Warning"#]],
        );
        check_query(
            "SELECT SUM(T.Quantity) AS Qty FROM AccumulationRegister.Stock AS T WHERE T.Active IN (FALSE)",
            expect![[r#""#]],
        );
        check_query(
            "SELECT SUM(T.Quantity) AS Qty FROM AccumulationRegister.Stock AS T LEFT JOIN Catalog.Items AS I ON T.Item = I.Ref AND T.Active IN (TRUE)",
            expect![[r#""#]],
        );
        // `HAVING` reading `Active` inside an aggregate cannot be rewritten to totals tables.
        check_query(
            "SELECT T.Item AS Item FROM AccumulationRegister.Stock AS T GROUP BY T.Item HAVING SUM(CASE WHEN T.Active THEN 0 ELSE T.Quantity END) > 0",
            expect![[r#""#]],
        );
    }

    #[test]
    fn metadata_distinguishes_common_attributes_from_synthesized_period() {
        use bsl_metadata::{
            AttributeType, CommonAttributeField, Configuration, MdoType, ObjectCommonAttributes,
            Register, RegisterAttribute, RegisterResource,
        };

        let mut period_attr = RegisterAttribute::new(uuid::Uuid::nil(), "Период");
        period_attr.set_name_en("Period");
        let user_attr = RegisterAttribute::new(uuid::Uuid::nil(), "Комментарий");

        let mut register = Register::builder()
            .name("Stock")
            .mdo_type(MdoType::AccumulationRegister)
            .add_resource(RegisterResource::new(uuid::Uuid::nil(), "Quantity"))
            .add_attribute(period_attr)
            .add_attribute(user_attr)
            .build();
        register.set_common_attributes(ObjectCommonAttributes {
            fields: vec![CommonAttributeField {
                name: "BatchNo".into(),
                attr_type: AttributeType::Number { precision: 9, scale: 0 },
                separator: false,
            }],
            ..Default::default()
        });
        let mut cfg = Configuration::new("Test");
        cfg.add_register(register);

        let config = DiagnosticsConfig::all_enabled();
        let has_diag = |q: &str| {
            validate_query_text(&config, Some(&cfg), q)
                .into_iter()
                .any(|d| d.code == DiagnosticCode::QueryRegisterTotalsFromMainTable)
        };

        // Non-separator common attribute and user attribute are unavailable in totals tables.
        assert!(!has_diag(
            "SELECT T.BatchNo AS BatchNo, SUM(T.Quantity) AS Qty FROM AccumulationRegister.Stock AS T GROUP BY T.BatchNo"
        ));
        assert!(!has_diag(
            "SELECT T.Комментарий AS Comment, SUM(T.Quantity) AS Qty FROM AccumulationRegister.Stock AS T GROUP BY T.Комментарий"
        ));
        // Synthesized standard `Период` IS available in turnover tables, so the diagnostic must fire.
        assert!(has_diag(
            "SELECT T.Период AS Period, SUM(T.Quantity) AS Qty FROM AccumulationRegister.Stock AS T GROUP BY T.Период"
        ));
    }
}
