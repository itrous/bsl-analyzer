use std::sync::Arc;

use rustc_hash::FxHashSet;

use crate::read_properties::{
    LocalizedString, MemberReadProperties, MetadataValue, ObjectReadProperties,
};

use super::helpers::{child_text, child_u32, find_child};
use super::type_parser::parse_type_xml;

pub(crate) fn parse_edt_localized_with_completeness(
    node: roxmltree::Node<'_, '_>,
) -> (Option<LocalizedString>, Option<bool>) {
    let mut result = LocalizedString::new();
    let mut saw_any_tag = false;
    let mut skipped_malformed = false;
    for syn in node.children().filter(|n| n.is_element() && n.tag_name().name() == "synonym") {
        saw_any_tag = true;
        let Some(lang) = child_text(syn, "key").map(str::trim).filter(|s| !s.is_empty()) else {
            skipped_malformed = true;
            continue;
        };
        let value = child_text(syn, "value").unwrap_or_default().to_string();
        if result.insert(lang.to_string(), value).is_some() {
            return (None, Some(false));
        }
    }
    if !saw_any_tag {
        return (None, None);
    }
    let synonym = (!result.is_empty()).then_some(result);
    (synonym, Some(!skipped_malformed))
}

pub(crate) fn parse_edt_read_properties(root: roxmltree::Node<'_, '_>) -> ObjectReadProperties {
    use super::helpers::{
        edt_child_text, edt_child_text_or_default, edt_extension_node, edt_extension_prop_active,
        edt_find_child, parse_edt_extension_ownership,
    };
    use super::type_parser::parse_edt_effective_type;

    let (belonging, _) = parse_edt_extension_ownership(root);
    let is_own = belonging == crate::ObjectBelonging::Own;
    let ext = edt_extension_node(root);
    let prop_active = |tag: &str| is_own || edt_extension_prop_active(ext, tag);
    let kind = root.tag_name().name();

    let (synonym, synonym_complete) = parse_edt_localized_with_completeness(root);
    let hierarchical_node = edt_find_child(root, "hierarchical");
    let hierarchical = match hierarchical_node.and_then(|n| n.text()).map(str::trim) {
        Some("true" | "1") => Some(true),
        Some("false" | "0") => Some(false),
        None if hierarchical_node.is_none()
            && prop_active("hierarchical")
            && matches!(kind, "Catalog" | "ChartOfCharacteristicTypes" | "ChartOfAccounts") =>
        {
            Some(false)
        }
        _ => None,
    };
    let hierarchy_type = edt_child_text_or_default(
        root,
        "hierarchyType",
        prop_active("hierarchyType") && kind == "Catalog",
        "HierarchyFoldersAndItems",
    );
    let code_type = edt_child_text_or_default(
        root,
        "codeType",
        prop_active("codeType") && matches!(kind, "Catalog" | "ChartOfCalculationTypes"),
        "Number",
    );
    let code_length_node = edt_find_child(root, "codeLength");
    let code_length =
        code_length_node.and_then(|n| n.text()).and_then(|s| s.trim().parse().ok()).or_else(|| {
            (code_length_node.is_none()
                && prop_active("codeLength")
                && matches!(
                    kind,
                    "Catalog"
                        | "ChartOfAccounts"
                        | "ChartOfCharacteristicTypes"
                        | "ChartOfCalculationTypes"
                        | "ExchangePlan"
                ))
            .then_some(0)
        });
    let periodicity = edt_child_text_or_default(
        root,
        "informationRegisterPeriodicity",
        prop_active("informationRegisterPeriodicity") && kind == "InformationRegister",
        "Nonperiodical",
    );
    let write_mode = edt_child_text_or_default(
        root,
        "writeMode",
        prop_active("writeMode") && kind == "InformationRegister",
        "Independent",
    );
    // An adopted document without the tag inherits the base value, unless its `<extension>`
    // marks the property as controlled: then the omitted tag means the default.
    let posting = (kind == "Document")
        .then(|| {
            edt_child_text_or_default(root, "posting", prop_active("posting"), "Allow")
                .filter(|value| matches!(value.as_str(), "Allow" | "Deny"))
        })
        .flatten();
    let mut result = ObjectReadProperties {
        synonym,
        synonym_complete,
        hierarchical,
        hierarchy_type,
        code_type,
        code_length,
        code_allowed_length: edt_child_text(root, "codeAllowedLength").map(str::to_owned),
        periodicity,
        write_mode,
        posting,
        characteristic_value_type: (kind == "ChartOfCharacteristicTypes")
            .then(|| parse_edt_effective_type(root, "type", "typeExtension").ok().flatten())
            .flatten(),
        ..ObjectReadProperties::default()
    };
    let mut choices = FxHashSet::default();
    collect_edt_members(root, &[], &mut result.members, &mut choices);
    result
}

