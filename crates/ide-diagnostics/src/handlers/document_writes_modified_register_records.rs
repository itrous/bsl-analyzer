use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};
use bsl_metadata::{MdoType, ModuleType, ObjectBelonging, RegisterRecordsWriting};
use hir::ModuleMetadata;

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Minor,
    scope: DiagnosticScope::Bsl,
    modules: &[ModuleType::ObjectModule],
    minutes_to_fix: 10,
    activated_by_default: false,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Design],
    can_locate_on_project: true,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub fn from_metadata(metadata: &ModuleMetadata, ctx: &DiagnosticsContext) -> Vec<Diagnostic> {
    let code = DiagnosticCode::DocumentWritesModifiedRegisterRecords;
    if ctx.is_disabled_with_metadata(code) || metadata.module_type != ModuleType::ObjectModule {
        return Vec::new();
    }
    // An adopted document is reported in the module of the configuration that owns it.
    let Some(document) = metadata.mdo.as_ref().filter(|object| {
        object.mdo_type == MdoType::Document && object.object_belonging == ObjectBelonging::Own
    }) else {
        return Vec::new();
    };
    if document.effective_register_records_writing() != Some(RegisterRecordsWriting::Modified)
        || document.register_records.is_empty()
    {
        return Vec::new();
    }

    vec![Diagnostic {
        code,
        message: format!(
            "У документа «{}» запись движений при проведении: «Записывать модифицированные». \
             Платформа сама записывает все изменённые наборы, поэтому признак `Записывать` не \
             управляет автоматической записью движений. Выберите «Записывать выбранные» и для \
             автоматической записи наборов устанавливайте `Записывать = Истина`",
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
    use crate::standards::message_with_standards;
    use crate::test_utils::{check_config_files, check_metadata_diagnostic_with_config};
    use crate::{Diagnostic, DiagnosticCode, DiagnosticsConfig};
    use bsl_metadata::{
        DocumentPosting, MdoType, MetadataObject, ModuleType, ObjectBelonging,
        RegisterRecordsWriting,
    };
    use hir::ModuleMetadata;
    use std::sync::Arc;

    const MODULE: &str = "Documents/Поступление/Ext/ObjectModule.bsl";
    const RECORDS: &str = r#"<RegisterRecords><xr:Item xsi:type="xr:MDObjectRef">AccumulationRegister.Партии</xr:Item></RegisterRecords>"#;

    fn check(properties: &str) -> Vec<Diagnostic> {
        let document = format!(
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:xr="http://v8.1c.ru/8.3/xcf/readable" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><Document uuid="10000000-0000-0000-0000-000000000001"><Properties><Name>Поступление</Name>{properties}</Properties><ChildObjects/></Document></MetaDataObject>"#
        );
        let header = "<MetaDataObject><Configuration><Properties><Name>Тест</Name></Properties>\
                      <ChildObjects><Document>Поступление</Document></ChildObjects>\
                      </Configuration></MetaDataObject>";
        check_config_files(
            &[
                ("Configuration.xml", header),
                ("Documents/Поступление.xml", &document),
                (MODULE, "Процедура ОбработкаПроведения(Отказ, Режим)\nКонецПроцедуры\n"),
            ],
            MODULE,
        )
        .into_iter()
        .filter(|d| d.code == DiagnosticCode::DocumentWritesModifiedRegisterRecords)
        .collect()
    }

    fn writing(mode: &str) -> String {
        format!("<RegisterRecordsWritingOnPost>{mode}</RegisterRecordsWritingOnPost>")
    }

    fn make_doc_metadata(belonging: ObjectBelonging) -> ModuleMetadata {
        let mut doc = MetadataObject::new(MdoType::Document, "Поступление");
        doc.set_object_belonging(belonging);
        doc.set_register_records(vec![(MdoType::AccumulationRegister, "Партии".to_string())]);
        doc.posting = Some(DocumentPosting::Allow);
        doc.register_records_writing = Some(RegisterRecordsWriting::Modified);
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
    fn reports_a_posted_document_that_writes_modified_records() {
        let modified = writing("WriteModified");
        for posting in ["<Posting>Allow</Posting>", ""] {
            let found = check(&format!("{posting}{modified}{RECORDS}"));
            assert_eq!(found.len(), 1, "{posting} {found:#?}");
            assert!(found[0].message.contains("«Поступление»"), "{}", found[0].message);
            assert_eq!(found[0].range, syntax::MODULE_RANGE);
            let with_std = message_with_standards(found[0].code, &found[0].message);
            assert!(
                !with_std.contains("(#std450) (Стандарт 450:"),
                "standard suffix must not be duplicated: {with_std}"
            );
            assert!(with_std.contains("Стандарт 450"), "{with_std}");
        }
    }

    #[test]
    fn stays_silent_for_selected_records_without_posting_and_foreign_namespace_tags() {
        let modified = writing("WriteModified");
        for properties in [
            format!("<Posting>Allow</Posting>{}{RECORDS}", writing("WriteSelected")),
            format!("<Posting>Allow</Posting>{RECORDS}"),
            format!("<Posting>Deny</Posting>{modified}{RECORDS}"),
            format!("<Posting>Allow</Posting>{modified}"),
            format!(
                r#"<v:Posting xmlns:v="urn:vendor">Allow</v:Posting><Posting>Deny</Posting>{modified}{RECORDS}"#
            ),
            format!(
                r#"<Posting>Allow</Posting><v:RegisterRecordsWritingOnPost xmlns:v="urn:vendor">WriteModified</v:RegisterRecordsWritingOnPost>{RECORDS}"#
            ),
            format!(
                r#"<v:Posting xmlns:v="urn:vendor">Deny</v:Posting><Posting>Allow</Posting>{modified}<v:RegisterRecords xmlns:v="urn:vendor"><xr:Item>AccumulationRegister.Партии</xr:Item></v:RegisterRecords><RegisterRecords/>"#
            ),
            format!(
                r#"<Posting>Allow</Posting>{modified}<RegisterRecords><v:Item xmlns:v="urn:vendor">AccumulationRegister.Партии</v:Item></RegisterRecords>"#
            ),
        ] {
            let found = check(&properties);
            assert!(found.is_empty(), "{properties}: {found:#?}");
        }
    }

    #[test]
    fn disabled_by_default_and_skips_adopted_document() {
        let own = make_doc_metadata(ObjectBelonging::Own);
        assert!(
            check_metadata_diagnostic_with_config(
                own.clone(),
                "",
                DiagnosticsConfig::default(),
                from_metadata,
            )
            .is_empty(),
            "rule must be off by default"
        );
        assert_eq!(
            check_metadata_diagnostic_with_config(
                own,
                "",
                DiagnosticsConfig::all_enabled(),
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
                DiagnosticsConfig::all_enabled(),
                from_metadata,
            )
            .is_empty(),
            "adopted document must not be reported in extension module"
        );
    }

    #[test]
    fn reports_edt_document_with_write_modified() {
        let config_mdo = r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000001"><name>Тест</name><documents>Document.Поступление</documents></mdclass:Configuration>"#;
        let doc_mdo = r#"<mdclass:Document xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="10000000-0000-0000-0000-000000000001"><name>Поступление</name><registerRecords>AccumulationRegister.Партии</registerRecords><registerRecordsWritingOnPost>WriteModified</registerRecordsWritingOnPost></mdclass:Document>"#;
        let module = "src/Documents/Поступление/ObjectModule.bsl";
        let found: Vec<_> = check_config_files(
            &[
                ("src/Configuration/Configuration.mdo", config_mdo),
                ("src/Documents/Поступление/Поступление.mdo", doc_mdo),
                (module, "Процедура ОбработкаПроведения(Отказ, Режим)\nКонецПроцедуры\n"),
            ],
            module,
        )
        .into_iter()
        .filter(|d| d.code == DiagnosticCode::DocumentWritesModifiedRegisterRecords)
        .collect();
        assert_eq!(found.len(), 1, "{found:#?}");
        assert_eq!(found[0].range, syntax::MODULE_RANGE);
    }
}
