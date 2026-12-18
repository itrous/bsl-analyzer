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
    if let sdbl_hir::SdblDiagnostic::UnknownPredefinedValue {
        object_name,
        value_name,
        is_enum,
        range,
    } = diag
    {
        let code = DiagnosticCode::UnknownPredefinedValueInQuery;
        diagnostics.push(Diagnostic {
            code,
            message: sdbl_hir::unknown_predefined_value_message(object_name, value_name, *is_enum),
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
        DiagnosticCode::UnknownPredefinedValueInQuery,
        dispatch,
    )
}

#[cfg(test)]
mod tests {
    use super::check;
    use crate::standalone_query::validate_query_text;
    use crate::test_utils::check_cfe_at_with_unreadable;
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use bsl_metadata::metadata_object::EnumValue;
    use bsl_metadata::{Configuration, MdoType, MetadataObject};
    use test_fixture::CfeFixtureBuilder;

    fn enum_configuration() -> Configuration {
        let mut config = Configuration::new("TestConfig");
        let mut kinds = MetadataObject::new(MdoType::Enum, "ВидыЗадач");
        kinds.enum_values =
            vec![EnumValue {
                name: "Ошибка".to_string(), name_en: None, uuid: "1".to_string()
            }];
        config.add_metadata_object(kinds);
        config
    }

    fn standalone(query: &str) -> Vec<String> {
        let config = DiagnosticsConfig::all_enabled();
        validate_query_text(&config, Some(&enum_configuration()), query)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::UnknownPredefinedValueInQuery)
            .map(|d| d.message)
            .collect()
    }

    #[test]
    fn standalone_route_reports_a_missing_enum_value_and_keeps_an_existing_one_silent() {
        let missing = "ВЫБРАТЬ ЗНАЧЕНИЕ(Перечисление.ВидыЗадач.Услуга) КАК Значение";
        assert_eq!(
            standalone(missing),
            ["Значение \"Услуга\" не найдено среди значений перечисления \"Перечисление.ВидыЗадач\""]
        );
        assert_eq!(standalone(&missing.replace("Услуга", "Ошибка")), Vec::<String>::new());
        assert_eq!(standalone(&missing.replace("Услуга", "ПустаяСсылка")), Vec::<String>::new());
    }

    fn module_route(value: &str) -> Vec<String> {
        const ENUM_XML: &str = r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">
<Enum uuid="11111111-1111-1111-1111-111111111111"><Properties><Name>ВидыЗадач</Name></Properties><ChildObjects>
<EnumValue uuid="22222222-2222-2222-2222-222222222222"><Properties><Name>Ошибка</Name></Properties></EnumValue>
</ChildObjects></Enum></MetaDataObject>"#;
        let fixture = CfeFixtureBuilder::new("").build();
        let enums = fixture.root().join("Enums");
        std::fs::create_dir_all(&enums).expect("create Enums");
        std::fs::write(enums.join("ВидыЗадач.xml"), ENUM_XML).expect("write enum metadata");
        let source = format!(
            "Процедура Проверка()\n    Запрос = Новый Запрос;\n    Запрос.Текст = \"ВЫБРАТЬ ЗНАЧЕНИЕ(Перечисление.ВидыЗадач.{value}) КАК Значение\";\nКонецПроцедуры"
        );
        check_cfe_at_with_unreadable(
            "CommonModules/Caller/Ext/Module.bsl",
            &source,
            fixture,
            &[],
            check,
        )
        .into_iter()
        .map(|d| d.message)
        .collect()
    }

    #[test]
    fn module_route_reports_the_same_text() {
        assert_eq!(
            module_route("Услуга"),
            ["Значение \"Услуга\" не найдено среди значений перечисления \"Перечисление.ВидыЗадач\""]
        );
        assert_eq!(module_route("Ошибка"), Vec::<String>::new());
    }

    #[test]
    fn dynamic_concat_truncated_value_name_is_silent() {
        const ENUM_XML: &str = r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">
<Enum uuid="11111111-1111-1111-1111-111111111111"><Properties><Name>ВидыЗадач</Name></Properties><ChildObjects>
<EnumValue uuid="22222222-2222-2222-2222-222222222222"><Properties><Name>Ошибка</Name></Properties></EnumValue>
</ChildObjects></Enum></MetaDataObject>"#;
        let fixture = CfeFixtureBuilder::new("").build();
        let enums = fixture.root().join("Enums");
        std::fs::create_dir_all(&enums).expect("create Enums");
        std::fs::write(enums.join("ВидыЗадач.xml"), ENUM_XML).expect("write enum metadata");
        let source = r#"Процедура Проверка()
    Суффикс = "ибка";
    Запрос = Новый Запрос("ВЫБРАТЬ 1 КАК Ч, ЗНАЧЕНИЕ(Перечисление.ВидыЗадач.Ош" + Суффикс + ") КАК Вид");
    Запрос.Выполнить();
КонецПроцедуры"#;
        let found = check_cfe_at_with_unreadable(
            "CommonModules/Caller/Ext/Module.bsl",
            source,
            fixture,
            &[],
            check,
        );
        assert!(found.is_empty(), "{found:?}");
    }
}