fn edt_member_kind_name(tag: &str) -> Option<&'static str> {
    match tag {
        "attributes" => Some("Attribute"),
        "dimensions" => Some("Dimension"),
        "resources" => Some("Resource"),
        "addressingAttributes" => Some("AddressingAttribute"),
        "accountingFlags" => Some("AccountingFlag"),
        "extDimensionAccountingFlags" => Some("ExtDimensionAccountingFlag"),
        "tabularSections" => Some("TabularSection"),
        "enumValues" => Some("EnumValue"),
        "forms" => Some("Form"),
        "commands" => Some("Command"),
        "templates" => Some("Template"),
        _ => None,
    }
}

fn collect_edt_members(
    node: roxmltree::Node<'_, '_>,
    parent: &[String],
    members: &mut Vec<MemberReadProperties>,
    choices: &mut FxHashSet<Arc<super::form_inspection::ChoiceProperties>>,
) {
    for child in node.children().filter(|n| n.is_element()) {
        let Some(kind_name) = edt_member_kind_name(child.tag_name().name()) else {
            continue;
        };
        let Some(name) = child_text(child, "name") else {
            continue;
        };
        let mut path = parent.to_vec();
        path.extend([kind_name.to_string(), name.to_string()]);
        let (synonym, synonym_complete) = parse_edt_localized_with_completeness(child);
        let choice = super::form_inspection::ChoiceProperties::from_edt_node(child, "");
        let choice = if let Some(shared) = choices.get(&choice) {
            Arc::clone(shared)
        } else {
            let choice = Arc::new(choice);
            choices.insert(Arc::clone(&choice));
            choice
        };
        members.push(MemberReadProperties {
            path: path.clone(),
            synonym,
            synonym_complete,
            use_mode: child_text(child, "use").map(str::to_owned),
            fill_value: find_child(child, "fillValue").map(parse_value),
            choice,
        });
        if kind_name == "TabularSection" {
            collect_edt_members(child, &path, members, choices);
        }
    }
}

pub(crate) fn parse_localized(props: roxmltree::Node<'_, '_>) -> Option<LocalizedString> {
    let synonym = find_child(props, "Synonym")?;
    let mut result = LocalizedString::new();
    for item in synonym.children().filter(|node| node.is_element()) {
        let lang = child_text(item, "lang")?;
        let content = find_child(item, "content")?;
        if result.insert(lang.to_string(), content.text().unwrap_or_default().to_string()).is_some()
        {
            return None;
        }
    }
    Some(result)
}

pub(crate) fn parse_value(node: roxmltree::Node<'_, '_>) -> MetadataValue {
    let fields: Vec<_> = node
        .children()
        .filter(|node| node.is_element())
        .map(|child| (child.tag_name().name().to_string(), parse_value(child)))
        .collect();
    let type_name =
        node.attribute(("http://www.w3.org/2001/XMLSchema-instance", "type")).map(|raw| {
            if let Some((prefix, name)) = raw.split_once(':') {
                if let Some(namespace) = node.lookup_namespace_uri(Some(prefix)) {
                    return format!("{{{namespace}}}{name}");
                }
            }
            raw.to_string()
        });
    MetadataValue {
        type_name,
        value: fields.is_empty().then(|| node.text().unwrap_or_default().to_string()),
        nil: node
            .attribute(("http://www.w3.org/2001/XMLSchema-instance", "nil"))
            .is_some_and(|value| value == "true" || value == "1"),
        fields,
        runtime_predefined_identity: None,
    }
}

