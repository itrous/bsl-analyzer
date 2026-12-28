use crate::define_metadata;
use crate::metadata::*;
use crate::{Diagnostic, DiagnosticCode, DiagnosticsContext};
use bsl_metadata::{MdoType, ModuleType, ObjectBelonging, RegisterRecordsWriting};
use hir::ModuleMetadata;
use ide_db::TextRange;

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

/// Characters of the module that carry a finding about the object as a whole.
const MARKED_CHARS: usize = 9;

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
    if document.register_records_writing != Some(RegisterRecordsWriting::Modified)
        || document.register_records.is_empty()
    {
        return Vec::new();
    }

    let end: usize = ctx.file_text().chars().take(MARKED_CHARS).map(char::len_utf8).sum();
    vec![Diagnostic {
        code,
        message: format!(
            "У документа «{}» запись движений при проведении: «Записывать модифицированные». \
             Платформа сама записывает изменённые наборы, и порядок записи движений в коде не \
             управляется. Выберите «Записывать выбранные» и устанавливайте `Записывать = Истина` \
             (#std450)",
            document.name
        ),
        severity: ctx.severity(code),
        range: TextRange::new(0.into(), (end as u32).into()),
        tags: ctx.tags(code),
        fixes: vec![],
    }]
}

#[cfg(test)]
mod tests {
    use crate::test_utils::check_config_files;
    use crate::{Diagnostic, DiagnosticCode};

    const MODULE: &str = "Documents/Поступление/Ext/ObjectModule.bsl";
    const RECORDS: &str = r#"<RegisterRecords><xr:Item xsi:type="xr:MDObjectRef">AccumulationRegister.Партии</xr:Item></RegisterRecords>"#;

    fn check(properties: &str) -> Vec<Diagnostic> {
        let document = format!(
            r#"<MetaDataObject xmlns:xr="http://v8.1c.ru/8.3/xcf/readable" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><Document uuid="10000000-0000-0000-0000-000000000001"><Properties><Name>Поступление</Name>{properties}</Properties><ChildObjects/></Document></MetaDataObject>"#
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

    #[test]
    fn reports_a_posted_document_that_writes_modified_records() {
        let modified = writing("WriteModified");
        for posting in ["<Posting>Allow</Posting>", ""] {
            let found = check(&format!("{posting}{modified}{RECORDS}"));
            assert_eq!(found.len(), 1, "{posting} {found:#?}");
            assert!(found[0].message.contains("«Поступление»"), "{}", found[0].message);
        }
    }

    #[test]
    fn stays_silent_for_selected_records_and_without_posting() {
        let modified = writing("WriteModified");
        for properties in [
            format!("<Posting>Allow</Posting>{}{RECORDS}", writing("WriteSelected")),
            format!("<Posting>Allow</Posting>{RECORDS}"),
            format!("<Posting>Deny</Posting>{modified}{RECORDS}"),
            format!("<Posting>Allow</Posting>{modified}"),
        ] {
            let found = check(&properties);
            assert!(found.is_empty(), "{properties}: {found:#?}");
        }
    }
}
