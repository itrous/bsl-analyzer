use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};
use bsl_metadata::{DocumentPosting, MdoType, ModuleType, ObjectBelonging};
use hir::ModuleMetadata;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Minor,
    scope: DiagnosticScope::Bsl,
    modules: &[ModuleType::ObjectModule],
    minutes_to_fix: 1,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Design],
    can_locate_on_project: true,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub fn from_metadata(metadata: &ModuleMetadata, ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let code = DiagnosticCode::DocumentRealTimePostingOfCalculations;
    if ctx.is_disabled_with_metadata(code) || metadata.module_type != ModuleType::ObjectModule {
        return Vec::new();
    }
    // An adopted document is reported in the module of the configuration that owns it.
    let Some(document) = metadata.mdo.as_ref().filter(|object| {
        object.mdo_type == MdoType::Document && object.object_belonging == ObjectBelonging::Own
    }) else {
        return Vec::new();
    };
    if document.effective_real_time_posting() != Some(DocumentPosting::Allow) {
        return Vec::new();
    }
    let Some((_, register)) =
        document.register_records.iter().find(|(kind, _)| *kind == MdoType::CalculationRegister)
    else {
        return Vec::new();
    };

    vec![Diagnostic {
        code,
        message: format!(
            "Документ «{}» делает движения по регистру расчёта «{register}», а оперативное \
             проведение у него разрешено. Установите свойство «Оперативное проведение» в \
             «Запретить»",
            document.name
        ),
        severity: ctx.severity(code),
        range: syntax::MODULE_RANGE,
        tags: ctx.tags(code),
        fixes: vec![],
    }]
}

#[cfg(test)]
mod tests {
    use super::from_metadata;
    use crate::test_utils::{check_config_files, check_metadata_diagnostic_with_config};
    use crate::{Diagnostic, DiagnosticCode, DiagnosticsConfig};
    use bsl_metadata::{DocumentPosting, MdoType, MetadataObject, ModuleType, ObjectBelonging};
    use hir::ModuleMetadata;
    use std::sync::Arc;

    const MODULE: &str = "Documents/Движение/Ext/ObjectModule.bsl";

    fn check(posting: &str, real_time: &str, register: &str) -> Vec<Diagnostic> {
        let document = format!(
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:xr="http://v8.1c.ru/8.3/xcf/readable" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><Document uuid="10000000-0000-0000-0000-000000000001"><Properties><Name>Движение</Name><Posting>{posting}</Posting>{real_time}<RegisterRecords><xr:Item xsi:type="xr:MDObjectRef">{register}</xr:Item></RegisterRecords></Properties><ChildObjects/></Document></MetaDataObject>"#
        );
        let header = "<MetaDataObject><Configuration><Properties><Name>Тест</Name></Properties>\
                      <ChildObjects><Document>Движение</Document></ChildObjects>\
                      </Configuration></MetaDataObject>";
        check_config_files(
            &[
                ("Configuration.xml", header),
                ("Documents/Движение.xml", &document),
                (MODULE, "Процедура ОбработкаПроведения(Отказ, Режим)\nКонецПроцедуры\n"),
            ],
            MODULE,
        )
        .into_iter()
        .filter(|d| d.code == DiagnosticCode::DocumentRealTimePostingOfCalculations)
        .collect()
    }

    const ALLOW: &str = "<RealTimePosting>Allow</RealTimePosting>";

    fn make_doc_metadata(belonging: ObjectBelonging) -> ModuleMetadata {
        let mut doc = MetadataObject::new(MdoType::Document, "Движение");
        doc.set_object_belonging(belonging);
        doc.set_register_records(vec![(MdoType::CalculationRegister, "Начисления".to_string())]);
        doc.posting = Some(DocumentPosting::Allow);
        doc.real_time_posting = Some(DocumentPosting::Allow);
        ModuleMetadata {
            module_type: ModuleType::ObjectModule,
            execution_context: None,
            common_module: None,
            mdo: Some(Arc::new(doc)),
            register: None,
            command: None,
            http_service: None,
            web_service: None,
            integration_service: None,
            form: None,
        }
    }

    #[test]
    fn reports_real_time_posting_of_a_document_that_writes_a_calculation_register() {
        let found = check("Allow", ALLOW, "CalculationRegister.Начисления");
        assert_eq!(found.len(), 1, "{found:#?}");
        assert!(found[0].message.contains("«Начисления»"), "{}", found[0].message);
        assert_eq!(found[0].range, syntax::MODULE_RANGE);
    }

    #[test]
    fn stays_silent_without_real_time_posting_or_a_calculation_register() {
        for (posting, real_time, register) in [
            ("Allow", "<RealTimePosting>Deny</RealTimePosting>", "CalculationRegister.Начисления"),
            ("Allow", "", "CalculationRegister.Начисления"),
            (
                "Allow",
                r#"<v:RealTimePosting xmlns:v="urn:vendor">Allow</v:RealTimePosting>"#,
                "CalculationRegister.Начисления",
            ),
            ("Deny", ALLOW, "CalculationRegister.Начисления"),
            ("Allow", ALLOW, "AccumulationRegister.Начисления"),
        ] {
            let found = check(posting, real_time, register);
            assert!(found.is_empty(), "{posting} {real_time} {register}: {found:#?}");
        }
    }

    #[test]
    fn enabled_by_default_and_skips_adopted_document() {
        let own = make_doc_metadata(ObjectBelonging::Own);
        assert_eq!(
            check_metadata_diagnostic_with_config(
                own,
                "",
                DiagnosticsConfig::default(),
                from_metadata,
            )
            .len(),
            1
        );

        let adopted = make_doc_metadata(ObjectBelonging::Adopted);
        assert!(
            check_metadata_diagnostic_with_config(
                adopted,
                "",
                DiagnosticsConfig::default(),
                from_metadata,
            )
            .is_empty(),
            "adopted document must not be reported in extension module"
        );
    }

    #[test]
    fn reports_edt_document_with_explicit_real_time_posting_and_skips_omitted() {
        let config_mdo = r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000001"><name>Тест</name><documents>Document.Движение</documents></mdclass:Configuration>"#;
        let module = "src/Documents/Движение/ObjectModule.bsl";
        let run_edt = |extra: &str| {
            let doc_mdo = format!(
                r#"<mdclass:Document xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="10000000-0000-0000-0000-000000000001"><name>Движение</name><registerRecords>CalculationRegister.Начисления</registerRecords>{extra}</mdclass:Document>"#
            );
            check_config_files(
                &[
                    ("src/Configuration/Configuration.mdo", config_mdo),
                    ("src/Documents/Движение/Движение.mdo", &doc_mdo),
                    (module, "Процедура ОбработкаПроведения(Отказ, Режим)\nКонецПроцедуры\n"),
                ],
                module,
            )
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::DocumentRealTimePostingOfCalculations)
            .collect::<Vec<_>>()
        };

        let found = run_edt("<realTimePosting>Allow</realTimePosting>");
        assert_eq!(found.len(), 1, "{found:#?}");
        assert_eq!(found[0].range, syntax::MODULE_RANGE);
        assert!(run_edt("").is_empty());
        assert!(run_edt("<realTimePosting>Deny</realTimePosting>").is_empty());
        assert!(
            run_edt("<posting>Deny</posting><realTimePosting>Allow</realTimePosting>").is_empty()
        );
    }
}
