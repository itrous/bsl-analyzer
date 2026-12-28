use crate::define_metadata;
use crate::metadata::*;
use crate::utils::regex_cache::cached_regex;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsConfig, DiagnosticsContext};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::All,
    modules: &[],
    minutes_to_fix: 15,
    activated_by_default: false,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Sql, MetadataTag::Performance],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
    parameters: &[
        RuleParameter::regex("excludeTableNamePattern"),
    ],
};

pub(crate) fn dispatch(
    config: &DiagnosticsConfig,
    diag: &sdbl_hir::SdblDiagnostic,
    mapper: &crate::sdbl_utils::SdblPositionMapper,
    query_text: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let sdbl_hir::SdblDiagnostic::ComplexSubqueryInVirtualTableParameters {
        table_name,
        reasons,
        range,
    } = diag
    else {
        return;
    };

    let code = DiagnosticCode::QueryComplexSubqueryInVirtualTableParameters;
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
        &sdbl_hir::complex_subquery_in_vt_params_message(table_name, reasons),
        *range,
        mapper,
        query_text,
        diagnostics,
    );
}

pub fn check(ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    crate::sdbl_utils::collect_sdbl_via_dispatch(
        ctx,
        DiagnosticCode::QueryComplexSubqueryInVirtualTableParameters,
        dispatch,
    )
}

#[cfg(test)]
mod tests {
    use bsl_metadata::{
        Attribute, AttributeType, Configuration, Dimension, MdoType, MetadataObject, Register,
        TabularSection, TabularSectionAttribute,
    };
    use expect_test::{expect, Expect};
    use uuid::Uuid;

    use crate::standalone_query::validate_query_text;
    use crate::test_utils::{check_file_diagnostics_with_config, format_diags};
    use crate::{DiagnosticCode, DiagnosticsConfig};

    fn test_config() -> Configuration {
        let mut cfg = Configuration::new("Тест");

        let mut items = MetadataObject::new(MdoType::Catalog, "Товары");
        items.add_attribute(Attribute {
            name: "Категория".into(),
            name_en: None,
            attr_type: AttributeType::Ref {
                mdo_type: MdoType::Catalog, name: "Категории".into()
            },
        });
        cfg.add_metadata_object(items);

        let categories = MetadataObject::new(MdoType::Catalog, "Категории");
        cfg.add_metadata_object(categories);

        let mut doc = MetadataObject::new(MdoType::Document, "Заказ");
        let mut ts = TabularSection::new(Uuid::new_v4(), "Товары");
        ts.set_attributes(vec![TabularSectionAttribute::new(
            Uuid::new_v4(),
            "Номенклатура",
            AttributeType::Ref { mdo_type: MdoType::Catalog, name: "Товары".into() },
        )]);
        doc.add_tabular_section(ts);
        cfg.add_metadata_object(doc);

        let mut dim = Dimension::builder().name("Номенклатура").build();
        dim.set_attr_type(AttributeType::Ref {
            mdo_type: MdoType::Catalog, name: "Товары".into()
        });
        let reg = Register::builder()
            .name("Запасы")
            .mdo_type(MdoType::AccumulationRegister)
            .add_dimension(dim)
            .build();
        cfg.add_register(reg);

        cfg
    }

