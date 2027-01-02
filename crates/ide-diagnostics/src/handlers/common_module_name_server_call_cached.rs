use crate::define_common_module_name_check;
use crate::metadata::*;

define_common_module_name_check! {
    code: CommonModuleNameServerCallCached,
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Major,
    tags: &[MetadataTag::Standard, MetadataTag::Badpractice, MetadataTag::Unpredictable],
    clean_code_attribute: CleanCodeAttribute::Consistent,
    predicate: |m: &bsl_metadata::CommonModule, _oas| {
        crate::common_module_helpers::is_server_call_cached(m)
    },
    suffixes: &["вызовсервераповтисп", "servercallcached"],
    message: "Имя кэшируемого общего модуля вызова сервера должно оканчиваться на 'ВызовСервераПовтИсп' или 'ServerCallCached'",
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::*;

    fn server_call_cached_module(name: &str) -> bsl_metadata::CommonModule {
        bsl_metadata::CommonModule::builder()
            .name(name)
            .global(false)
            .privileged(false)
            .server_call(true)
            .server(true)
            .external_connection(false)
            .client_ordinary_application(false)
            .client_managed_application(false)
            .return_values_reuse(bsl_metadata::ReturnValueReuse::DuringRequest)
            .build()
    }

    #[test]
    fn reports_missing_or_misplaced_server_call_cached_suffix() {
        for name in ["ПовтИспРасчеты", "РасчетыПовтИсп", "ВызовСервераПовтИспРасчеты"]
        {
            let metadata = make_common_module_metadata(server_call_cached_module(name));
            let diagnostics = check_metadata_diagnostic(metadata, "", from_metadata);
            assert_eq!(diagnostics.len(), 1, "{name}");
            assert_eq!(
                diagnostics[0].code,
                crate::DiagnosticCode::CommonModuleNameServerCallCached
            );
        }
    }

    #[test]
    fn accepts_russian_and_english_suffixes() {
        for name in ["РасчетыВызовСервераПовтИсп", "CalculationsServerCallCached"]
        {
            let metadata = make_common_module_metadata(server_call_cached_module(name));
            assert!(check_metadata_diagnostic(metadata, "", from_metadata).is_empty(), "{name}");
        }
    }

    #[test]
    fn ignores_non_cached_server_call_module() {
        let module = bsl_metadata::CommonModule::builder()
            .name("РасчетыВызовСервера")
            .server_call(true)
            .server(true)
            .return_values_reuse(bsl_metadata::ReturnValueReuse::DontUse)
            .build();
        let metadata = make_common_module_metadata(module);
        assert!(check_metadata_diagnostic(metadata, "", from_metadata).is_empty());
    }
}