pub(crate) fn parse_read_properties(mdo: roxmltree::Node<'_, '_>) -> ObjectReadProperties {
    let Some(props) = find_child(mdo, "Properties") else {
        return ObjectReadProperties::default();
    };
    let synonym = parse_localized(props);
    let synonym_complete = synonym.as_ref().map(|_| true);
    let mut result = ObjectReadProperties {
        synonym,
        synonym_complete,
        hierarchical: match child_text(props, "Hierarchical") {
            Some("true" | "1") => Some(true),
            Some("false" | "0") => Some(false),
            _ => None,
        },
        hierarchy_type: child_text(props, "HierarchyType").map(str::to_owned),
        code_type: child_text(props, "CodeType").map(str::to_owned),
        code_length: child_u32(props, "CodeLength"),
        code_allowed_length: child_text(props, "CodeAllowedLength").map(str::to_owned),
        periodicity: child_text(props, "InformationRegisterPeriodicity").map(str::to_owned),
        write_mode: child_text(props, "WriteMode").map(str::to_owned),
        posting: (mdo.tag_name().name() == "Document")
            .then(|| {
                props
                    .children()
                    .find(|n| {
                        n.is_element()
                            && n.tag_name().namespace() == props.tag_name().namespace()
                            && n.tag_name().name() == "Posting"
                    })
                    .and_then(|n| n.text())
                    .map(str::trim)
                    .filter(|value| matches!(*value, "Allow" | "Deny"))
                    .map(str::to_owned)
            })
            .flatten(),
        characteristic_value_type: (mdo.tag_name().name() == "ChartOfCharacteristicTypes")
            .then(|| find_child(props, "Type").and_then(|node| parse_type_xml(node).ok()))
            .flatten(),
        ..ObjectReadProperties::default()
    };
    result.members.reserve_exact(count_members(mdo));
    collect_members(mdo, &[], &mut result.members, &mut FxHashSet::default());
    result
}

fn count_members(node: roxmltree::Node<'_, '_>) -> usize {
    let Some(children) = find_child(node, "ChildObjects") else { return 0 };
    children
        .children()
        .filter(|child| child.is_element())
        .filter_map(|child| {
            let props = find_child(child, "Properties")?;
            child_text(props, "Name")?;
            Some(1 + count_members(child))
        })
        .sum()
}

fn collect_members(
    node: roxmltree::Node<'_, '_>,
    parent: &[String],
    members: &mut Vec<MemberReadProperties>,
    choices: &mut FxHashSet<Arc<super::form_inspection::ChoiceProperties>>,
) {
    let Some(children) = find_child(node, "ChildObjects") else {
        return;
    };
    for child in children.children().filter(|node| node.is_element()) {
        let Some(props) = find_child(child, "Properties") else {
            continue;
        };
        let Some(name) = child_text(props, "Name") else {
            continue;
        };
        let mut path = parent.to_vec();
        path.extend([child.tag_name().name().to_string(), name.to_string()]);
        let synonym = parse_localized(props);
        let synonym_complete = synonym.as_ref().map(|_| true);
        let choice = super::form_inspection::ChoiceProperties::from_node(props, "");
        let choice = if let Some(shared) = choices.get(&choice) {
            Arc::clone(shared)
        } else {
            let choice = Arc::new(choice);
            choices.insert(Arc::clone(&choice));
            choice
        };
        members.push(MemberReadProperties {
            path: path.clone(),
            synonym,
            synonym_complete,
            use_mode: child_text(props, "Use").map(str::to_owned),
            fill_value: find_child(props, "FillValue").map(parse_value),
            choice,
        });
        collect_members(child, &path, members, choices);
    }
}

#[cfg(test)]
mod tests {
    use crate::{xml_parser::*, AttributeType, Configuration};

    fn object(kind: &str, properties: &str, children: &str) -> String {
        format!(
            r#"<MetaDataObject xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:primitive="http://www.w3.org/2001/XMLSchema" xmlns:own="http://v8.1c.ru/8.1/data/enterprise/current-config"><{kind} uuid="00000000-0000-0000-0000-000000000001"><Properties><Name>Sample</Name>{properties}</Properties><ChildObjects>{children}</ChildObjects></{kind}></MetaDataObject>"#
        )
    }

