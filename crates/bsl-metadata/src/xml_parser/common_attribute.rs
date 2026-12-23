use rustc_hash::FxHashMap;
use stdx::case::CaseExt;

use crate::common_attribute::{
    classify_content_reference, CommonAttribute, CommonAttributeUse,
    ConfigurationExtensionsSeparation, ContentTarget, SeparatedDataUse,
};
use crate::error::{MetadataError, Result};
use crate::metadata_object::AttributeType;

use super::helpers::{
    child_text, edt_child_text, edt_extension_node, edt_extension_prop_active, edt_find_child,
    find_child, find_mdo_element, is_edt_mdclass_root, parse_edt_extension_ownership,
    parse_object_belonging, parse_xml,
};
use super::type_parser::{parse_edt_effective_type, parse_type_xml};
use uuid::Uuid;

pub fn parse_common_attribute_xml(xml: &str) -> Result<CommonAttribute> {
    let doc = parse_xml(xml)?;
    let root = doc.root_element();
    if is_edt_mdclass_root(root) {
        if root.tag_name().name() != "CommonAttribute" {
            return Err(MetadataError::InvalidFormat(
                "No CommonAttribute element found".to_string(),
            ));
        }
        let name = edt_child_text(root, "name").map(str::trim).unwrap_or("").to_string();
        if name.is_empty() {
            return Err(MetadataError::InvalidFormat("CommonAttribute without a Name".to_string()));
        }
        let (object_belonging, extended_configuration_object) = parse_edt_extension_ownership(root);
        let is_own = object_belonging == crate::enums::ObjectBelonging::Own;
        let ext = edt_extension_node(root);
        let effective_type = parse_edt_effective_type(root, "type", "typeExtension")?;
        let attr_type_present = effective_type.is_some();
        let attr_type = effective_type.unwrap_or(AttributeType::Unknown);
        // Per `MdClass.xcore` EMF first-literal defaults on Own (or active-extension) CommonAttribute:
        // `autoUse=Use`, `dataSeparation=Separate`,
        // `configurationExtensionsSeparation=Separate`, `separatedDataUse=Independently`.
        // Explicitly present empty tags (e.g. `<dataSeparation/>`) stay unknown instead
        // of silently falling back to the omitted-property default.
        let prop_active = |tag: &str| is_own || edt_extension_prop_active(ext, tag);
        let auto_use = match edt_find_child(root, "autoUse") {
            Some(node) => node.text().map(str::trim) == Some("Use"),
            None => prop_active("autoUse"),
        };
        let data_separation_node = edt_find_child(root, "dataSeparation");
        let data_separation_active = prop_active("dataSeparation");
        let data_separation_present = data_separation_node.is_some() || data_separation_active;
        let data_separation = match data_separation_node {
            Some(node) => match node.text().map(str::trim) {
                Some("Separate") => Some(true),
                Some("DontUse") => Some(false),
                _ => None,
            },
            None if data_separation_active => Some(true),
            None => None,
        };
        let configuration_extensions_separation =
            match edt_find_child(root, "configurationExtensionsSeparation") {
                Some(node) => match node.text().map(str::trim) {
                    Some("Separate") => Some(ConfigurationExtensionsSeparation::Separate),
                    Some("DontUse") => Some(ConfigurationExtensionsSeparation::DontUse),
                    _ => None,
                },
                None if prop_active("configurationExtensionsSeparation") => {
                    Some(ConfigurationExtensionsSeparation::Separate)
                }
                None => None,
            };
        let separated_data_use_node = edt_find_child(root, "separatedDataUse");
        let separated_data_use_active = prop_active("separatedDataUse");
        let separated_data_use_present =
            separated_data_use_node.is_some() || separated_data_use_active;
        let separated_data_use = match separated_data_use_node {
            Some(node) => match node.text().map(str::trim) {
                Some("Independently") => Some(SeparatedDataUse::Independently),
                Some("IndependentlyAndSimultaneously") => {
                    Some(SeparatedDataUse::IndependentlyAndSimultaneously)
                }
                _ => None,
            },
            None if separated_data_use_active => Some(SeparatedDataUse::Independently),
            None => None,
        };
        let mut content = FxHashMap::default();
        let mut unattributed_members = false;
        for item in root.children().filter(|n| {
            n.is_element() && n.tag_name().namespace().is_none() && n.tag_name().name() == "content"
        }) {
            let reference = edt_child_text(item, "metadata").map(str::trim).unwrap_or("");
            // In EDT `CommonAttributeContentItem`, `<use>` defaults to `Auto` when omitted.
            let usage = match edt_child_text(item, "use").map(str::trim) {
                Some("Use") => Some(CommonAttributeUse::Use),
                Some("DontUse") => Some(CommonAttributeUse::DontUse),
                Some("Auto") | None => Some(CommonAttributeUse::Auto),
                _ => None,
            };
            match (classify_content_reference(reference), usage) {
                (ContentTarget::Object(mdo_type, object), Some(usage)) => {
                    content.insert((mdo_type, object.fold_lower()), usage);
                }
                (ContentTarget::Ignored, _) => {}
                (ContentTarget::Object(..), None) => unattributed_members = true,
                (ContentTarget::Unknown, Some(CommonAttributeUse::Use) | None) => {
                    unattributed_members = true;
                }
                (
                    ContentTarget::Unknown,
                    Some(CommonAttributeUse::DontUse | CommonAttributeUse::Auto),
                ) => {}
            }
        }
        return Ok(CommonAttribute {
            name,
            uuid: root.attribute("uuid").and_then(|v| v.parse::<Uuid>().ok()),
            object_belonging,
            extended_configuration_object,
            attr_type,
            attr_type_present,
            auto_use,
            data_separation,
            data_separation_present,
            configuration_extensions_separation,
            separated_data_use,
            separated_data_use_present,
            content,
            unattributed_members,
        });
    }
    let mdo =
        find_mdo_element(&doc).filter(|n| n.tag_name().name() == "CommonAttribute").ok_or_else(
            || MetadataError::InvalidFormat("No CommonAttribute element found".to_string()),
        )?;
    let props = find_child(mdo, "Properties").ok_or_else(|| {
        MetadataError::InvalidFormat("CommonAttribute missing Properties".to_string())
    })?;

    let name = child_text(props, "Name").map(str::trim).unwrap_or("").to_string();
    if name.is_empty() {
        return Err(MetadataError::InvalidFormat("CommonAttribute without a Name".to_string()));
    }
    let _span = tracing::debug_span!("parse_common_attribute_xml", name = %name).entered();

    let type_node = find_child(props, "Type");
    let attr_type = match type_node {
        Some(type_node) => parse_type_xml(type_node)?,
        None => AttributeType::Unknown,
    };

    // An adopted attribute in an extension carries no AutoUse of its own; its Content then
    // lists exactly the extension objects it applies to, which is the `DontUse` reading.
    let auto_use = child_text(props, "AutoUse").is_some_and(|s| s.trim() == "Use");
    let data_separation_value = child_text(props, "DataSeparation");
    let data_separation_present = data_separation_value.is_some();
    let data_separation = match data_separation_value.map(str::trim) {
        Some("Separate") => Some(true),
        Some("DontUse") => Some(false),
        _ => None,
    };
    let configuration_extensions_separation =
        match child_text(props, "ConfigurationExtensionsSeparation").map(str::trim) {
            Some("Separate") => Some(ConfigurationExtensionsSeparation::Separate),
            Some("DontUse") => Some(ConfigurationExtensionsSeparation::DontUse),
            _ => None,
        };
    let separated_data_use_value = child_text(props, "SeparatedDataUse");
    let separated_data_use_present = separated_data_use_value.is_some();
    let separated_data_use = match separated_data_use_value.map(str::trim) {
        Some("Independently") => Some(SeparatedDataUse::Independently),
        Some("IndependentlyAndSimultaneously") => {
            Some(SeparatedDataUse::IndependentlyAndSimultaneously)
        }
        _ => None,
    };
    let object_belonging = parse_object_belonging(props);

    let mut content = FxHashMap::default();
    let mut unattributed_members = false;
    if let Some(content_node) = find_child(props, "Content") {
        let items =
            content_node.children().filter(|n| n.is_element() && n.tag_name().name() == "Item");
        for item in items {
            let reference = child_text(item, "Metadata").map(str::trim).unwrap_or("");
            let usage = match child_text(item, "Use").map(str::trim) {
                Some("Use") => Some(CommonAttributeUse::Use),
                Some("DontUse") => Some(CommonAttributeUse::DontUse),
                Some("Auto") => Some(CommonAttributeUse::Auto),
                _ => None,
            };
            match (classify_content_reference(reference), usage) {
                (ContentTarget::Object(mdo_type, object), Some(usage)) => {
                    content.insert((mdo_type, object.fold_lower()), usage);
                }
                (ContentTarget::Ignored, _) => {}
                // An unreadable setting on a known object: it may be the only thing that puts
                // the object into the composition.
                (ContentTarget::Object(..), None) => unattributed_members = true,
                // `DontUse` keeps an object out and `Auto` defers to `AutoUse`, so only an
                // explicit or unreadable `Use` could have put the unknown object in.
                (ContentTarget::Unknown, Some(CommonAttributeUse::Use) | None) => {
                    unattributed_members = true
                }
                (
                    ContentTarget::Unknown,
                    Some(CommonAttributeUse::DontUse | CommonAttributeUse::Auto),
                ) => {}
            }
        }
    }

    tracing::debug!(
        name = %name,
        auto_use,
        data_separation = ?data_separation,
        content = content.len(),
        unattributed_members,
        "parsed common attribute"
    );

    Ok(CommonAttribute {
        name,
        uuid: mdo.attribute("uuid").and_then(|value| value.parse::<Uuid>().ok()),
        object_belonging,
        extended_configuration_object: child_text(props, "ExtendedConfigurationObject")
            .and_then(|value| value.trim().parse::<Uuid>().ok()),
        attr_type,
        attr_type_present: type_node.is_some(),
        auto_use,
        data_separation,
        data_separation_present,
        configuration_extensions_separation,
        separated_data_use,
        separated_data_use_present,
        content,
        unattributed_members,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::enums::ObjectBelonging;
    use crate::metadata_object::MdoType;

    const SEPARATOR: &str = include_str!(
        "../../fixtures/common_attributes/CommonAttributes/ОбластьДанныхОсновныеДанные.xml"
    );
    const PLAIN: &str =
        include_str!("../../fixtures/common_attributes/CommonAttributes/Организация.xml");
    const ADOPTED: &str = include_str!(
        "../../fixtures/extension_common_attributes/extensions/explicit-use/CommonAttributes/AreaUse.xml"
    );

    #[test]
    fn reads_a_data_separator_with_auto_use() {
        let attr = parse_common_attribute_xml(SEPARATOR).expect("separator parses");
        assert_eq!(attr.name, "ОбластьДанныхОсновныеДанные");
        assert_eq!(attr.data_separation, Some(true));
        assert!(attr.auto_use);
        assert_eq!(attr.separated_data_use, Some(SeparatedDataUse::IndependentlyAndSimultaneously));
        assert_eq!(attr.attr_type, AttributeType::Number { precision: 7, scale: 0 });
        assert_eq!(
            attr.content.get(&(MdoType::Catalog, "справочникбезразделения".to_string())),
            Some(&CommonAttributeUse::DontUse)
        );
        assert!(!attr.unattributed_members);
    }

    #[test]
    fn reads_a_plain_attribute_with_explicit_content() {
        let attr = parse_common_attribute_xml(PLAIN).expect("plain attribute parses");
        assert_eq!(attr.name, "Организация");
        assert_eq!(attr.data_separation, Some(false));
        assert!(!attr.auto_use);
        assert_eq!(attr.includes(MdoType::Document, "Документ1"), Some(true));
        assert_eq!(attr.includes(MdoType::Catalog, "Справочник1"), Some(true));
        assert_eq!(attr.includes(MdoType::Catalog, "СправочникБезРазделения"), Some(false));
    }

    #[test]
    fn reads_native_identity_and_adopted_uuid_without_inventing_properties() {
        let adopted = parse_common_attribute_xml(ADOPTED).expect("adopted attribute parses");
        assert_eq!(adopted.object_belonging, ObjectBelonging::Adopted);
        assert_eq!(
            adopted.uuid.map(|uuid| uuid.to_string()).as_deref(),
            Some("8b941747-e6e8-5f4a-9033-73e47408aada")
        );
        assert_eq!(
            adopted.extended_configuration_object.map(|uuid| uuid.to_string()).as_deref(),
            Some("7414a345-b3cf-5561-85e9-50d27d974c17")
        );
        assert!(!adopted.attr_type_present);
        assert!(!adopted.data_separation_present);
        assert!(!adopted.separated_data_use_present);
        assert_eq!(adopted.attr_type, AttributeType::Unknown);
        assert_eq!(adopted.data_separation, None);
        assert_eq!(adopted.separated_data_use, None);
    }

    #[test]
    fn invalid_values_are_unknown_not_documented_defaults() {
        let xml = SEPARATOR.replace(
            "<SeparatedDataUse>IndependentlyAndSimultaneously</SeparatedDataUse>",
            "<SeparatedDataUse>Unexpected</SeparatedDataUse>",
        );
        let attr = parse_common_attribute_xml(&xml).expect("unknown enum value remains parseable");
        assert!(attr.separated_data_use_present);
        assert_eq!(attr.separated_data_use, None);
    }

    #[test]
    fn unknown_reference_with_use_leaves_membership_open() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:xr="http://v8.1c.ru/8.3/xcf/readable" xmlns:v8="http://v8.1c.ru/8.1/data/core">
    <CommonAttribute uuid="2dfd1ee1-6abb-4b03-b03e-08354ff0f6fc">
        <Properties>
            <Name>Странный</Name>
            <Type><v8:Type>xs:boolean</v8:Type></Type>
            <Content>
                <xr:Item>
                    <xr:Metadata>НовыйВидОбъекта.Х</xr:Metadata>
                    <xr:Use>Use</xr:Use>
                </xr:Item>
                <xr:Item>
                    <xr:Metadata>НовыйВидОбъекта.Y</xr:Metadata>
                    <xr:Use>DontUse</xr:Use>
                </xr:Item>
            </Content>
            <AutoUse>DontUse</AutoUse>
            <DataSeparation>DontUse</DataSeparation>
        </Properties>
    </CommonAttribute>
</MetaDataObject>"#;
        let attr = parse_common_attribute_xml(xml).expect("parses");
        assert!(attr.unattributed_members);
        assert_eq!(attr.includes(MdoType::Catalog, "Любой"), None);
    }

    #[test]
    fn unknown_reference_with_auto_follows_auto_use() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:xr="http://v8.1c.ru/8.3/xcf/readable" xmlns:v8="http://v8.1c.ru/8.1/data/core">
    <CommonAttribute uuid="2dfd1ee1-6abb-4b03-b03e-08354ff0f6fc">
        <Properties>
            <Name>Странный</Name>
            <Type><v8:Type>xs:boolean</v8:Type></Type>
            <Content>
                <xr:Item>
                    <xr:Metadata>НовыйВидОбъекта.Х</xr:Metadata>
                    <xr:Use>Auto</xr:Use>
                </xr:Item>
            </Content>
            <AutoUse>DontUse</AutoUse>
            <DataSeparation>DontUse</DataSeparation>
        </Properties>
    </CommonAttribute>
</MetaDataObject>"#;
        let attr = parse_common_attribute_xml(xml).expect("parses");
        assert!(!attr.unattributed_members);
        assert_eq!(attr.includes(MdoType::Catalog, "Любой"), Some(false));
    }

    #[test]
    fn a_file_without_a_name_is_rejected() {
        let xml = r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses">
    <CommonAttribute uuid="2dfd1ee1-6abb-4b03-b03e-08354ff0f6fc"><Properties/></CommonAttribute>
</MetaDataObject>"#;
        assert!(parse_common_attribute_xml(xml).is_err());
    }

    #[test]
    fn edt_common_attribute_matches_emf_defaults_and_adopted_behavior() {
        // Own separator with all EMF first-literal defaults omitted (matches ERP ОбластьДанныхОсновныеДанные).
        let own_defaults = r#"<mdclass:CommonAttribute xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="2dfd1ee1-6abb-4b03-b03e-08354ff0f6fc">
            <name>ОбластьДанныхОсновныеДанные</name>
            <type><types>Number</types><numberQualifiers><precision>7</precision></numberQualifiers></type>
            <content><metadata>Catalog.СправочникБезРазделения</metadata><use>DontUse</use></content>
            <content><metadata>Catalog.СправочникАвто</metadata></content>
        </mdclass:CommonAttribute>"#;
        let sep = parse_common_attribute_xml(own_defaults).unwrap();
        assert!(sep.auto_use);
        assert_eq!(sep.data_separation, Some(true));
        assert_eq!(
            sep.configuration_extensions_separation,
            Some(ConfigurationExtensionsSeparation::Separate)
        );
        assert_eq!(sep.separated_data_use, Some(SeparatedDataUse::Independently));
        assert_eq!(sep.includes(MdoType::Catalog, "СправочникБезРазделения"), Some(false));
        assert_eq!(sep.includes(MdoType::Catalog, "СправочникАвто"), Some(true));

        // Explicit DontUse overrides defaults.
        let explicit_plain = r#"<mdclass:CommonAttribute xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="2dfd1ee1-6abb-4b03-b03e-08354ff0f6fd">
            <name>Организация</name>
            <type><types>CatalogRef.Организации</types></type>
            <autoUse>DontUse</autoUse>
            <dataSeparation>DontUse</dataSeparation>
            <configurationExtensionsSeparation>DontUse</configurationExtensionsSeparation>
            <content><metadata>Document.Документ1</metadata><use>Use</use></content>
        </mdclass:CommonAttribute>"#;
        let plain = parse_common_attribute_xml(explicit_plain).unwrap();
        assert!(!plain.auto_use);
        assert_eq!(plain.data_separation, Some(false));
        assert_eq!(
            plain.configuration_extensions_separation,
            Some(ConfigurationExtensionsSeparation::DontUse)
        );
        assert_eq!(plain.includes(MdoType::Document, "Документ1"), Some(true));
        assert_eq!(plain.includes(MdoType::Catalog, "Другой"), Some(false));

        // Adopted common attribute keeps omitted properties unknown/false.
        let adopted_xml = r#"<mdclass:CommonAttribute xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="8b941747-e6e8-5f4a-9033-73e47408aada">
            <name>AreaUse</name>
            <objectBelonging>Adopted</objectBelonging>
            <extendedConfigurationObject>7414a345-b3cf-5561-85e9-50d27d974c17</extendedConfigurationObject>
        </mdclass:CommonAttribute>"#;
        let adopted = parse_common_attribute_xml(adopted_xml).unwrap();
        assert_eq!(adopted.object_belonging, ObjectBelonging::Adopted);
        assert!(!adopted.auto_use);
        assert_eq!(adopted.data_separation, None);
        assert_eq!(adopted.configuration_extensions_separation, None);
        assert_eq!(adopted.separated_data_use, None);

        // Explicitly present empty tags stay unknown rather than applying omitted defaults.
        let empty_tag = r#"<mdclass:CommonAttribute xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Area</name><autoUse/><dataSeparation/><configurationExtensionsSeparation/><separatedDataUse/></mdclass:CommonAttribute>"#;
        let empty = parse_common_attribute_xml(empty_tag).unwrap();
        assert!(!empty.auto_use);
        assert_eq!(empty.data_separation, None);
        assert_eq!(empty.configuration_extensions_separation, None);
        assert_eq!(empty.separated_data_use, None);
    }
}
