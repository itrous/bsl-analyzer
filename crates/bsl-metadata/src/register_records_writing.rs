//! Document posting and register-records writing properties.

use serde::{Deserialize, Serialize};

/// `Проведение` of a document (`Разрешить` / `Запретить`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DocumentPosting {
    /// `Разрешить` (`Allow`): the document can be posted.
    Allow,
    /// `Запретить` (`Deny`): the document cannot be posted.
    Deny,
}

impl DocumentPosting {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "Allow" => Some(Self::Allow),
            "Deny" => Some(Self::Deny),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "Allow",
            Self::Deny => "Deny",
        }
    }
}

/// `ЗаписьДвиженийПриПроведении` of a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RegisterRecordsWriting {
    /// `ЗаписыватьМодифицированные`: the platform writes every changed record set itself.
    Modified,
    /// `ЗаписыватьВыбранные`: only the sets whose `Записывать` is set.
    Selected,
}

impl RegisterRecordsWriting {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "WriteModified" => Some(Self::Modified),
            "WriteSelected" => Some(Self::Selected),
            _ => None,
        }
    }
}

impl crate::MetadataObject {
    /// Effective register-record writing mode on posting: `None` when the object is not a
    /// document, denies posting, or does not state the mode.
    pub fn effective_register_records_writing(&self) -> Option<RegisterRecordsWriting> {
        if self.mdo_type != crate::MdoType::Document || self.posting == Some(DocumentPosting::Deny)
        {
            return None;
        }
        self.register_records_writing
    }

    /// Effective real-time posting mode of a document: `None` when the object is not a
    /// document, does not allow posting, or does not state real-time posting.
    pub fn effective_real_time_posting(&self) -> Option<DocumentPosting> {
        if self.mdo_type != crate::MdoType::Document || self.posting != Some(DocumentPosting::Allow)
        {
            return None;
        }
        self.real_time_posting
    }
}

#[cfg(test)]
mod tests {
    use super::{DocumentPosting, RegisterRecordsWriting};
    use crate::xml_parser::parse_document_xml;

    const BASE_UUID: &str = "00000000-0000-0000-0000-000000000001";
    const EXT_UUID: &str = "00000000-0000-0000-0000-000000000002";

    fn designer(uuid: &str, properties: &str) -> String {
        format!(
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:xr="http://v8.1c.ru/8.3/xcf/readable" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><Document uuid="{uuid}"><Properties><Name>Sample</Name>{properties}</Properties><ChildObjects/></Document></MetaDataObject>"#
        )
    }

    fn edt(uuid: &str, body: &str) -> String {
        format!(
            r#"<mdclass:Document xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="{uuid}"><name>Sample</name>{body}</mdclass:Document>"#
        )
    }

    fn designer_adopts(properties: &str) -> String {
        designer(
            EXT_UUID,
            &format!(
                "<ObjectBelonging>Adopted</ObjectBelonging><ExtendedConfigurationObject>{BASE_UUID}</ExtendedConfigurationObject>{properties}"
            ),
        )
    }

    fn edt_adopts(body: &str) -> String {
        edt(
            EXT_UUID,
            &format!(
                "<objectBelonging>Adopted</objectBelonging><extendedConfigurationObject>{BASE_UUID}</extendedConfigurationObject>{body}"
            ),
        )
    }

    #[test]
    fn designer_and_edt_ignore_foreign_namespace_posting_and_writing() {
        let designer_xml = designer(
            BASE_UUID,
            r#"<v:Posting xmlns:v="urn:vendor">Allow</v:Posting><Posting>Deny</Posting><v:RegisterRecordsWritingOnPost xmlns:v="urn:vendor">WriteSelected</v:RegisterRecordsWritingOnPost><RegisterRecordsWritingOnPost>WriteModified</RegisterRecordsWritingOnPost>"#,
        );
        let doc = parse_document_xml(&designer_xml).unwrap();
        assert_eq!(doc.posting, Some(DocumentPosting::Deny));
        assert_eq!(doc.read_properties.posting.as_deref(), Some("Deny"));
        assert_eq!(doc.register_records_writing, Some(RegisterRecordsWriting::Modified));
        assert_eq!(doc.effective_register_records_writing(), None);

        let designer_only_foreign = designer(
            BASE_UUID,
            r#"<Posting>Allow</Posting><v:RegisterRecordsWritingOnPost xmlns:v="urn:vendor">WriteModified</v:RegisterRecordsWritingOnPost>"#,
        );
        let doc_foreign = parse_document_xml(&designer_only_foreign).unwrap();
        assert_eq!(doc_foreign.posting, Some(DocumentPosting::Allow));
        assert_eq!(doc_foreign.register_records_writing, None);
        assert_eq!(doc_foreign.effective_register_records_writing(), None);

        let edt_xml = edt(
            BASE_UUID,
            r#"<v:posting xmlns:v="urn:vendor">Deny</v:posting><posting>Allow</posting><v:registerRecordsWritingOnPost xmlns:v="urn:vendor">WriteSelected</v:registerRecordsWritingOnPost><registerRecordsWritingOnPost>WriteModified</registerRecordsWritingOnPost>"#,
        );
        let edt_doc = parse_document_xml(&edt_xml).unwrap();
        assert_eq!(edt_doc.posting, Some(DocumentPosting::Allow));
        assert_eq!(edt_doc.read_properties.posting.as_deref(), Some("Allow"));
        assert_eq!(edt_doc.register_records_writing, Some(RegisterRecordsWriting::Modified));
        assert_eq!(
            edt_doc.effective_register_records_writing(),
            Some(RegisterRecordsWriting::Modified)
        );

        let edt_only_foreign = edt(
            BASE_UUID,
            r#"<v:registerRecordsWritingOnPost xmlns:v="urn:vendor">WriteModified</v:registerRecordsWritingOnPost><v:registerRecords xmlns:v="urn:vendor">AccumulationRegister.Партии</v:registerRecords>"#,
        );
        let edt_foreign = parse_document_xml(&edt_only_foreign).unwrap();
        assert_eq!(edt_foreign.posting, Some(DocumentPosting::Allow));
        assert_eq!(edt_foreign.register_records_writing, None);
        assert_eq!(edt_foreign.effective_register_records_writing(), None);
        assert!(edt_foreign.register_records().is_empty());
    }

