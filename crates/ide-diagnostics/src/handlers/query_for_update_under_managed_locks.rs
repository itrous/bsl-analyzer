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
            "Процедура Остатки() Экспорт\n\
             Запрос = Новый Запрос;\n\
             Запрос.Текст = \"ВЫБРАТЬ * ИЗ Справочник.Товары ДЛЯ ИЗМЕНЕНИЯ\";\n\
             Запрос.Текст = СтрЗаменить(Запрос.Текст, \"Справочник.Товары\", \"ВнешнийИсточникДанных.СтараяБаза.Таблица.Клиенты\");\n\
             Запрос.Выполнить();\n\
             КонецПроцедуры\n",
            "Процедура Остатки() Экспорт\n\
             Запрос = Новый Запрос;\n\
             Запрос.Текст = \"ВЫБРАТЬ * ИЗ Справочник.Товары ДЛЯ ИЗМЕНЕНИЯ\";\n\
             Запрос.Текст = СтрЗаменить(Запрос.Текст, \"ИЗ Справочник.Товары\", \"ИЗ ВнешнийИсточникДанных.СтараяБаза.Таблица.Клиенты\");\n\
             Запрос.Выполнить();\n\
             КонецПроцедуры\n",
            "Процедура Остатки(Флаг) Экспорт\n\
             Запрос = Новый Запрос(\"ВЫБРАТЬ * ИЗ Справочник.Товары ДЛЯ ИЗМЕНЕНИЯ\");\n\
             Если Флаг Тогда\n\
                 Запрос.Текст = СтрЗаменить(Запрос.Текст, \"ДЛЯ ИЗМЕНЕНИЯ\", \"\");\n\
             Иначе\n\
                 Запрос.Текст = СтрЗаменить(Запрос.Текст, \"Справочник.Товары\", \"ВнешнийИсточникДанных.СтараяБаза.Таблица.Клиенты\");\n\
             КонецЕсли;\n\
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

        let non_overlapping_replace = "Процедура Остатки() Экспорт\n\
             З = Новый Запрос(\"SELECT * FROM Catalog.PDF F FOR UPDATE Catalog.PDF\");\n\
             З.Текст = СтрЗаменить(З.Текст, \"F F\", \"F AS Files\");\n\
             З.Выполнить();\n\
             КонецПроцедуры\n";
        assert_eq!(module_findings("Managed", non_overlapping_replace), 1);

        let prefix_edit_then_overlap = "Процедура Остатки(Флаг) Экспорт\n\
             З = Новый Запрос(\"SELECT * FROM Catalog.PDF F FOR UPDATE Catalog.PDF\");\n\
             З.Текст = СтрЗаменить(З.Текст, \"PDF F\", ?(Флаг, \"PDF AS F\", \"PDF AS RefF\"));\n\
             З.Текст = СтрЗаменить(З.Текст, \"F F\", \"F //\");\n\
             З.Выполнить();\n\
             КонецПроцедуры\n";
        assert_eq!(module_findings("Managed", prefix_edit_then_overlap), 0);
    }

    #[test]
    fn external_data_source_locks_are_skipped_while_mixed_queries_report() {
        let mut managed = configuration(Some(Managed));
        managed.add_metadata_object(MetadataObject::new(MdoType::ExternalDataSource, "СтараяБаза"));

        for query in [
            "ВЫБРАТЬ * ИЗ ВнешнийИсточникДанных.СтараяБаза.Таблица.Клиенты ДЛЯ ИЗМЕНЕНИЯ",
            "ВЫБРАТЬ * ИЗ ВнешнийИсточникДанных.СтараяБаза.Таблица.Клиенты ДЛЯ ИЗМЕНЕНИЯ ВнешнийИсточникДанных.СтараяБаза.Таблица.Клиенты",
            "ВЫБРАТЬ * ИЗ ВнешнийИсточникДанных.СтараяБаза.Таблица.Клиенты КАК К ЛЕВОЕ СОЕДИНЕНИЕ Справочник.Товары КАК Т ПО ИСТИНА ДЛЯ ИЗМЕНЕНИЯ ВнешнийИсточникДанных.СтараяБаза.Таблица.Клиенты",
            "ВЫБРАТЬ * ИЗ ВнешнийИсточникДанных.СтараяБаза.Таблица.Клиенты ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ * ИЗ ВнешнийИсточникДанных.СтараяБаза.Таблица.Заказы ДЛЯ ИЗМЕНЕНИЯ",
            "ВЫБРАТЬ * ИЗ (ВЫБРАТЬ * ИЗ ВнешнийИсточникДанных.СтараяБаза.Таблица.Клиенты) КАК П ДЛЯ ИЗМЕНЕНИЯ",
            "ВЫБРАТЬ * ИЗ ВнешнийИсточникДанных.СтараяБаза.Таблица.Клиенты КАК К, ВнешнийИсточникДанных.СтараяБаза.Таблица.Заказы КАК З ЛЕВОЕ СОЕДИНЕНИЕ ВнешнийИсточникДанных.СтараяБаза.Таблица.Строки КАК С ПО ИСТИНА ДЛЯ ИЗМЕНЕНИЯ",
            "ВЫБРАТЬ * ИЗ ВнешнийИсточникДанных.СтараяБаза.Таблица.Клиенты ДЛЯ ИЗМЕНЕНИЯ ВнешнийИсточникДанных.СтараяБаза.Таблица.Клиенты, ВнешнийИсточникДанных.СтараяБаза.Таблица.Заказы",
        ] {
            assert!(findings(&managed, query).is_empty(), "{query}");
        }

        for query in [
            "ВЫБРАТЬ * ИЗ ВнешнийИсточникДанных.СтараяБаза.Таблица.Клиенты КАК К ЛЕВОЕ СОЕДИНЕНИЕ Справочник.Товары КАК Т ПО ИСТИНА ДЛЯ ИЗМЕНЕНИЯ",
            "ВЫБРАТЬ * ИЗ Справочник.Товары ОБЪЕДИНИТЬ ВСЕ ВЫБРАТЬ * ИЗ ВнешнийИсточникДанных.СтараяБаза.Таблица.Клиенты ДЛЯ ИЗМЕНЕНИЯ",
            "ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Товары КАК Т; ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Товары КАК Т ДЛЯ // комм\nИЗМЕНЕНИЯ",
            "ВЫБРАТЬ * ИЗ ВнешнийИсточникДанных.СтараяБаза.Таблица.Клиенты ДЛЯ ИЗМЕНЕНИЯ ВнешнийИсточникДанных.СтараяБаза.Таблица.Клиенты, Справочник.Товары",
            "ВЫБРАТЬ * ИЗ (ВЫБРАТЬ * ИЗ Справочник.Товары КАК Т ДЛЯ ИЗМЕНЕНИЯ) КАК П",
            "ВЫБРАТЬ * ИЗ ВнешнийИсточникДанных.СтараяБаза.Таблица.Клиенты КАК К, ВнешнийИсточникДанных.СтараяБаза.Таблица.Заказы КАК З ЛЕВОЕ СОЕДИНЕНИЕ Справочник.Товары КАК С ПО ИСТИНА ДЛЯ ИЗМЕНЕНИЯ",
            "ВЫБРАТЬ * ИЗ Справочник.Товары КАК А, Справочник.Товары КАК Б ЛЕВОЕ СОЕДИНЕНИЕ (ВЫБРАТЬ * ИЗ Справочник.Товары ДЛЯ ИЗМЕНЕНИЯ) КАК П ПО ИСТИНА",
        ] {
            assert_eq!(findings(&managed, query).len(), 1, "{query}");
        }
    }

    #[test]
    fn standalone_extension_and_foreign_namespace_header_do_not_trigger() {
        let ext_xml = "<MetaDataObject><Configuration><Properties><Name>Ext</Name>\
             <ConfigurationExtensionPurpose>Customization</ConfigurationExtensionPurpose>\
             <DataLockControlMode>Managed</DataLockControlMode></Properties>\
             <ChildObjects><CommonModule>Запросы</CommonModule></ChildObjects>\
             </Configuration></MetaDataObject>";
        let path = "CommonModules/Запросы/Ext/Module.bsl";
        let ext_diags =
            check_config_files(&[("Configuration.xml", ext_xml), (path, IN_A_MODULE)], path);
        assert!(ext_diags
            .iter()
            .all(|d| d.code != DiagnosticCode::QueryForUpdateUnderManagedLocks));

        let ext_cfg = Configuration::from_xml_str(ext_xml).expect("extension header");
        assert!(findings(&ext_cfg, NAMED).is_empty());

        let foreign_ns_xml = "<MetaDataObject xmlns=\"http://v8.1c.ru/8.3/MDClasses\" xmlns:xr=\"http://v8.1c.ru/8.3/xcf/readable\">\
             <Configuration><Properties><Name>Тест</Name>\
             <xr:DataLockControlMode>Managed</xr:DataLockControlMode></Properties>\
             <ChildObjects><CommonModule>Запросы</CommonModule></ChildObjects>\
             </Configuration></MetaDataObject>";
        let foreign_diags =
            check_config_files(&[("Configuration.xml", foreign_ns_xml), (path, IN_A_MODULE)], path);
        assert!(foreign_diags
            .iter()
            .all(|d| d.code != DiagnosticCode::QueryForUpdateUnderManagedLocks));
    }

    #[test]
    fn extension_change_and_validate_only_reports_inserted_for_update() {
        let base_header = "<MetaDataObject><Configuration><Properties><Name>База</Name>\
             <DataLockControlMode>Managed</DataLockControlMode></Properties></Configuration></MetaDataObject>";
        let q = "З = Новый Запрос(\"ВЫБРАТЬ Т.Ссылка ИЗ Справочник.Товары КАК Т ДЛЯ ИЗМЕНЕНИЯ\");\nЗ.Выполнить();\n";

        let mut f_clean = test_fixture::CfeFixtureBuilder::new(base_header);
        f_clean
            .add_base_module("Caller", &format!("Процедура Цель() Экспорт\n{q}КонецПроцедуры\n"))
            .add_extension("Own", "");
        let ext_clean = format!(
            "&ИзменениеИКонтроль(\"Цель\")\nПроцедура Расш_Цель()\n{q}#Вставка\nА = 1;\n#КонецВставки\nКонецПроцедуры\n"
        );
        let clean_diags = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            &ext_clean,
            f_clean.build(),
            &[],
            DiagnosticsConfig::all_enabled(),
            |_| {},
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        );
        assert_eq!(
            clean_diags
                .iter()
                .filter(|d| d.code == DiagnosticCode::QueryForUpdateUnderManagedLocks)
                .count(),
            0
        );

        let mut f_inserted = test_fixture::CfeFixtureBuilder::new(base_header);
        f_inserted
            .add_base_module("Caller", "Процедура Цель() Экспорт\nА = 1;\nКонецПроцедуры\n")
            .add_extension("Own", "");
        let ext_inserted = format!(
            "&ИзменениеИКонтроль(\"Цель\")\nПроцедура Расш_Цель()\nА = 1;\n#Вставка\n{q}#КонецВставки\nКонецПроцедуры\n"
        );
        let inserted_diags = crate::test_utils::check_cfe_at_with_db(
            "CommonModules/Caller/Ext/Module.bsl",
            &ext_inserted,
            f_inserted.build(),
            &[],
            DiagnosticsConfig::all_enabled(),
            |_| {},
            |db, ctx| crate::file_diagnostics(db, ctx.file_id, ctx.config),
        );
        assert_eq!(
            inserted_diags
                .iter()
                .filter(|d| d.code == DiagnosticCode::QueryForUpdateUnderManagedLocks)
                .count(),
            1
        );
    }
}