    #[test]
    fn shared_member_choices_keep_wire_shape_and_overlay_origins_independent() {
        use std::sync::Arc;

        let fields = r#"<Attribute><Properties><Name>First</Name><ChoiceParameters/>
            <Type><v8:Type>primitive:string</v8:Type></Type>
            <FillChecking>DontCheck</FillChecking></Properties></Attribute>
            <Attribute><Properties><Name>Second</Name><ChoiceParameters/>
            <Type><v8:Type>primitive:string</v8:Type></Type>
            <FillChecking>DontCheck</FillChecking></Properties></Attribute>
            <Attribute><Properties><Name>Third</Name><ChoiceParameters/>
            <Type><v8:Type>primitive:string</v8:Type></Type>
            <FillChecking>ShowError</FillChecking></Properties></Attribute>"#;
        let mut base = parse_catalog_xml(&object("Catalog", "", fields)).unwrap().read_properties;
        assert!(Arc::ptr_eq(&base.members[0].choice, &base.members[1].choice));
        assert!(!Arc::ptr_eq(&base.members[0].choice, &base.members[2].choice));
        base.set_source_origin(":Catalogs/Sample.xml");
        assert!(Arc::ptr_eq(&base.members[0].choice, &base.members[1].choice));
        let mut unshared = base.clone();
        unshared.members[1].choice = Arc::new((*unshared.members[1].choice).clone());
        assert_eq!(
            unshared.estimated_heap_size() - base.estimated_heap_size(),
            std::mem::size_of::<super::super::form_inspection::ChoiceProperties>()
                + 2 * std::mem::size_of::<usize>()
                + base.members[1].choice.estimated_heap_size()
        );
        let retained = base.clone();
        let wire = serde_json::to_value(&base).unwrap();
        assert_eq!(wire["members"][0]["choice"]["fill_checking"], "DontCheck");
        assert_eq!(wire["members"][0]["choice"]["choice_parameters"]["name"], "ChoiceParameters");
        assert_eq!(
            wire["members"][0]["choice"]["property_origins"]["ChoiceParameters"],
            ":Catalogs/Sample.xml"
        );
        assert_eq!(
            serde_json::from_value::<crate::read_properties::ObjectReadProperties>(wire).unwrap(),
            base
        );

        let mut overlay = parse_catalog_xml(&object(
            "Catalog",
            "",
            r#"<Attribute><Properties>
            <Name>First</Name><Type><v8:Type>primitive:string</v8:Type></Type>
            <FillChecking>ShowError</FillChecking></Properties></Attribute>"#,
        ))
        .unwrap()
        .read_properties;
        overlay.set_source_origin("Extra:Catalogs/Sample.xml");
        base.apply_overlay(&overlay);
        let changed = &base.members[0].choice;
        assert_eq!(changed.fill_checking.as_deref(), Some("ShowError"));
        assert_eq!(changed.property_origins["FillChecking"], "Extra:Catalogs/Sample.xml");
        assert_eq!(changed.property_origins["ChoiceParameters"], ":Catalogs/Sample.xml");
        assert!(Arc::ptr_eq(&base.members[1].choice, &retained.members[1].choice));
        assert_eq!(retained.members[0].choice.fill_checking.as_deref(), Some("DontCheck"));
        assert!(Arc::ptr_eq(&retained.members[0].choice, &retained.members[1].choice));
    }

