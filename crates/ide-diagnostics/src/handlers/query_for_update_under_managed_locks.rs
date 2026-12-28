use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsConfig, DiagnosticsContext};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Major,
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
    if let sdbl_hir::SdblDiagnostic::ForUpdateUnderManagedLocks { table_name, range } = diag {
        crate::sdbl_utils::dispatch_simple(
            config,
            DiagnosticCode::QueryForUpdateUnderManagedLocks,
            &sdbl_hir::for_update_under_managed_locks_message(table_name.as_deref()),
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

    /// A register `Партии` and a catalog `Товары`, each with its own mode.
    fn configuration(
        mode: Option<DataLockControlMode>,
        register_mode: Option<DataLockControlMode>,
        catalog_mode: Option<DataLockControlMode>,
    ) -> Configuration {
        let mut configuration = Configuration::new("Тест");
        configuration.set_data_lock_control_mode(mode);
        let mut register =
            Register::builder().name("Партии").mdo_type(MdoType::AccumulationRegister).build();
        register.set_data_lock_control_mode(register_mode);
        configuration.add_register(register);
        let mut catalog = MetadataObject::new(MdoType::Catalog, "Товары");
        catalog.data_lock_control_mode = catalog_mode;
        configuration.add_metadata_object(catalog);
        configuration
    }

    fn findings(configuration: &Configuration, query: &str) -> Vec<Diagnostic> {
        validate_query_text(&DiagnosticsConfig::all_enabled(), Some(configuration), query)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::QueryForUpdateUnderManagedLocks)
            .collect()
    }

    const NAMED: &str = "ВЫБРАТЬ П.Партия КАК Партия ИЗ РегистрНакопления.Партии КАК П \
         ДЛЯ ИЗМЕНЕНИЯ РегистрНакопления.Партии";

    #[test]
    fn reports_the_clause_in_a_managed_configuration() {
        // The mode of an object does not count here.
        let managed = configuration(Some(Managed), Some(Automatic), None);
        expect![[r#"
            QueryForUpdateUnderManagedLocks @ 1:63..1:76
              message: «ДЛЯ ИЗМЕНЕНИЯ» действует только при автоматическом управлении блокировками, а у конфигурации режим управляемый: установите блокировку объектом `БлокировкаДанных` до выполнения запроса
              severity: Major"#]]
        .assert_eq(&format_diags(NAMED, &findings(&managed, NAMED)));

        for query in [
            "ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Справочник.Товары КАК Т ДЛЯ ИЗМЕНЕНИЯ",
            "SELECT T.Ref AS Ref FROM Catalog.Товары AS T FOR UPDATE Catalog.Товары",
        ] {
            assert_eq!(findings(&managed, query).len(), 1, "{query}");
        }
        assert!(
            findings(&managed, "ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Справочник.Товары КАК Т").is_empty()
        );
    }

    #[test]
    fn stays_silent_where_the_clause_locks_or_the_mode_is_unknown() {
        for mode in [Some(Automatic), None] {
            assert!(findings(&configuration(mode, Some(Managed), Some(Managed)), NAMED).is_empty());
        }
        assert!(validate_query_text(&DiagnosticsConfig::all_enabled(), None, NAMED)
            .iter()
            .all(|d| d.code != DiagnosticCode::QueryForUpdateUnderManagedLocks));
    }

    #[test]
    fn the_tables_decide_in_the_mixed_mode() {
        let both = "ВЫБРАТЬ П.Партия КАК Партия ИЗ РегистрНакопления.Партии КАК П \
             ВНУТРЕННЕЕ СОЕДИНЕНИЕ Справочник.Товары КАК Т ПО П.Партия = Т.Ссылка ДЛЯ ИЗМЕНЕНИЯ";
        for (register, catalog, named, all) in [
            (Some(Managed), Some(Managed), 1, 1),
            (Some(Managed), Some(Automatic), 1, 0),
            (Some(Managed), None, 1, 0),
            (Some(Automatic), Some(Managed), 0, 0),
        ] {
            let mixed = configuration(Some(AutomaticAndManaged), register, catalog);
            assert_eq!(findings(&mixed, NAMED).len(), named, "{register:?} {catalog:?}");
            assert_eq!(findings(&mixed, both).len(), all, "{register:?} {catalog:?}");
        }
        let mixed = configuration(Some(AutomaticAndManaged), Some(Managed), None);
        let message = &findings(&mixed, NAMED)[0].message;
        assert!(message.contains("у таблицы «РегистрНакопления.Партии»"), "{message}");
    }

    #[test]
    fn the_mode_is_read_from_the_dump_of_the_configuration() {
        let module = "Процедура Остатки() Экспорт\n\
             Запрос = Новый Запрос(\"ВЫБРАТЬ Т.Ссылка КАК Ссылка ИЗ Справочник.Товары КАК Т ДЛЯ ИЗМЕНЕНИЯ\");\n\
             КонецПроцедуры\n";
        for (mode, expected) in [("Managed", 1), ("Automatic", 0)] {
            let header = format!(
                "<MetaDataObject><Configuration><Properties><Name>Тест</Name>\
                 <DataLockControlMode>{mode}</DataLockControlMode></Properties>\
                 <ChildObjects><CommonModule>Запросы</CommonModule></ChildObjects>\
                 </Configuration></MetaDataObject>"
            );
            let found = check_config_files(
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
            );
            let count = found
                .iter()
                .filter(|d| d.code == DiagnosticCode::QueryForUpdateUnderManagedLocks)
                .count();
            assert_eq!(count, expected, "{mode}");
        }
    }
}
