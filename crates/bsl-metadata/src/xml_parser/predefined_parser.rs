use crate::metadata_object::PredefinedItem;

/// `None` when the text is not well-formed XML, so a broken file is told apart from
/// a readable one that lists no items.
pub fn parse_predefined_xml(xml: &str) -> Option<Vec<PredefinedItem>> {
    let xml = xml.strip_prefix('\u{feff}').unwrap_or(xml);
    let doc = match roxmltree::Document::parse(xml) {
        Ok(doc) => doc,
        Err(e) => {
            tracing::warn!(error = %e, "Failed to parse Predefined.xml");
            return None;
        }
    };

    let mut items = Vec::new();

    let root = doc.root_element();
    collect_items(&root, &mut items);

    tracing::debug!(count = items.len(), "Parsed predefined items");
    Some(items)
}

/// Extract predefined items from an inline EDT `<predefined>` element.
///
/// Top-level items live in `<items>`, while nested items live in `<content>`
/// (`Catalog` / `ChartOfCharacteristicTypes`) or `<childItems>` (`ChartOfAccounts`).
/// Returns `None` if any non-`AdoptedCheck` item is missing a non-empty `<name>`
/// so callers never treat an incomplete predefined set as closed.
pub(crate) fn parse_edt_predefined_node(
    predefined: roxmltree::Node<'_, '_>,
) -> Option<Vec<PredefinedItem>> {
    let mut items = Vec::new();
    collect_edt_items(predefined, &mut items)?;
    Some(items)
}

fn is_edt_adopted_check(node: roxmltree::Node<'_, '_>) -> bool {
    let direct = node
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "extensionState")
        .and_then(|n| n.text())
        .map(str::trim);
    let nested = node
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "extension")
        .and_then(|ext| ext.children().find(|n| n.is_element() && n.tag_name().name() == "state"))
        .and_then(|n| n.text())
        .map(str::trim);
    matches!(direct.or(nested), Some("AdoptedCheck"))
}

fn collect_edt_items(node: roxmltree::Node<'_, '_>, items: &mut Vec<PredefinedItem>) -> Option<()> {
    for child in node.children().filter(|n| {
        n.is_element() && matches!(n.tag_name().name(), "items" | "content" | "childItems")
    }) {
        // `AdoptedCheck` items in an extension are anchors for added children,
        // not replacements of the base object's own predefined identity.
        if !is_edt_adopted_check(child) {
            let uuid = child.attribute("id").unwrap_or("").to_string();
            let name = child
                .children()
                .find(|n| n.is_element() && n.tag_name().name() == "name")
                .and_then(|n| n.text())
                .map(str::trim)
                .filter(|s| !s.is_empty())?
                .to_string();
            items.push(PredefinedItem { name, name_en: None, uuid });
        }
        collect_edt_items(child, items)?;
    }
    Some(())
}