    #[test]
    fn source_read_properties_preserve_locales_empty_unknown_and_all_member_levels() {
        let synonym = r#"<Synonym><v8:item><v8:lang>ru</v8:lang><v8:content>Товар &amp; услуга</v8:content></v8:item><v8:item><v8:lang>en</v8:lang><v8:content>Product</v8:content></v8:item></Synonym>"#;
        let children = format!(
            r#"<Attribute><Properties><Name>Code2</Name>{synonym}<Use>ForItem</Use><Type><v8:Type>primitive:string</v8:Type></Type></Properties></Attribute><TabularSection uuid="00000000-0000-0000-0000-000000000002"><Properties><Name>Rows</Name><Synonym/></Properties><ChildObjects><Attribute uuid="00000000-0000-0000-0000-000000000003"><Properties><Name>Quantity</Name>{synonym}<Type><v8:Type>primitive:decimal</v8:Type></Type></Properties></Attribute></ChildObjects></TabularSection>"#
        );
        let value = parse_catalog_xml(&object("Catalog", synonym, &children)).unwrap();
        let properties = value.read_properties;
        assert_eq!(properties.synonym.as_ref().unwrap()["ru"], "Товар & услуга");
        assert_eq!(properties.synonym.as_ref().unwrap()["en"], "Product");
        assert_eq!(properties.synonym_complete, Some(true));
        assert_eq!(properties.members.len(), 3);
        assert_eq!(properties.members[0].use_mode.as_deref(), Some("ForItem"));
        assert!(properties.members[1].synonym.as_ref().unwrap().is_empty());
        assert_eq!(properties.members[2].path, ["TabularSection", "Rows", "Attribute", "Quantity"]);
        assert_eq!(properties.members[2].synonym.as_ref().unwrap()["en"], "Product");
        let missing = parse_catalog_xml(&object("Catalog", "", "")).unwrap();
        assert!(missing.read_properties.synonym.is_none());
        assert_eq!(missing.read_properties.synonym_complete, None);
    }

    #[test]
    fn source_read_properties_catalog_hierarchy_and_code_are_independent_facts() {
        for (hierarchical, kind, has_folder, has_parent) in [
            (false, "HierarchyFoldersAndItems", false, false),
            (true, "HierarchyItems", false, true),
            (true, "HierarchyFoldersAndItems", true, true),
        ] {
            let properties = format!(
                "<Hierarchical>{hierarchical}</Hierarchical><HierarchyType>{kind}</HierarchyType><CodeType>String</CodeType><CodeLength>12</CodeLength><CodeAllowedLength>Fixed</CodeAllowedLength>"
            );
            let value = parse_catalog_xml(&object("Catalog", &properties, "")).unwrap();
            assert_eq!(
                value.find_attribute("ЭтоГруппа").is_some(),
                has_folder,
                "{hierarchical} {kind}"
            );
            assert_eq!(value.find_attribute("Родитель").is_some(), has_parent);
            assert_eq!(value.read_properties.code_length, Some(12));
            assert_eq!(value.read_properties.code_allowed_length.as_deref(), Some("Fixed"));
        }
        let characteristic = parse_chart_of_characteristic_types_xml(&object(
            "ChartOfCharacteristicTypes",
            "<Hierarchical>true</Hierarchical>",
            "",
        ))
        .unwrap();
        assert!(characteristic.find_attribute("ЭтоГруппа").is_some());
    }

    #[test]
    fn source_read_properties_register_standard_fields_follow_write_mode_and_periodicity() {
        for (write, subordinate) in [("Independent", false), ("RecorderSubordinate", true)] {
            for (periodicity, periodic) in [("Nonperiodical", false), ("Second", true)] {
                let properties = format!(
                    "<WriteMode>{write}</WriteMode><InformationRegisterPeriodicity>{periodicity}</InformationRegisterPeriodicity>"
                );
                let value =
                    parse_information_register_xml(&object("InformationRegister", &properties, ""))
                        .unwrap();
                let names: Vec<_> = value.attributes().iter().map(|field| field.name()).collect();
                for name in ["Регистратор", "НомерСтроки", "Активность"]
                {
                    assert_eq!(names.contains(&name), subordinate, "{write} {periodicity}: {name}");
                }
                assert_eq!(names.contains(&"Период"), periodic);
                assert_eq!(value.read_properties().write_mode.as_deref(), Some(write));
                assert_eq!(value.read_properties().periodicity.as_deref(), Some(periodicity));
            }
        }
    }

    #[test]
    fn source_read_properties_document_posting_is_declared_or_unknown() {
        for (posting, expected) in [
            ("<Posting>Allow</Posting>", Some("Allow")),
            ("<Posting>Deny</Posting>", Some("Deny")),
            ("<Posting> Allow </Posting>", Some("Allow")),
            ("<Posting>   </Posting>", None),
            ("<Posting>Future</Posting>", None),
            (
                r#"<v:Posting xmlns:v="urn:vendor">Allow</v:Posting><Posting>Deny</Posting>"#,
                Some("Deny"),
            ),
            ("", None),
        ] {
            let value = parse_document_xml(&object("Document", posting, "")).unwrap();
            assert_eq!(value.read_properties.posting.as_deref(), expected, "{posting}");
        }
        let catalog = parse_catalog_xml(&object("Catalog", "<Posting>Deny</Posting>", "")).unwrap();
        assert_eq!(catalog.read_properties.posting, None);
    }

