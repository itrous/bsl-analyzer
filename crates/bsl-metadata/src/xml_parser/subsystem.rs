use std::str::FromStr;

use crate::error::{MetadataError, Result};
use crate::metadata_object::MdoType;
use crate::subsystem::Subsystem;

use super::helpers::{
    child_text, find_child, find_mdo_element, is_edt_mdclass_root, parse_edt_extension_ownership,
    parse_xml,
};

/// Parse a subsystem `.xml` file: its name, its `<Content>` member objects (each a
/// `Type.Name` MDObjectRef), and its directly-nested child subsystems.
pub fn parse_subsystem_xml(xml: &str) -> Result<Subsystem> {
    let _span = tracing::debug_span!("parse_subsystem_xml").entered();

    let doc = parse_xml(xml)?;
    let root = doc.root_element();
    if is_edt_mdclass_root(root) {
        if root.tag_name().name() != "Subsystem" {
            return Err(MetadataError::InvalidFormat(format!(
                "expected a Subsystem element, found {}",
                root.tag_name().name()
            )));
        }
        let name = child_text(root, "name").unwrap_or("").to_string();
        let mut content = Vec::new();
        let mut content_refs = Vec::new();
        for item in root.children().filter(|n| n.is_element() && n.tag_name().name() == "content") {
            if let Some(raw) = item.text().map(str::trim).filter(|s| !s.is_empty()) {
                content_refs.push(raw.to_string());
                if let Some((mdo_type, obj_name)) = parse_mdo_ref(raw) {
                    content.push((mdo_type, obj_name));
                }
            }
        }
        let child_subsystems: Vec<String> = root
            .children()
            .filter(|n| n.is_element() && n.tag_name().name() == "subsystems")
            .filter_map(|n| n.text().map(str::trim))
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        let mut subsystem =
            Subsystem::new(name).with_content(content).with_child_subsystems(child_subsystems);
        (subsystem.object_belonging, subsystem.extended_configuration_object) =
            parse_edt_extension_ownership(root);
        subsystem.picture = find_child(root, "picture").map(|n| {
            child_text(n, "picture").or_else(|| n.text()).unwrap_or_default().trim().to_string()
        });
        subsystem.content_refs = Some(content_refs);
        subsystem.content_unread = false;
        subsystem.uuid = root.attribute("uuid").and_then(|v| uuid::Uuid::parse_str(v).ok());
        return Ok(subsystem);
    }
    let mdo = find_mdo_element(&doc)
        .ok_or_else(|| MetadataError::InvalidFormat("No metadata element found".to_string()))?;
    // Only a `<Subsystem>` element is a subsystem — a different metadata object that happens
    // to sit under a `Subsystems/` directory (or a malformed file) must be rejected, not
    // silently treated as a subsystem.
    if mdo.tag_name().name() != "Subsystem" {
        return Err(MetadataError::InvalidFormat(format!(
            "expected a Subsystem element, found {}",
            mdo.tag_name().name()
        )));
    }
    let props = find_child(mdo, "Properties")
        .ok_or_else(|| MetadataError::InvalidFormat("Subsystem missing Properties".to_string()))?;

    let name = child_text(props, "Name").unwrap_or("").to_string();

    let mut content = Vec::new();
    if let Some(content_node) = find_child(props, "Content") {
        for item in
            content_node.children().filter(|n| n.is_element() && n.tag_name().name() == "Item")
        {
            if let Some((mdo_type, obj_name)) =
                item.text().and_then(|raw| parse_mdo_ref(raw.trim()))
            {
                content.push((mdo_type, obj_name));
            }
        }
    }

    let mut child_subsystems = Vec::new();
    if let Some(children_node) = find_child(mdo, "ChildObjects") {
        for child in children_node
            .children()
            .filter(|n| n.is_element() && n.tag_name().name() == "Subsystem")
        {
            if let Some(text) = child.text() {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    child_subsystems.push(trimmed.to_string());
                }
            }
        }
    }

    let mut subsystem =
        Subsystem::new(name).with_content(content).with_child_subsystems(child_subsystems);
    subsystem.picture =
        find_child(props, "Picture").map(|node| node.text().unwrap_or_default().to_string());
    subsystem.content_refs = find_child(props, "Content").and_then(|node| {
        node.children()
            .filter(|child| child.is_element())
            .map(|child| {
                (child.tag_name().name() == "Item")
                    .then(|| child.text().map(str::to_owned))
                    .flatten()
            })
            .collect()
    });
    subsystem.uuid = mdo.attribute("uuid").and_then(|value| uuid::Uuid::parse_str(value).ok());
    (subsystem.object_belonging, subsystem.extended_configuration_object) =
        super::helpers::parse_extension_ownership(props);
    subsystem.content_unread = subsystem.content_refs.is_none();
    Ok(subsystem)
}

