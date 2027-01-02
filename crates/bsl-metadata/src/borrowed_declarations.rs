//! Declarations of one descriptor as an extension is matched against its base: the object and
//! the child kinds both storage formats spell, with the identities each one carries.
//!
//! [`crate::declaration_identity`] proves an identity and refuses a descriptor where any is
//! missing. Here a missing identity is data: the platform accepts a borrowed child without
//! `ExtendedConfigurationObject` and pairs it by name.

use crate::mdo_collections;
use crate::xml_parser::helpers::{
    child_text, edt_child_text, find_child, is_edt_mdclass_root, parse_edt_extension_ownership,
    parse_extension_ownership, parse_xml, same_ns_find_child,
};
use crate::{MdoType, ObjectBelonging, Uuid};

/// Child kinds whose pairing with the base was checked on the platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChildKind {
    Attribute,
    Dimension,
    Resource,
    TabularSection,
    EnumValue,
}

impl ChildKind {
    pub fn russian_name(self) -> &'static str {
        match self {
            Self::Attribute => "Реквизит",
            Self::Dimension => "Измерение",
            Self::Resource => "Ресурс",
            Self::TabularSection => "ТабличнаяЧасть",
            Self::EnumValue => "ЗначениеПеречисления",
        }
    }

    fn from_designer(tag: &str) -> Option<Self> {
        Some(match tag {
            "Attribute" => Self::Attribute,
            "Dimension" => Self::Dimension,
            "Resource" => Self::Resource,
            "TabularSection" => Self::TabularSection,
            "EnumValue" => Self::EnumValue,
            _ => return None,
        })
    }

    fn from_edt(tag: &str) -> Option<Self> {
        Some(match tag {
            "attributes" => Self::Attribute,
            "dimensions" => Self::Dimension,
            "resources" => Self::Resource,
            "tabularSections" => Self::TabularSection,
            "enumValues" => Self::EnumValue,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Declaration {
    pub name: String,
    pub uuid: Option<Uuid>,
    pub belonging: ObjectBelonging,
    /// The base declaration a borrowed one names, when the descriptor carries it.
    pub extends: Option<Uuid>,
    pub children: Vec<(ChildKind, Declaration)>,
}

impl Declaration {
    /// The object a descriptor declares. `None` when the text is not a readable descriptor:
    /// then nothing can be said about what it does not contain.
    pub fn from_xml(xml: &str) -> Option<Self> {
        let document = parse_xml(xml).ok()?;
        let root = document.root_element();
        if is_edt_mdclass_root(root) {
            return Self::from_edt(root);
        }
        let object = root.children().find(|node| node.is_element())?;
        (root.tag_name().name() == "MetaDataObject").then(|| Self::from_designer(object))?
    }

    fn from_designer(node: roxmltree::Node<'_, '_>) -> Option<Self> {
        let properties = find_child(node, "Properties")?;
        let (belonging, extends) = parse_extension_ownership(properties);
        let mut children = Vec::new();
        for child in find_child(node, "ChildObjects").into_iter().flat_map(|list| list.children()) {
            if let Some(kind) = ChildKind::from_designer(child.tag_name().name()) {
                children.push((kind, Self::from_designer(child)?));
            }
        }
        Self::new(node, child_text(properties, "Name"), belonging, extends, children)
    }

    fn from_edt(node: roxmltree::Node<'_, '_>) -> Option<Self> {
        let (belonging, extends) = parse_edt_extension_ownership(node);
        let mut children = Vec::new();
        for child in node.children().filter(|child| child.tag_name().namespace().is_none()) {
            if let Some(kind) = ChildKind::from_edt(child.tag_name().name()) {
                children.push((kind, Self::from_edt(child)?));
            }
        }
        Self::new(node, edt_child_text(node, "name"), belonging, extends, children)
    }

    fn new(
        node: roxmltree::Node<'_, '_>,
        name: Option<&str>,
        belonging: ObjectBelonging,
        extends: Option<Uuid>,
        children: Vec<(ChildKind, Declaration)>,
    ) -> Option<Self> {
        let name = name.map(str::trim).filter(|name| !name.is_empty())?.to_owned();
        let uuid = node.attribute("uuid").and_then(|raw| raw.parse::<Uuid>().ok());
        let known = |uuid: &Uuid| !uuid.is_nil();
        Some(Self {
            name,
            uuid: uuid.filter(known),
            belonging,
            extends: extends.filter(known),
            children,
        })
    }

    pub fn heap_bytes(&self) -> usize {
        self.name.capacity()
            + self.children.capacity() * std::mem::size_of::<(ChildKind, Self)>()
            + self.children.iter().map(|(_, child)| child.heap_bytes()).sum::<usize>()
    }
}

/// All metadata objects listed in a configuration descriptor (`Configuration.xml` or
/// `Configuration.mdo`). `None` when the descriptor is unreadable or has no child-object list.
pub fn configuration_listed_objects(xml: &str) -> Option<Vec<(MdoType, String)>> {
    let document = parse_xml(xml).ok()?;
    let root = document.root_element();
    if is_edt_mdclass_root(root) {
        if root.tag_name().name() != "Configuration" {
            return None;
        }
        let mut objects = Vec::new();
        for node in root
            .children()
            .filter(|node| node.is_element() && node.tag_name().namespace().is_none())
        {
            let tag = node.tag_name().name();
            let Some(kind) = mdo_collections::ALL.iter().find_map(|info| {
                (info.mdo_type.is_some() && is_edt_collection_tag(tag, info.xml_dir))
                    .then_some(info.mdo_type)
                    .flatten()
            }) else {
                continue;
            };
            if let Some((found, tail)) = node.text().and_then(|text| text.trim().split_once('.')) {
                let tail = tail.trim();
                if found == kind.english_name() && !tail.is_empty() {
                    objects.push((kind, tail.to_owned()));
                }
            }
        }
        return Some(objects);
    }
    if root.tag_name().name() != "MetaDataObject" {
        return None;
    }
    let configuration = same_ns_find_child(root, "Configuration")?;
    let listed = same_ns_find_child(configuration, "ChildObjects")?;
    let expected_ns = listed.tag_name().namespace();
    let mut objects = Vec::new();
    for node in listed
        .children()
        .filter(|node| node.is_element() && node.tag_name().namespace() == expected_ns)
    {
        let tag = node.tag_name().name();
        let Some(kind) = mdo_collections::ALL
            .iter()
            .find_map(|info| (info.en_singular == tag).then_some(info.mdo_type).flatten())
        else {
            continue;
        };
        if let Some(name) = node.text().map(str::trim).filter(|name| !name.is_empty()) {
            objects.push((kind, name.to_owned()));
        }
    }
    Some(objects)
}

fn is_edt_collection_tag(tag: &str, xml_dir: &str) -> bool {
    let (Some((&tag_first, tag_rest)), Some((&dir_first, dir_rest))) =
        (tag.as_bytes().split_first(), xml_dir.as_bytes().split_first())
    else {
        return false;
    };
    tag_first == dir_first.to_ascii_lowercase() && tag_rest == dir_rest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_borrowed_child_without_an_identity_is_kept() {
        let object = Declaration::from_xml(
            "\u{feff}<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'>
            <Document uuid='00000000-0000-0000-0000-000000000011'>
            <Properties><Name>Заявка</Name><ObjectBelonging>Adopted</ObjectBelonging>
            <ExtendedConfigurationObject>00000000-0000-0000-0000-000000000001</ExtendedConfigurationObject>
            </Properties><ChildObjects><Form>Форма</Form>
            <Attribute uuid='00000000-0000-0000-0000-000000000012'><Properties>
            <ObjectBelonging>Adopted</ObjectBelonging><Name>Сумма</Name></Properties></Attribute>
            </ChildObjects></Document></MetaDataObject>",
        )
        .unwrap();
        assert_eq!(object.extends, Some(Uuid::from_u128(1)));
        let [(ChildKind::Attribute, attribute)] = object.children.as_slice() else {
            panic!("one attribute expected: {object:?}");
        };
        assert_eq!(attribute.name, "Сумма");
        assert_eq!(attribute.belonging, ObjectBelonging::Adopted);
        assert_eq!(attribute.extends, None);
    }

    #[test]
    fn edt_children_are_read_with_their_own_children() {
        let object = Declaration::from_xml(
            r#"<m:Document xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000011">
            <name>Заявка</name><tabularSections uuid="00000000-0000-0000-0000-000000000012"><name>Товары</name>
            <objectBelonging>Adopted</objectBelonging>
            <attributes uuid="00000000-0000-0000-0000-000000000013" extendedConfigurationObject="00000000-0000-0000-0000-000000000003">
            <name>Цена</name><objectBelonging>Adopted</objectBelonging></attributes></tabularSections></m:Document>"#,
        )
        .unwrap();
        let (kind, section) = &object.children[0];
        assert_eq!(*kind, ChildKind::TabularSection);
        assert_eq!(section.children[0].1.extends, Some(Uuid::from_u128(3)));
    }

    #[test]
    fn a_configuration_lists_its_objects_in_both_formats() {
        let designer =
            "<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses' xmlns:v='urn:vendor'>\
            <Configuration><Properties/><ChildObjects><v:Document>Чужой</v:Document>\
            <Document>Заявка</Document></ChildObjects></Configuration></MetaDataObject>";
        let edt = "<m:Configuration xmlns:m='http://g5.1c.ru/v8/dt/metadata/mdclass' \
            xmlns:v='urn:vendor'><name>Тест</name><comment>Document.Комментарий</comment>\
            <v:documents>Document.Чужой</v:documents><dOcuments>Document.Регистр</dOcuments>\
            <documents>Document.Заявка</documents></m:Configuration>";
        for xml in [designer, edt] {
            let listed = configuration_listed_objects(xml).unwrap();
            assert_eq!(listed, vec![(MdoType::Document, "Заявка".to_owned())]);
        }
        let empty = "<MetaDataObject><Configuration/></MetaDataObject>";
        assert_eq!(configuration_listed_objects(empty), None);
    }
}