    #[test]
    fn edt_posting_default_applies_to_own_documents_only() {
        let edt = |kind: &str, body: &str| {
            format!(
                r#"<mdclass:{kind} xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000001"><name>Sample</name>{body}</mdclass:{kind}>"#
            )
        };
        let adopted = "<objectBelonging>Adopted</objectBelonging><extendedConfigurationObject>00000000-0000-0000-0000-000000000002</extendedConfigurationObject>";
        for (body, expected) in [
            ("<posting>Deny</posting>".to_string(), Some("Deny")),
            ("<posting>   </posting>".to_string(), None),
            ("<posting>Future</posting>".to_string(), None),
            (String::new(), Some("Allow")),
            (adopted.to_string(), None),
            (format!("{adopted}<posting>Deny</posting>"), Some("Deny")),
            (format!("{adopted}<posting>Future</posting>"), None),
        ] {
            let value = parse_document_xml(&edt("Document", &body)).unwrap();
            assert_eq!(value.read_properties.posting.as_deref(), expected, "{body}");
        }
        for body in ["", "<posting>Deny</posting>"] {
            let catalog = parse_catalog_xml(&edt("Catalog", body)).unwrap();
            assert_eq!(catalog.read_properties.posting, None, "{body}");
        }
    }

    #[test]
    fn adopted_document_overrides_posting_only_when_it_declares_one() {
        let designer = |posting: &str| object("Document", posting, "");
        let edt = |body: &str| {
            format!(
                r#"<mdclass:Document xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000001"><name>Sample</name>{body}</mdclass:Document>"#
            )
        };
        let target = "00000000-0000-0000-0000-000000000001";
        let designer_adopts = |posting: &str| {
            designer(&format!("<ObjectBelonging>Adopted</ObjectBelonging><ExtendedConfigurationObject>{target}</ExtendedConfigurationObject>{posting}"))
        };
        let edt_adopts = |posting: &str| {
            edt(&format!("<objectBelonging>Adopted</objectBelonging><extendedConfigurationObject>{target}</extendedConfigurationObject>{posting}"))
        };
        for (base, overlay, expected) in [
            (designer("<Posting>Deny</Posting>"), designer_adopts(""), "Deny"),
            (designer("<Posting>Deny</Posting>"), edt_adopts(""), "Deny"),
            (edt(""), designer_adopts(""), "Allow"),
            (edt(""), designer_adopts("<Posting>Deny</Posting>"), "Deny"),
            (designer("<Posting>Allow</Posting>"), edt_adopts("<posting>Deny</posting>"), "Deny"),
            (edt("<posting>Deny</posting>"), designer_adopts("<Posting>Allow</Posting>"), "Allow"),
            (
                designer("<Posting>Deny</Posting>"),
                edt_adopts("<extension><posting>Extended</posting></extension>"),
                "Allow",
            ),
        ] {
            let mut effective = parse_document_xml(&base).unwrap().read_properties;
            effective.apply_overlay(&parse_document_xml(&overlay).unwrap().read_properties);
            assert_eq!(effective.posting.as_deref(), Some(expected), "{base} + {overlay}");
        }
    }