/// Parse a `Type.Name` metadata reference (e.g. `Catalog.Пользователи`) from a subsystem's
/// `<Content>` into a recognised `(MdoType, name)`. The prefix is the English MDObjectRef
/// type; unknown types (or malformed refs) are skipped so an unparseable member never
/// invents an edge.
fn parse_mdo_ref(raw: &str) -> Option<(MdoType, String)> {
    let Some((prefix, name)) = raw.split_once('.') else {
        if !raw.is_empty() {
            tracing::debug!(raw, "subsystem content ref has no type prefix; skipped");
        }
        return None;
    };
    if name.is_empty() {
        return None;
    }
    match MdoType::from_str(prefix) {
        Ok(mdo_type) => Some((mdo_type, name.to_string())),
        Err(_) => {
            tracing::debug!(raw, prefix, "subsystem content ref has unknown type; skipped");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_name_content_and_children() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns:xr="http://v8.1c.ru/8.3/xcf/readable" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
  <Subsystem uuid="00000000-0000-0000-0000-000000000000">
    <Properties>
      <Name>Администрирование</Name>
      <Content>
        <xr:Item xsi:type="xr:MDObjectRef">Catalog.Пользователи</xr:Item>
        <xr:Item xsi:type="xr:MDObjectRef">Document.КорректировкаРегистров</xr:Item>
        <xr:Item xsi:type="xr:MDObjectRef">Bogus.Unknown</xr:Item>
      </Content>
    </Properties>
    <ChildObjects>
      <Subsystem>ФизическиеЛица</Subsystem>
    </ChildObjects>
  </Subsystem>
</MetaDataObject>"#;
        let sub = parse_subsystem_xml(xml).unwrap();
        assert_eq!(sub.name(), "Администрирование");
        assert_eq!(
            sub.content(),
            &[
                (MdoType::Catalog, "Пользователи".to_string()),
                (MdoType::Document, "КорректировкаРегистров".to_string()),
            ],
            "recognised refs parse; an unknown type is skipped, not guessed"
        );
        assert_eq!(sub.child_subsystems(), &["ФизическиеЛица".to_string()]);
    }

    #[test]
    fn rejects_a_non_subsystem_root() {
        // A different metadata object that happens to have <Properties> must not be parsed
        // as a subsystem (e.g. a stray file under a Subsystems/ directory).
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject>
  <Catalog uuid="00000000-0000-0000-0000-000000000000">
    <Properties>
      <Name>Справочник1</Name>
    </Properties>
  </Catalog>
</MetaDataObject>"#;
        assert!(parse_subsystem_xml(xml).is_err(), "a non-Subsystem root must be rejected");
    }

    #[test]
    fn edt_subsystem_parses_picture_ref_content_children_and_defaults() {
        let xml = r#"<mdclass:Subsystem xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:core="http://g5.1c.ru/v8/dt/mcore" xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="86e05022-b8c0-4115-b7db-bc4853c53e50">
            <name>CRMИМаркетинг</name>
            <picture xsi:type="core:PictureRef">
                <picture>CommonPicture.РазделМаркетинг16</picture>
            </picture>
            <content>Catalog.Пользователи</content>
            <content>Document.ЗаказКлиента</content>
            <subsystems>CRM</subsystems>
        </mdclass:Subsystem>"#;
        let sub = parse_subsystem_xml(xml).unwrap();
        assert_eq!(sub.name(), "CRMИМаркетинг");
        assert_eq!(sub.picture.as_deref(), Some("CommonPicture.РазделМаркетинг16"));
        assert_eq!(
            sub.content(),
            &[
                (MdoType::Catalog, "Пользователи".to_string()),
                (MdoType::Document, "ЗаказКлиента".to_string()),
            ]
        );
        assert_eq!(sub.child_subsystems(), &["CRM".to_string()]);

        let own_no_pic = r#"<mdclass:Subsystem xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="86e05022-b8c0-4115-b7db-bc4853c53e51"><name>Пустая</name></mdclass:Subsystem>"#;
        assert_eq!(parse_subsystem_xml(own_no_pic).unwrap().picture, None);

        let adopted_no_pic = r#"<mdclass:Subsystem xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="86e05022-b8c0-4115-b7db-bc4853c53e52"><name>Заимств</name><objectBelonging>Adopted</objectBelonging></mdclass:Subsystem>"#;
        assert_eq!(parse_subsystem_xml(adopted_no_pic).unwrap().picture, None);
    }
}
