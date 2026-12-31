use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsConfig, DiagnosticsContext};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Minor,
    scope: DiagnosticScope::All,
    modules: &[],
    minutes_to_fix: 15,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Sql, MetadataTag::Lockinos],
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
    if let sdbl_hir::SdblDiagnostic::ForUpdateUnderManagedLocks { range } = diag {
        crate::sdbl_utils::dispatch_simple(
            config,
            DiagnosticCode::QueryForUpdateUnderManagedLocks,
            sdbl_hir::FOR_UPDATE_UNDER_MANAGED_LOCKS_MESSAGE,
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
        DiagnosticCode::QueryForUpdateUnderManagedLocks,
        dispatch,
    )
}

#[cfg(test)]
mod tests {
    use crate::standalone_query::validate_query_text;
    use crate::test_utils::{check_config_files, format_diags};
    use crate::{Diagnostic, DiagnosticCode, DiagnosticsConfig};
    use bsl_metadata::DataLockControlMode::{self, Automatic, AutomaticAndManaged, Managed};
    use bsl_metadata::{Configuration, MdoType, MetadataObject, Register};
    use expect_test::expect;

    /// A register `Партии` and a catalog `Товары` in a configuration of `mode`.
    fn configuration(mode: Option<DataLockControlMode>) -> Configuration {
        let mut configuration = Configuration::new("Тест");
        configuration.set_data_lock_control_mode(mode);
        configuration.add_register(
            Register::builder().name("Партии").mdo_type(MdoType::AccumulationRegister).build(),
        );
        configuration.add_metadata_object(MetadataObject::new(MdoType::Catalog, "Товары"));
        configuration
    }

    fn findings(configuration: &Configuration, query: &str) -> Vec<Diagnostic> {
        validate_query_text(&DiagnosticsConfig::all_enabled(), Some(configuration), query)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::QueryForUpdateUnderManagedLocks)
            .collect()
    }

    /// How many findings `module` gets in a dumped configuration whose mode is `mode`.
    fn module_findings(mode: &str, module: &str) -> usize {
        let header = format!(
            "<MetaDataObject><Configuration><Properties><Name>Тест</Name>\
             <DataLockControlMode>{mode}</DataLockControlMode></Properties>\
             <ChildObjects><CommonModule>Запросы</CommonModule></ChildObjects>\
             </Configuration></MetaDataObject>"
        );
        check_config_files(
            &[
                ("Configuration.xml", header.as_str()),
                (
                    "CommonModules/Запросы.xml",
                    "<MetaDataObject><CommonModule><Properties><Name>Запросы</Name>\
                     <Server>true</Server></Properties></CommonModule></MetaDataObject>",
                ),
                ("CommonModules/Запросы/Ext/Module.bsl", module),
            ],
            "CommonModules/Запросы/Ext/Module.bsl",
        )
        .iter()
        .filter(|d| d.code == DiagnosticCode::QueryForUpdateUnderManagedLocks)
        .count()
    }

    const NAMED: &str = "ВЫБРАТЬ П.Партия КАК Партия ИЗ РегистрНакопления.Партии КАК П \
         ДЛЯ ИЗМЕНЕНИЯ РегистрНакопления.Партии";

    const IN_A_MODULE: &str = "Процедура Остатки() Экспорт\n\
         Запрос = Новый Запрос(\"ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Справочник.Товары КАК Т ДЛЯ ИЗМЕНЕНИЯ\");\n\
         Запрос.Выполнить();\n\
         КонецПроцедуры\n";

    #[test]
    fn reports_the_clause_in_a_managed_configuration() {
        let managed = configuration(Some(Managed));
        expect![[r#"
            QueryForUpdateUnderManagedLocks @ 1:63..1:76
              message: «ДЛЯ ИЗМЕНЕНИЯ» действует только при автоматическом управлении блокировками, а у конфигурации режим управляемый: установите блокировку объектом `БлокировкаДанных` до выполнения запроса
              severity: Information"#]]
        .assert_eq(&format_diags(NAMED, &findings(&managed, NAMED)));

        for query in [
            "ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Справочник.Товары КАК Т ДЛЯ ИЗМЕНЕНИЯ",
            "SELECT T.Ref AS Ref FROM Catalog.Товары AS T FOR UPDATE Catalog.Товары",
        ] {
            assert_eq!(findings(&managed, query).len(), 1, "{query}");
        }
        for query in [
            "ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Справочник.Товары КАК Т",
            // A lone `ДЛЯ` is a syntax error that the parser keeps as the clause.
            "ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Справочник.Товары КАК Т ДЛЯ",
        ] {
            assert!(findings(&managed, query).is_empty(), "{query}");
        }
    }

    #[test]
    fn stays_silent_unless_the_configuration_is_managed() {
        // In the mixed mode the clause follows the mode of the active transaction.
        for mode in [Some(Automatic), Some(AutomaticAndManaged), None] {
            assert!(findings(&configuration(mode), NAMED).is_empty(), "{mode:?}");
        }
        assert!(validate_query_text(&DiagnosticsConfig::all_enabled(), None, NAMED)
            .iter()
            .all(|d| d.code != DiagnosticCode::QueryForUpdateUnderManagedLocks));
    }

    #[test]
    fn the_mode_is_read_from_the_dump_of_the_configuration() {
        for (mode, expected) in [("Managed", 1), ("AutomaticAndManaged", 0), ("Automatic", 0)] {
            assert_eq!(module_findings(mode, IN_A_MODULE), expected, "{mode}");
        }
    }

    #[test]
    fn templates_foreign_sql_and_fragments_are_left_alone() {
        for module in [
            "Процедура Остатки() Экспорт\n\
             Запрос = Новый Запрос;\n\
             Запрос.Текст = \"ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Справочник.Товары КАК Т ДЛЯ ИЗМЕНЕНИЯ\";\n\
             Запрос.Текст = СтрЗаменить(Запрос.Текст, \"ДЛЯ ИЗМЕНЕНИЯ\", \"\");\n\
             Запрос.Выполнить();\n\
             КонецПроцедуры\n",
            "Процедура Остатки(Соединение) Экспорт\n\
             Соединение.Execute(\"SELECT id FROM orders FOR UPDATE\");\n\
             КонецПроцедуры\n",
            "Процедура Остатки(Доп) Экспорт\n\
             Запрос = Новый Запрос(\"ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Справочник.Товары КАК Т ДЛЯ ИЗМЕНЕНИЯ\" + Доп);\n\
             Запрос.Выполнить();\n\
             КонецПроцедуры\n",
        ] {
            assert_eq!(module_findings("Managed", module), 0, "{module}");
        }
    }
}