    #[test]
    fn source_read_properties_fill_value_preserves_typed_empty_null_and_missing() {
        for (fill, expected) in [
            ("<FillValue xsi:nil=\"true\"/>", Some((true, ""))),
            ("<FillValue xsi:type=\"primitive:string\"/>", Some((false, ""))),
            ("<FillValue xsi:type=\"primitive:decimal\">0</FillValue>", Some((false, "0"))),
            ("", None),
        ] {
            let child = format!(
                "<Resource uuid=\"00000000-0000-0000-0000-000000000003\"><Properties><Name>Amount</Name><Type><v8:Type>primitive:decimal</v8:Type></Type>{fill}</Properties></Resource>"
            );
            let value =
                parse_information_register_xml(&object("InformationRegister", "", &child)).unwrap();
            let fill = &value.read_properties().members[0].fill_value;
            assert_eq!(
                fill.as_ref().map(|fill| (fill.nil, fill.value.as_deref().unwrap())),
                expected
            );
            if let Some(fill) = fill {
                assert!(fill.runtime_predefined_identity.is_none());
                let json = serde_json::to_value(fill).unwrap();
                assert_eq!(json.as_object().unwrap().len(), 4);
                assert!(json.get("runtime_predefined_identity").is_none());
                if let Some(ty) = &fill.type_name {
                    assert!(ty.starts_with("{http://www.w3.org/2001/XMLSchema}"));
                }
            }
        }
    }

    #[test]
    fn source_read_properties_characteristic_type_resolves_namespace_aliases() {
        let properties = "<Type><v8:Type>primitive:boolean</v8:Type><v8:Type>own:CatalogRef.ExtensionCatalog</v8:Type><v8:TypeSet>own:DefinedType.ExtensionType</v8:TypeSet></Type>";
        let value = parse_chart_of_characteristic_types_xml(&object(
            "ChartOfCharacteristicTypes",
            properties,
            "",
        ))
        .unwrap();
        assert_eq!(
            value.read_properties.characteristic_value_type,
            Some(AttributeType::Composite {
                types: vec![
                    AttributeType::Boolean,
                    AttributeType::Ref {
                        mdo_type: crate::MdoType::Catalog,
                        name: "ExtensionCatalog".into()
                    },
                    AttributeType::DefinedType { name: "ExtensionType".into() }
                ]
            })
        );
        let unknown = parse_chart_of_characteristic_types_xml(&object(
            "ChartOfCharacteristicTypes",
            "<Type><v8:Type>own:Unsupported.Future</v8:Type></Type>",
            "",
        ))
        .unwrap();
        assert!(matches!(
            unknown.read_properties.characteristic_value_type,
            Some(AttributeType::UnknownNamed(_))
        ));
    }

    #[test]
    fn source_read_properties_extension_overlay_retains_unstated_and_replaces_explicit_empty() {
        let mut base = parse_catalog_xml(&object("Catalog","<Synonym><v8:item><v8:lang>ru</v8:lang><v8:content>База</v8:content></v8:item></Synonym><CodeLength>9</CodeLength>","")).unwrap();
        let overlay = parse_catalog_xml(&object("Catalog", "<Synonym/>", "")).unwrap();
        base.apply_extension_overlay(&overlay);
        assert!(base.read_properties.synonym.unwrap().is_empty());
        assert_eq!(base.read_properties.code_length, Some(9));
    }

    #[test]
    fn source_read_properties_configuration_modes_are_source_values() {
        for (compatibility, modality) in [("Version8_2_16", "Use"), ("Version8_3_27", "DontUse")] {
            let config = Configuration::from_xml_str(&object("Configuration",&format!("<CompatibilityMode>{compatibility}</CompatibilityMode><ModalityUseMode>{modality}</ModalityUseMode>"),"")).unwrap();
            assert_eq!(config.compatibility_mode(), Some(compatibility));
            assert_eq!(config.modality_use_mode(), Some(modality));
        }
        let unknown = Configuration::from_xml_str(&object("Configuration", "", "")).unwrap();
        assert_eq!(unknown.compatibility_mode(), None);
        assert_eq!(unknown.modality_use_mode(), None);
    }

    #[test]
    fn source_read_properties_namespace_binding_is_not_guessed_from_prefix() {
        let xml = r#"<MetaDataObject xmlns:cfg="urn:foreign"><ChartOfCharacteristicTypes><Properties><Name>Sample</Name><Type><Type>cfg:CatalogRef.Foreign</Type></Type></Properties></ChartOfCharacteristicTypes></MetaDataObject>"#;
        let value = parse_chart_of_characteristic_types_xml(xml).unwrap();
        assert!(matches!(
            value.read_properties.characteristic_value_type,
            Some(AttributeType::UnknownNamed(_))
        ));
    }
}