    #[test]
    fn extension_overlay_keeps_posting_and_writing_orthogonal() {
        // Base Allow + WriteModified, adopted overlay denies posting -> effective None.
        let mut base = parse_document_xml(&designer(
            BASE_UUID,
            "<Posting>Allow</Posting><RegisterRecordsWritingOnPost>WriteModified</RegisterRecordsWritingOnPost>",
        ))
        .unwrap();
        let deny_ext = parse_document_xml(&designer_adopts("<Posting>Deny</Posting>")).unwrap();
        assert!(deny_ext.adopts(&base));
        base.apply_extension_overlay(&deny_ext);
        assert_eq!(base.posting, Some(DocumentPosting::Deny));
        assert_eq!(base.read_properties.posting.as_deref(), Some("Deny"));
        assert_eq!(base.effective_register_records_writing(), None);

        // Second overlay re-allows posting without repeating writing mode -> inherits Modified.
        let allow_ext = parse_document_xml(&designer_adopts("<Posting>Allow</Posting>")).unwrap();
        base.apply_extension_overlay(&allow_ext);
        assert_eq!(base.posting, Some(DocumentPosting::Allow));
        assert_eq!(
            base.effective_register_records_writing(),
            Some(RegisterRecordsWriting::Modified)
        );

        // Base Deny + WriteModified, EDT overlay resets posting to default Allow via <extension>.
        let mut base_denied = parse_document_xml(&designer(
            BASE_UUID,
            "<Posting>Deny</Posting><RegisterRecordsWritingOnPost>WriteModified</RegisterRecordsWritingOnPost>",
        ))
        .unwrap();
        assert_eq!(base_denied.effective_register_records_writing(), None);
        let edt_allow =
            parse_document_xml(&edt_adopts("<extension><posting>Extended</posting></extension>"))
                .unwrap();
        base_denied.apply_extension_overlay(&edt_allow);
        assert_eq!(base_denied.posting, Some(DocumentPosting::Allow));
        assert_eq!(
            base_denied.effective_register_records_writing(),
            Some(RegisterRecordsWriting::Modified)
        );

        // Base Deny + WriteSelected, overlay sets WriteModified without Posting -> stays denied.
        let mut base_denied_selected = parse_document_xml(&designer(
            BASE_UUID,
            "<Posting>Deny</Posting><RegisterRecordsWritingOnPost>WriteSelected</RegisterRecordsWritingOnPost>",
        ))
        .unwrap();
        let ext_modified = parse_document_xml(&designer_adopts(
            "<RegisterRecordsWritingOnPost>WriteModified</RegisterRecordsWritingOnPost>",
        ))
        .unwrap();
        base_denied_selected.apply_extension_overlay(&ext_modified);
        assert_eq!(base_denied_selected.posting, Some(DocumentPosting::Deny));
        assert_eq!(
            base_denied_selected.register_records_writing,
            Some(RegisterRecordsWriting::Modified)
        );
        assert_eq!(base_denied_selected.effective_register_records_writing(), None);
    }