    fn check_with_resolver(
        config: &DiagnosticsConfig,
        resolver: Option<&dyn bsl_metadata::QueryMetadataResolver>,
        query: &str,
        expected: Expect,
    ) {
        let diagnostics: Vec<_> = validate_query_text(config, resolver, query)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::QueryComplexSubqueryInVirtualTableParameters)
            .collect();
        expected.assert_eq(&format_diags(query, &diagnostics));
    }

    #[test]
    fn disabled_by_default() {
        let code = r#"
Процедура Тест()
    Запрос = Новый Запрос;
    Запрос.Текст = "ВЫБРАТЬ О.Номенклатура КАК Номенклатура ИЗ РегистрНакопления.Запасы.Остатки(, Номенклатура В (ВЫБРАТЬ Т.Номенклатура ИЗ Документ.Заказ.Товары КАК Т ВНУТРЕННЕЕ СОЕДИНЕНИЕ Справочник.Товары КАК Н ПО Т.Номенклатура = Н.Ссылка)) КАК О";
КонецПроцедуры
"#;
        let diags = check_file_diagnostics_with_config(code, DiagnosticsConfig::default());
        assert!(
            diags
                .iter()
                .all(|d| d.code != DiagnosticCode::QueryComplexSubqueryInVirtualTableParameters),
            "must stay off by default, got {diags:?}"
        );
    }

    #[test]
    fn fires_on_join_and_tabular_section_and_silent_on_temp_table() {
        let cfg = test_config();
        let config = DiagnosticsConfig::all_enabled();

        check_with_resolver(
            &config,
            Some(&cfg),
            "ВЫБРАТЬ О.Номенклатура КАК Номенклатура ИЗ РегистрНакопления.Запасы.Остатки(, Номенклатура В (ВЫБРАТЬ Т.Номенклатура ИЗ Документ.Заказ.Товары КАК Т ВНУТРЕННЕЕ СОЕДИНЕНИЕ Справочник.Товары КАК Н ПО Т.Номенклатура = Н.Ссылка)) КАК О",
            expect![[r#"
                QueryComplexSubqueryInVirtualTableParameters @ 1:95..1:223
                  message: Сложный подзапрос в параметрах виртуальной таблицы «РегистрНакопления.Запасы.Остатки» (явное соединение таблиц, обращение к табличной части): вынесите подзапрос во временную таблицу с индексом
                  severity: Warning"#]],
        );

        check_with_resolver(
            &config,
            Some(&cfg),
            "ВЫБРАТЬ Т.Ссылка КАК Номенклатура ПОМЕСТИТЬ ВременныеТовары ИЗ Справочник.Товары КАК Т;\nВЫБРАТЬ О.Номенклатура КАК Номенклатура ИЗ РегистрНакопления.Запасы.Остатки(, Номенклатура В (ВЫБРАТЬ Т.Номенклатура ИЗ ВременныеТовары КАК Т)) КАК О",
            expect![[r#""#]],
        );
    }

    #[test]
    fn fires_on_implicit_join_only_with_metadata() {
        let cfg = test_config();
        let config = DiagnosticsConfig::all_enabled();
        let query = "ВЫБРАТЬ О.Номенклатура КАК Номенклатура ИЗ РегистрНакопления.Запасы.Остатки(, Номенклатура В (ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Товары КАК Т ГДЕ Т.Категория.Наименование = &Имя)) КАК О";

        check_with_resolver(
            &config,
            Some(&cfg),
            query,
            expect![[r#"
                QueryComplexSubqueryInVirtualTableParameters @ 1:95..1:174
                  message: Сложный подзапрос в параметрах виртуальной таблицы «РегистрНакопления.Запасы.Остатки» (разыменование ссылочного поля через точку (неявное соединение)): вынесите подзапрос во временную таблицу с индексом
                  severity: Warning"#]],
        );

        // Without metadata, reference dereference is unproven and must not fire.
        check_with_resolver(&config, None, query, expect![[r#""#]]);
    }

    #[test]
    fn fires_on_explicit_join_in_english_and_respects_exclude_pattern() {
        let config = DiagnosticsConfig::all_enabled();
        let query = "SELECT B.Item AS Item FROM AccumulationRegister.Stock.Balance(, Item IN (SELECT T.Item FROM Catalog.Items AS T INNER JOIN Catalog.Categories AS C ON T.Category = C.Ref)) AS B";
        check_with_resolver(
            &config,
            None,
            query,
            expect![[r#"
                QueryComplexSubqueryInVirtualTableParameters @ 1:74..1:168
                  message: Сложный подзапрос в параметрах виртуальной таблицы «AccumulationRegister.Stock.Balance» (явное соединение таблиц): вынесите подзапрос во временную таблицу с индексом
                  severity: Warning"#]],
        );

        let mut excluded = DiagnosticsConfig::all_enabled();
        excluded.parameters.insert(
            DiagnosticCode::QueryComplexSubqueryInVirtualTableParameters,
            serde_json::json!({ "excludeTableNamePattern": "Stock\\.Balance$" }),
        );
        check_with_resolver(&excluded, None, query, expect![[r#""#]]);
    }

    #[test]
    fn silent_on_regular_join_with_subquery_outside_vt_params() {
        let cfg = test_config();
        let config = DiagnosticsConfig::all_enabled();
        check_with_resolver(
            &config,
            Some(&cfg),
            "ВЫБРАТЬ О.Номенклатура КАК Номенклатура ИЗ РегистрНакопления.Запасы.Остатки(&Период) КАК О ВНУТРЕННЕЕ СОЕДИНЕНИЕ (ВЫБРАТЬ Т.Номенклатура КАК Номенклатура ИЗ Документ.Заказ.Товары КАК Т) КАК П ПО О.Номенклатура = П.Номенклатура",
            expect![[r#""#]],
        );
    }

    #[test]
    fn cast_without_metadata_is_silent_and_full_table_name_and_union_range_work() {
        let cfg = test_config();
        let config = DiagnosticsConfig::all_enabled();

        // CAST without metadata must not claim a proven implicit join.
        let cast_query = "ВЫБРАТЬ О.Номенклатура КАК Номенклатура ИЗ РегистрНакопления.Запасы.Остатки(, Номенклатура В (ВЫБРАТЬ Т.Товар ИЗ ВТ КАК Т ГДЕ ВЫРАЗИТЬ(Т.Товар КАК Справочник.Товары).Код = &Код)) КАК О";
        check_with_resolver(&config, None, cast_query, expect![[r#""#]]);
        check_with_resolver(
            &config,
            Some(&cfg),
            cast_query,
            expect![[r#"
                QueryComplexSubqueryInVirtualTableParameters @ 1:95..1:177
                  message: Сложный подзапрос в параметрах виртуальной таблицы «РегистрНакопления.Запасы.Остатки» (разыменование ссылочного поля через точку (неявное соединение)): вынесите подзапрос во временную таблицу с индексом
                  severity: Warning"#]],
        );

        // Unaliased full physical table name dereferencing a reference field.
        let full_path = "ВЫБРАТЬ О.Номенклатура КАК Номенклатура ИЗ РегистрНакопления.Запасы.Остатки(, Номенклатура В (ВЫБРАТЬ Справочник.Товары.Ссылка ИЗ Справочник.Товары ГДЕ Справочник.Товары.Категория.Наименование = &Имя)) КАК О";
        check_with_resolver(
            &config,
            Some(&cfg),
            full_path,
            expect![[r#"
                QueryComplexSubqueryInVirtualTableParameters @ 1:95..1:200
                  message: Сложный подзапрос в параметрах виртуальной таблицы «РегистрНакопления.Запасы.Остатки» (разыменование ссылочного поля через точку (неявное соединение)): вынесите подзапрос во временную таблицу с индексом
                  severity: Warning"#]],
        );

        // UNION branch with JOIN must be covered by the diagnostic range.
        let union_query = "SELECT B.Item AS Item FROM AccumulationRegister.Stock.Balance(, Item IN (SELECT A.Item FROM TmpA AS A UNION ALL SELECT D.Item FROM TmpB AS D INNER JOIN TmpC AS C ON D.Item = C.Item)) AS B";
        let diags: Vec<_> = validate_query_text(&config, None, union_query)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::QueryComplexSubqueryInVirtualTableParameters)
            .collect();
        assert_eq!(diags.len(), 1);
        let span = &union_query[std::ops::Range::<usize>::from(diags[0].range)];
        assert!(span.contains("INNER JOIN"), "range should cover UNION JOIN branch: {span}");
    }
}
