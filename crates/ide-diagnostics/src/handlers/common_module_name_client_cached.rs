use crate::define_common_module_name_check;
use crate::metadata::*;

define_common_module_name_check! {
    code: CommonModuleNameClientCached,
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Major,
    tags: &[MetadataTag::Standard, MetadataTag::Badpractice, MetadataTag::Unpredictable],
    clean_code_attribute: CleanCodeAttribute::Consistent,
    predicate: |m: &bsl_metadata::CommonModule, _oas| {
        crate::common_module_helpers::is_client_cached(m)
    },
    suffixes: &["клиентповтисп", "clientcached"],
    message: "Имя кэшируемого клиентского общего модуля должно оканчиваться на 'КлиентПовтИсп' или 'ClientCached'",
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::*;

    fn client_cached_module(name: &str) -> bsl_metadata::CommonModule {
        bsl_metadata::CommonModule::builder()
            .name(name)
            .global(false)
            .privileged(false)
            .server_call(false)
            .server(false)
            .external_connection(false)
            .client_ordinary_application(true)
            .client_managed_application(true)
            .return_values_reuse(bsl_metadata::ReturnValueReuse::DuringSession)
            .build()
    }

    #[test]
    fn reports_missing_client_cached_suffix() {
        let metadata = make_common_module_metadata(client_cached_module("РасчетыПовтИсп"));
        let diagnostics = check_metadata_diagnostic(metadata, "", from_metadata);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code, crate::DiagnosticCode::CommonModuleNameClientCached);
    }

    #[test]
    fn reports_keyword_not_at_end() {
        let metadata = make_common_module_metadata(client_cached_module("КлиентПовтИспРасчеты"));
        let diagnostics = check_metadata_diagnostic(metadata, "", from_metadata);
        assert_eq!(diagnostics.len(), 1);
    }

    #[test]
    fn accepts_russian_and_english_suffixes() {
        for name in ["РасчетыКлиентПовтИсп", "CalculationsClientCached"] {
            let metadata = make_common_module_metadata(client_cached_module(name));
            assert!(check_metadata_diagnostic(metadata, "", from_metadata).is_empty(), "{name}");
        }
    }

    #[test]
    fn ignores_non_cached_client_module() {
        let module = bsl_metadata::CommonModule::builder()
            .name("РасчетыКлиент")
            .client_managed_application(true)
            .client_ordinary_application(true)
            .return_values_reuse(bsl_metadata::ReturnValueReuse::DontUse)
            .build();
        let metadata = make_common_module_metadata(module);
        assert!(check_metadata_diagnostic(metadata, "", from_metadata).is_empty());
    }

    #[test]
    fn checks_ordinary_only_cached_client_module() {
        let module = bsl_metadata::CommonModule::builder()
            .name("РасчетыПовтИсп")
            .client_ordinary_application(true)
            .client_managed_application(false)
            .return_values_reuse(bsl_metadata::ReturnValueReuse::DuringSession)
            .build();
        let metadata = make_common_module_metadata(module);
        let diagnostics = check_metadata_diagnostic(metadata, "", from_metadata);
        assert_eq!(diagnostics.len(), 1);
    }
}