fn collect_items(node: &roxmltree::Node<'_, '_>, items: &mut Vec<PredefinedItem>) {
    for child in node.children() {
        if !child.is_element() || child.tag_name().name() != "Item" {
            continue;
        }

        let uuid = child.attribute("id").unwrap_or("").to_string();

        let name = child
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "Name")
            .and_then(|n| n.text())
            .unwrap_or("")
            .to_string();

        if !name.is_empty() {
            items.push(PredefinedItem { name, name_en: None, uuid });
        }

        if let Some(child_items) =
            child.children().find(|n| n.is_element() && n.tag_name().name() == "ChildItems")
        {
            collect_items(&child_items, items);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_predefined_xml_flat() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<PredefinedData xmlns="http://v8.1c.ru/8.3/xcf/predef"
                xsi:type="CatalogPredefinedItems"
                version="2.20"
                xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
    <Item id="11111111-1111-1111-1111-111111111111">
        <Name>EmailПартнера</Name>
        <Code/>
        <Description>Электронная почта</Description>
        <IsFolder>false</IsFolder>
    </Item>
    <Item id="22222222-2222-2222-2222-222222222222">
        <Name>ТелефонПартнера</Name>
        <Code/>
        <Description>Телефон</Description>
        <IsFolder>false</IsFolder>
    </Item>
</PredefinedData>"#;

        let items = parse_predefined_xml(xml).unwrap();

        assert_eq!(items.len(), 2);
        assert_eq!(items[0].name, "EmailПартнера");
        assert_eq!(items[0].uuid, "11111111-1111-1111-1111-111111111111");
        assert!(items[0].name_en.is_none());
        assert_eq!(items[1].name, "ТелефонПартнера");
        assert_eq!(items[1].uuid, "22222222-2222-2222-2222-222222222222");
    }

    #[test]
    fn test_parse_predefined_xml_hierarchical() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<PredefinedData xmlns="http://v8.1c.ru/8.3/xcf/predef"
                xsi:type="CatalogPredefinedItems"
                version="2.20"
                xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
    <Item id="11111111-1111-1111-1111-111111111111">
        <Name>РодительскийЭлемент</Name>
        <Code/>
        <Description>Папка</Description>
        <IsFolder>true</IsFolder>
        <ChildItems>
            <Item id="22222222-2222-2222-2222-222222222222">
                <Name>ДочернийЭлемент1</Name>
                <Code/>
                <Description>Дочерний 1</Description>
                <IsFolder>false</IsFolder>
            </Item>
            <Item id="33333333-3333-3333-3333-333333333333">
                <Name>ДочернийЭлемент2</Name>
                <Code/>
                <Description>Дочерний 2</Description>
                <IsFolder>false</IsFolder>
            </Item>
        </ChildItems>
    </Item>
    <Item id="44444444-4444-4444-4444-444444444444">
        <Name>КорневойЭлемент</Name>
        <Code/>
        <Description>Корневой</Description>
        <IsFolder>false</IsFolder>
    </Item>
</PredefinedData>"#;

        let items = parse_predefined_xml(xml).unwrap();

        assert_eq!(items.len(), 4);
        assert_eq!(items[0].name, "РодительскийЭлемент");
        assert_eq!(items[0].uuid, "11111111-1111-1111-1111-111111111111");
        assert_eq!(items[1].name, "ДочернийЭлемент1");
        assert_eq!(items[1].uuid, "22222222-2222-2222-2222-222222222222");
        assert_eq!(items[2].name, "ДочернийЭлемент2");
        assert_eq!(items[2].uuid, "33333333-3333-3333-3333-333333333333");
        assert_eq!(items[3].name, "КорневойЭлемент");
        assert_eq!(items[3].uuid, "44444444-4444-4444-4444-444444444444");
    }

    #[test]
    fn test_parse_predefined_xml_empty() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<PredefinedData xmlns="http://v8.1c.ru/8.3/xcf/predef"
                xsi:type="CatalogPredefinedItems"
                version="2.20"
                xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
</PredefinedData>"#;

        let items = parse_predefined_xml(xml).unwrap();
        assert!(items.is_empty());
    }

    #[test]
    fn test_parse_predefined_xml_invalid() {
        assert!(parse_predefined_xml("not valid xml <><").is_none());
    }

    #[test]
    fn test_parse_predefined_xml_skips_empty_name() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<PredefinedData xmlns="http://v8.1c.ru/8.3/xcf/predef"
                xsi:type="CatalogPredefinedItems"
                version="2.20"
                xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
    <Item id="11111111-1111-1111-1111-111111111111">
        <Name></Name>
        <IsFolder>false</IsFolder>
    </Item>
    <Item id="22222222-2222-2222-2222-222222222222">
        <Name>НормальныйЭлемент</Name>
        <IsFolder>false</IsFolder>
    </Item>
</PredefinedData>"#;

        let items = parse_predefined_xml(xml).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "НормальныйЭлемент");
    }
}