    #[test]
    fn real_time_posting_parses_both_layouts_ignores_foreign_ns_and_overlays() {
        let designer_doc = parse_document_xml(&designer(
            BASE_UUID,
            r#"<Posting>Allow</Posting><v:RealTimePosting xmlns:v="urn:vendor">Deny</v:RealTimePosting><RealTimePosting> Allow </RealTimePosting>"#,
        ))
        .unwrap();
        assert_eq!(designer_doc.real_time_posting, Some(DocumentPosting::Allow));
        assert_eq!(designer_doc.effective_real_time_posting(), Some(DocumentPosting::Allow));

        let designer_foreign_only = parse_document_xml(&designer(
            BASE_UUID,
            r#"<Posting>Allow</Posting><v:RealTimePosting xmlns:v="urn:vendor">Allow</v:RealTimePosting>"#,
        ))
        .unwrap();
        assert_eq!(designer_foreign_only.real_time_posting, None);
        assert_eq!(designer_foreign_only.effective_real_time_posting(), None);

        let designer_denied = parse_document_xml(&designer(
            BASE_UUID,
            "<Posting>Deny</Posting><RealTimePosting>Allow</RealTimePosting>",
        ))
        .unwrap();
        assert_eq!(designer_denied.real_time_posting, Some(DocumentPosting::Allow));
        assert_eq!(designer_denied.effective_real_time_posting(), None);

        let designer_unknown = parse_document_xml(&designer(
            BASE_UUID,
            "<Posting>Allow</Posting><RealTimePosting>Later</RealTimePosting>",
        ))
        .unwrap();
        assert_eq!(designer_unknown.real_time_posting, None);

        // Designer XML without `<Posting>` keeps `effective_real_time_posting()` unknown (`None`).
        let designer_no_posting =
            parse_document_xml(&designer(BASE_UUID, "<RealTimePosting>Allow</RealTimePosting>"))
                .unwrap();
        assert_eq!(designer_no_posting.posting, None);
        assert_eq!(designer_no_posting.real_time_posting, Some(DocumentPosting::Allow));
        assert_eq!(designer_no_posting.effective_real_time_posting(), None);

        // Foreign-namespace `<Properties>` container must not shadow the real `<Properties>`.
        let foreign_props_xml = designer(
            BASE_UUID,
            "<Posting>Allow</Posting><RealTimePosting>Deny</RealTimePosting>",
        )
        .replacen(
            "<Properties>",
            r#"<Properties xmlns="urn:vendor"><Name>Sample</Name><Posting>Allow</Posting><RealTimePosting>Allow</RealTimePosting></Properties><Properties>"#,
            1,
        );
        let foreign_props_doc = parse_document_xml(&foreign_props_xml).unwrap();
        assert_eq!(foreign_props_doc.effective_real_time_posting(), Some(DocumentPosting::Deny));

        // EDT: omitted `<posting>` defaults to `Allow`; omitted `<realTimePosting>` stays `None`.
        let edt_omitted = parse_document_xml(&edt(BASE_UUID, "")).unwrap();
        assert_eq!(edt_omitted.posting, Some(DocumentPosting::Allow));
        assert_eq!(edt_omitted.real_time_posting, None);
        assert_eq!(edt_omitted.effective_real_time_posting(), None);

        let edt_stated = parse_document_xml(&edt(
            BASE_UUID,
            r#"<v:realTimePosting xmlns:v="urn:vendor">Deny</v:realTimePosting><realTimePosting>Allow</realTimePosting>"#,
        ))
        .unwrap();
        assert_eq!(edt_stated.posting, Some(DocumentPosting::Allow));
        assert_eq!(edt_stated.real_time_posting, Some(DocumentPosting::Allow));
        assert_eq!(edt_stated.effective_real_time_posting(), Some(DocumentPosting::Allow));

        // Extension overlay changes only what it states.
        let mut base = designer_doc;
        let ext_deny =
            parse_document_xml(&designer_adopts("<RealTimePosting>Deny</RealTimePosting>"))
                .unwrap();
        base.apply_extension_overlay(&ext_deny);
        assert_eq!(base.posting, Some(DocumentPosting::Allow));
        assert_eq!(base.real_time_posting, Some(DocumentPosting::Deny));
        assert_eq!(base.effective_real_time_posting(), Some(DocumentPosting::Deny));

        let ext_empty = parse_document_xml(&edt_adopts("")).unwrap();
        base.apply_extension_overlay(&ext_empty);
        assert_eq!(base.real_time_posting, Some(DocumentPosting::Deny));

        // EDT adopted extension marking `<extension><realTimePosting>Extended</realTimePosting>`
        // with an omitted `<realTimePosting>` resets it to the EMF default `Allow`.
        let edt_ext_reset = parse_document_xml(&edt_adopts(
            "<extension><realTimePosting>Extended</realTimePosting></extension>",
        ))
        .unwrap();
        base.apply_extension_overlay(&edt_ext_reset);
        assert_eq!(base.real_time_posting, Some(DocumentPosting::Allow));
        assert_eq!(base.effective_real_time_posting(), Some(DocumentPosting::Allow));
    }
}
