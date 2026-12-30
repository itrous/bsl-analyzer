use crate::error::{MetadataError, Result};
use crate::metadata_object::{Attribute, AttributeType, MdoType, MetadataObject};
use crate::tabular_section::{TabularSection, TabularSectionAttribute};
use std::str::FromStr;

use super::helpers::{
    child_text, child_u32, edt_child_text, edt_child_text_or_default, edt_extension_node,
    edt_extension_prop_active, find_child, find_mdo_element, is_edt_mdclass_root,
    parse_designer_document_posting, parse_edt_document_posting, parse_uuid, parse_xml,
    same_ns_child_text, same_ns_find_child,
};
use super::standard_attributes::{
    add_standard_attributes_from_spec, parse_code_series, MdoProperties,
};
use super::type_parser::{parse_edt_effective_type, parse_type_xml};
use crate::metadata_object::object_standard_template;
use bsl_platform::ObjectView;

pub fn parse_catalog_xml(xml: &str) -> Result<MetadataObject> {
    let _span = tracing::debug_span!("parse_catalog_xml").entered();
    parse_metadata_object_xml_with_options(xml, MdoType::Catalog, true)
}

pub fn parse_document_xml(xml: &str) -> Result<MetadataObject> {
    let _span = tracing::debug_span!("parse_document_xml").entered();
    parse_metadata_object_xml_with_options(xml, MdoType::Document, true)
}

pub fn parse_business_process_xml(xml: &str) -> Result<MetadataObject> {
    let _span = tracing::debug_span!("parse_business_process_xml").entered();
    parse_metadata_object_xml_with_options(xml, MdoType::BusinessProcess, true)
}

pub fn parse_chart_of_characteristic_types_xml(xml: &str) -> Result<MetadataObject> {
    let _span = tracing::debug_span!("parse_chart_of_characteristic_types_xml").entered();
    parse_metadata_object_xml_with_options(xml, MdoType::ChartOfCharacteristicTypes, true)
}

pub fn parse_task_xml(xml: &str) -> Result<MetadataObject> {
    let _span = tracing::debug_span!("parse_task_xml").entered();
    parse_metadata_object_xml_with_options(xml, MdoType::Task, true)
}

pub fn parse_exchange_plan_xml(xml: &str) -> Result<MetadataObject> {
    let _span = tracing::debug_span!("parse_exchange_plan_xml").entered();
    parse_metadata_object_xml_with_options(xml, MdoType::ExchangePlan, true)
}

pub fn parse_chart_of_accounts_xml(xml: &str) -> Result<MetadataObject> {
    let _span = tracing::debug_span!("parse_chart_of_accounts_xml").entered();
    parse_metadata_object_xml_with_options(xml, MdoType::ChartOfAccounts, true)
}

pub fn parse_chart_of_calculation_types_xml(xml: &str) -> Result<MetadataObject> {
    let _span = tracing::debug_span!("parse_chart_of_calculation_types_xml").entered();
    parse_metadata_object_xml_with_options(xml, MdoType::ChartOfCalculationTypes, true)
}

pub fn parse_data_processor_xml(xml: &str) -> Result<MetadataObject> {
    let _span = tracing::debug_span!("parse_data_processor_xml").entered();
    parse_metadata_object_xml_with_options(xml, MdoType::DataProcessor, true)
}

pub fn parse_report_xml(xml: &str) -> Result<MetadataObject> {
    let _span = tracing::debug_span!("parse_report_xml").entered();
    parse_metadata_object_xml_with_options(xml, MdoType::Report, true)
}

pub fn parse_queue_xml(xml: &str) -> Result<MetadataObject> {
    let _span = tracing::debug_span!("parse_queue_xml").entered();
    parse_metadata_object_xml_with_options(xml, MdoType::Queue, true)
}

pub fn parse_palette_color_xml(xml: &str) -> Result<MetadataObject> {
    let _span = tracing::debug_span!("parse_palette_color_xml").entered();
    parse_metadata_object_xml_with_options(xml, MdoType::PaletteColor, true)
}

pub fn parse_external_data_processor_xml(xml: &str) -> Result<MetadataObject> {
    let _span = tracing::debug_span!("parse_external_data_processor_xml").entered();
    parse_metadata_object_xml_with_options(xml, MdoType::ExternalDataProcessor, true)
}

pub fn parse_external_report_xml(xml: &str) -> Result<MetadataObject> {
    let _span = tracing::debug_span!("parse_external_report_xml").entered();
    parse_metadata_object_xml_with_options(xml, MdoType::ExternalReport, true)
}

pub(crate) fn parse_metadata_object_xml_with_options(
    xml: &str,
    mdo_type: MdoType,
    include_read_properties: bool,
) -> Result<MetadataObject> {
    let doc = parse_xml(xml)?;
    let root = doc.root_element();
    if is_edt_mdclass_root(root) {
        return parse_edt_metadata_object_node(root, mdo_type, include_read_properties);
    }

    let mdo_node = find_mdo_element(&doc)
        .ok_or_else(|| MetadataError::InvalidFormat("No MDO element found".to_string()))?;

    // Inside a configuration dump the collection directory vouches for the kind,
    // so the element is not checked. An export root has no such directory: the
    // element is the only thing that says what the export is, and reading an
    // internal object's export — or the other external kind — as this kind
    // would mint an object of a type the file never declared.
    if let Some(kind) = crate::external_object::ExternalObjectKind::of_mdo_type(mdo_type) {
        let element = mdo_node.tag_name().name();
        if element != kind.element_name() {
            return Err(MetadataError::InvalidFormat(format!(
                "expected <{}>, found <{element}>",
                kind.element_name()
            )));
        }
    }

    let props_node = same_ns_find_child(mdo_node, "Properties")
        .ok_or_else(|| MetadataError::InvalidFormat("No Properties element found".to_string()))?;

    let properties = MdoProperties::from_node(props_node);

    let mut attributes = Vec::new();
    let mut tabular_sections = Vec::new();

    if let Some(template) = object_standard_template(mdo_type) {
        add_standard_attributes_from_spec(
            &mut attributes,
            &properties,
            mdo_type,
            template,
            ObjectView::Object,
        );
    }
    if mdo_type == MdoType::ChartOfAccounts {
        // `Вид` and `Забалансовый` are standard chart-of-accounts fields, but they are
        // deliberately NOT StandardAttributeKind members: `is_standard_attribute_name`
        // is a name-only global set, and «Вид» is a common user attribute name on other
        // objects — listing it there would hide those user attributes from every
        // standard-name filter (graph catalog, SDBL scope builder).
        attributes.push(Attribute {
            name: "Вид".to_string(),
            name_en: Some("Type".to_string()),
            attr_type: AttributeType::PlatformNamed("ВидСчета".to_string()),
        });
        attributes.push(Attribute {
            name: "Забалансовый".to_string(),
            name_en: Some("OffBalance".to_string()),
            attr_type: AttributeType::Boolean,
        });
    }
    if mdo_type == MdoType::Queue {
        // Standard properties of `ОчередьСообщение.<Имя>` (`QueueMessage.<Name>`).
        attributes.push(Attribute {
            name: "Позиция".to_string(),
            name_en: Some("Position".to_string()),
            attr_type: AttributeType::Number { precision: 19, scale: 0 },
        });
        attributes.push(Attribute {
            name: "КоличествоПопыток".to_string(),
            name_en: Some("AttemptCount".to_string()),
            attr_type: AttributeType::Number { precision: 10, scale: 0 },
        });
    }

    let mut ext_dimension_flags = Vec::new();
    if let Some(child_objects) = find_child(mdo_node, "ChildObjects") {
        attributes.reserve_exact(
            child_objects
                .children()
                .filter(|child| {
                    child.is_element()
                        && matches!(
                            child.tag_name().name(),
                            "Attribute"
                                | "Resource"
                                | "Dimension"
                                | "AddressingAttribute"
                                | "AccountingFlag"
                        )
                })
                .count(),
        );
        tabular_sections.reserve_exact(
            child_objects
                .children()
                .filter(|child| child.is_element() && child.tag_name().name() == "TabularSection")
                .count(),
        );
        for child in child_objects.children().filter(|n| n.is_element()) {
            match child.tag_name().name() {
                // `AddressingAttribute` is a Task's addressing requisite
                // (Исполнитель, РольИсполнителя, …) — same `Properties>Name>Type`
                // shape as a regular attribute and a real member of the task
                // object, so resolve it like one. `AccountingFlag` is a
                // chart-of-accounts accounting flag — a Boolean column of the
                // account itself, same node shape.
                "Attribute"
                | "Resource"
                | "Dimension"
                | "AddressingAttribute"
                | "AccountingFlag" => {
                    attributes.push(parse_attribute_node(child)?);
                }
                // Ext-dimension accounting flags are columns of the implicit
                // ВидыСубконто tabular section, not of the account row.
                "ExtDimensionAccountingFlag" => {
                    ext_dimension_flags.push(parse_attribute_node(child)?);
                }
                "TabularSection" => {
                    tabular_sections.push(parse_tabular_section_node(child)?);
                }
                _ => {}
            }
        }
    }

    if mdo_type == MdoType::ChartOfAccounts {
        tabular_sections.push(build_ext_dimension_types_section(props_node, ext_dimension_flags));
    }

    if mdo_type == MdoType::ChartOfCalculationTypes && properties.depends_on_calculation_types() {
        tabular_sections.extend(build_calculation_type_dependency_sections(&properties.name));
    }

    let mut mdo = MetadataObject::new(mdo_type, properties.name.clone());
    mdo.standard_props = properties.standard_props();
    if let Some(template) = object_standard_template(mdo_type) {
        mdo.known_absent_standard_attributes =
            properties.known_absent_conditional_attributes(mdo_type, template);
        mdo.unknown_conditional_standard_attributes =
            properties.unknown_conditional_attributes(mdo_type, template);
    }
    if include_read_properties {
        mdo.read_properties = super::read_properties::parse_read_properties(mdo_node);
    }
    if let Some(uuid_str) = mdo_node.attribute("uuid") {
        match parse_uuid(uuid_str, "MDO root") {
            Ok(uuid) => mdo.set_uuid(uuid),
            Err(err) => tracing::warn!(
                ?mdo_type,
                name = %mdo.name,
                uuid_raw = %uuid_str,
                %err,
                "ignored malformed MDO root UUID"
            ),
        }
    }
    mdo.set_object_belonging(properties.object_belonging);
    if let Some(uuid) = properties.extended_configuration_object {
        mdo.set_extends_uuid(uuid);
    }
    if mdo_type == MdoType::Document {
        mdo.set_register_records(parse_register_records(props_node));
        mdo.posting = parse_designer_document_posting(props_node);
        mdo.real_time_posting = same_ns_child_text(props_node, "RealTimePosting")
            .and_then(crate::DocumentPosting::parse);
        mdo.register_records_writing =
            same_ns_child_text(props_node, "RegisterRecordsWritingOnPost")
                .and_then(crate::RegisterRecordsWriting::parse);
    }
    if mdo_type == MdoType::ChartOfAccounts {
        mdo.set_max_ext_dimension_count(child_u32(props_node, "MaxExtDimensionCount"));
    }
    for attr in attributes {
        mdo.add_attribute(attr);
    }
    for ts in tabular_sections {
        mdo.add_tabular_section(ts);
    }

    mdo.set_check_unique(properties.check_unique);
    if let Some(code_series_str) = &properties.code_series {
        mdo.set_code_series(parse_code_series(code_series_str));
    }

    tracing::debug!(
        mdo_name = %mdo.name,
        mdo_type = ?mdo.mdo_type,
        attributes = mdo.attributes.len(),
        tabular_sections = mdo.tabular_sections.len(),
        check_unique = mdo.check_unique,
        code_series = ?mdo.code_series,
        "parsed metadata object"
    );

    Ok(mdo)
}

/// The implicit `ВидыСубконто` tabular section every chart of accounts carries.
/// Its row holds the ext-dimension kind (typed by the `ExtDimensionTypes`
/// chart-of-characteristic-types property), the predefined/turnovers-only flags
/// and one column per ext-dimension accounting flag declared in the XML;
/// `НомерСтроки`/`Ссылка` come from the generic tabular-section machinery.
fn build_ext_dimension_types_section(
    props_node: roxmltree::Node<'_, '_>,
    ext_dimension_flags: Vec<Attribute>,
) -> TabularSection {
    let ext_dim_kind_type = child_text(props_node, "ExtDimensionTypes")
        .and_then(|raw| {
            let (prefix, name) = raw.split_once('.')?;
            let mdo_type = MdoType::from_str(prefix).ok()?;
            Some(AttributeType::Ref { mdo_type, name: name.to_string() })
        })
        .unwrap_or(AttributeType::Unknown);

    let nil_uuid = uuid::Uuid::nil();
    let mut section = TabularSection::new(nil_uuid, "ВидыСубконто");
    section.set_name_en(Some("ExtDimensionTypes".to_string()));

    let mut columns = Vec::new();
    for (name, name_en, attr_type) in [
        ("ВидСубконто", "ExtDimensionType", ext_dim_kind_type),
        ("Предопределенное", "Predefined", AttributeType::Boolean),
        ("ТолькоОбороты", "TurnoversOnly", AttributeType::Boolean),
    ] {
        let mut column = TabularSectionAttribute::new(nil_uuid, name, attr_type);
        column.set_name_en(Some(name_en.to_string()));
        columns.push(column);
    }
    for flag in ext_dimension_flags {
        let mut column = TabularSectionAttribute::new(nil_uuid, flag.name, flag.attr_type);
        column.set_name_en(flag.name_en);
        columns.push(column);
    }
    section.set_attributes(columns);
    section
}

/// The three standard tabular sections every dependent chart of calculation types
/// carries: `ВытесняющиеВидыРасчета`, `ВедущиеВидыРасчета`, `БазовыеВидыРасчета`.
/// Each row points at another calculation type of the same chart through its
/// `ВидРасчета` column (self-ref); `НомерСтроки`/`Ссылка` come from the generic
/// tabular-section machinery. The platform omits all three when the chart does not
/// depend on calculation types, which the caller already gated on.
fn build_calculation_type_dependency_sections(chart_name: &str) -> Vec<TabularSection> {
    let nil_uuid = uuid::Uuid::nil();
    [
        ("ВытесняющиеВидыРасчета", "DisplacingCalculationTypes"),
        ("ВедущиеВидыРасчета", "LeadingCalculationTypes"),
        ("БазовыеВидыРасчета", "BaseCalculationTypes"),
    ]
    .into_iter()
    .map(|(name, name_en)| {
        let mut section = TabularSection::new(nil_uuid, name);
        section.set_name_en(Some(name_en.to_string()));

        let mut column = TabularSectionAttribute::new(
            nil_uuid,
            "ВидРасчета",
            AttributeType::Ref {
                mdo_type: MdoType::ChartOfCalculationTypes,
                name: chart_name.to_string(),
            },
        );
        column.set_name_en(Some("CalculationType".to_string()));
        section.set_attributes(vec![column]);
        section
    })
    .collect()
}

fn parse_register_records(props_node: roxmltree::Node<'_, '_>) -> Vec<(MdoType, String)> {
    const XR_NS: &str = "http://v8.1c.ru/8.3/xcf/readable";
    let Some(records_node) = same_ns_find_child(props_node, "RegisterRecords") else {
        return Vec::new();
    };

    records_node
        .children()
        .filter(|n| {
            n.is_element()
                && n.tag_name().name() == "Item"
                && (n.tag_name().namespace() == records_node.tag_name().namespace()
                    || n.tag_name().namespace() == Some(XR_NS))
        })
        .filter_map(|item| {
            let raw = item.text()?.trim();
            let (prefix, name) = raw.split_once('.')?;
            if name.is_empty() {
                return None;
            }
            let mdo_type = MdoType::from_str(prefix).ok()?;
            match mdo_type {
                MdoType::InformationRegister
                | MdoType::AccumulationRegister
                | MdoType::AccountingRegister
                | MdoType::CalculationRegister => Some((mdo_type, name.to_string())),
                _ => None,
            }
        })
        .collect()
}

fn parse_attribute_node(node: roxmltree::Node<'_, '_>) -> Result<Attribute> {
    let props = find_child(node, "Properties")
        .ok_or_else(|| MetadataError::InvalidFormat("Attribute missing Properties".to_string()))?;
    let name = child_text(props, "Name").unwrap_or("").to_string();
    let _span = tracing::debug_span!("parse_attribute", attr_name = %name).entered();

    let type_node = find_child(props, "Type").ok_or_else(|| {
        MetadataError::InvalidFormat(format!("Attribute '{}' missing Type", name))
    })?;
    let attr_type = parse_type_xml(type_node)?;
    Ok(Attribute { name, name_en: None, attr_type })
}

fn parse_tabular_section_node(node: roxmltree::Node<'_, '_>) -> Result<TabularSection> {
    let uuid_str = node.attribute("uuid").unwrap_or("");
    let uuid = parse_uuid(uuid_str, "tabular section")?;

    let props = find_child(node, "Properties").ok_or_else(|| {
        MetadataError::InvalidFormat("TabularSection missing Properties".to_string())
    })?;

    let name = child_text(props, "Name").unwrap_or("").to_string();
    let mut tabular_section = TabularSection::new(uuid, name);

    if let Some(synonym_node) = find_child(props, "Synonym") {
        tabular_section.set_synonym(synonym_node.text().map(|s| s.to_string()));
    }

    let use_mode = child_text(props, "Use").map(|s| s.to_string());
    tabular_section.set_use_mode(use_mode);

    let Some(child_objects) = find_child(node, "ChildObjects") else {
        return Ok(tabular_section);
    };

    let mut ts_attributes = Vec::with_capacity(
        child_objects
            .children()
            .filter(|child| child.is_element() && child.tag_name().name() == "Attribute")
            .count(),
    );
    for attr_node in
        child_objects.children().filter(|n| n.is_element() && n.tag_name().name() == "Attribute")
    {
        let attr_uuid_str = attr_node.attribute("uuid").unwrap_or("");
        let attr_uuid = parse_uuid(attr_uuid_str, "tabular section attribute")?;

        let attr_props = find_child(attr_node, "Properties").ok_or_else(|| {
            MetadataError::InvalidFormat("TS Attribute missing Properties".to_string())
        })?;
        let attr_name = child_text(attr_props, "Name").unwrap_or("").to_string();

        let _attr_span = tracing::debug_span!(
            "parse_ts_attribute",
            ts_name = %tabular_section.name(),
            attr_name = %attr_name
        )
        .entered();

        let type_node = find_child(attr_props, "Type").ok_or_else(|| {
            MetadataError::InvalidFormat(format!("TS Attribute '{}' missing Type", attr_name))
        })?;
        let attr_type = parse_type_xml(type_node)?;

        ts_attributes.push(TabularSectionAttribute::new(attr_uuid, attr_name, attr_type));
    }

    tabular_section.set_attributes(ts_attributes);
    Ok(tabular_section)
}

fn parse_edt_metadata_object_node(
    root: roxmltree::Node<'_, '_>,
    mdo_type: MdoType,
    include_read_properties: bool,
) -> Result<MetadataObject> {
    if let Some(kind) = crate::external_object::ExternalObjectKind::of_mdo_type(mdo_type) {
        let element = root.tag_name().name();
        if element != kind.element_name() {
            return Err(MetadataError::InvalidFormat(format!(
                "expected <{}>, found <{element}>",
                kind.element_name()
            )));
        }
    }

    let properties = MdoProperties::from_edt_node(root, mdo_type);
    let mut attributes = Vec::new();
    let mut tabular_sections = Vec::new();

    if let Some(template) = object_standard_template(mdo_type) {
        add_standard_attributes_from_spec(
            &mut attributes,
            &properties,
            mdo_type,
            template,
            ObjectView::Object,
        );
    }
    if mdo_type == MdoType::ChartOfAccounts {
        attributes.push(Attribute {
            name: "Вид".to_string(),
            name_en: Some("Type".to_string()),
            attr_type: AttributeType::PlatformNamed("ВидСчета".to_string()),
        });
        attributes.push(Attribute {
            name: "Забалансовый".to_string(),
            name_en: Some("OffBalance".to_string()),
            attr_type: AttributeType::Boolean,
        });
    }
    if mdo_type == MdoType::Queue {
        attributes.push(Attribute {
            name: "Позиция".to_string(),
            name_en: Some("Position".to_string()),
            attr_type: AttributeType::Number { precision: 19, scale: 0 },
        });
        attributes.push(Attribute {
            name: "КоличествоПопыток".to_string(),
            name_en: Some("AttemptCount".to_string()),
            attr_type: AttributeType::Number { precision: 10, scale: 0 },
        });
    }

    let mut ext_dimension_flags = Vec::new();
    let mut inherited_type_attributes = Vec::new();
    for child in root.children().filter(|n| n.is_element() && n.tag_name().namespace().is_none()) {
        match child.tag_name().name() {
            "attributes" | "addressingAttributes" | "dimensions" | "resources" => {
                let name = super::helpers::edt_child_text(child, "name").unwrap_or("").to_string();
                let parsed_type = parse_edt_effective_type(child, "type", "typeExtension")?;
                if parsed_type.is_none()
                    && properties.object_belonging == crate::enums::ObjectBelonging::Adopted
                {
                    inherited_type_attributes.push(name.clone());
                }
                let attr_type = parsed_type.unwrap_or(AttributeType::Unknown);
                attributes.push(Attribute { name, name_en: None, attr_type });
            }
            "accountingFlags" => {
                let name = super::helpers::edt_child_text(child, "name").unwrap_or("").to_string();
                attributes.push(Attribute {
                    name,
                    name_en: None,
                    attr_type: AttributeType::Boolean,
                });
            }
            "extDimensionAccountingFlags" => {
                let name = super::helpers::edt_child_text(child, "name").unwrap_or("").to_string();
                ext_dimension_flags.push(Attribute {
                    name,
                    name_en: None,
                    attr_type: AttributeType::Boolean,
                });
            }
            "tabularSections" => {
                let uuid = child
                    .attribute("uuid")
                    .and_then(|s| parse_uuid(s, "tabular section").ok())
                    .unwrap_or_else(uuid::Uuid::nil);
                let ts_name =
                    super::helpers::edt_child_text(child, "name").unwrap_or("").to_string();
                let mut ts = TabularSection::new(uuid, ts_name);
                ts.set_use_mode(super::helpers::edt_child_text(child, "use").map(str::to_owned));
                let mut cols = Vec::new();
                for col_node in child.children().filter(|n| {
                    n.is_element()
                        && n.tag_name().namespace().is_none()
                        && n.tag_name().name() == "attributes"
                }) {
                    let col_uuid = col_node
                        .attribute("uuid")
                        .and_then(|s| parse_uuid(s, "tabular section attribute").ok())
                        .unwrap_or_else(uuid::Uuid::nil);
                    let col_name =
                        super::helpers::edt_child_text(col_node, "name").unwrap_or("").to_string();
                    let parsed_type = parse_edt_effective_type(col_node, "type", "typeExtension")?;
                    let has_explicit_type = parsed_type.is_some()
                        || properties.object_belonging == crate::enums::ObjectBelonging::Own;
                    let col_type = parsed_type.unwrap_or(AttributeType::Unknown);
                    cols.push(
                        TabularSectionAttribute::new(col_uuid, col_name, col_type)
                            .with_explicit_type(has_explicit_type),
                    );
                }
                ts.set_attributes(cols);
                tabular_sections.push(ts);
            }
            _ => {}
        }
    }

    if mdo_type == MdoType::ChartOfAccounts {
        let ext_dim_kind_type = child_text(root, "extDimensionTypes")
            .and_then(|raw| {
                let (prefix, name) = raw.trim().split_once('.')?;
                let kind = MdoType::from_str(prefix).ok()?;
                Some(AttributeType::Ref { mdo_type: kind, name: name.to_string() })
            })
            .unwrap_or(AttributeType::Unknown);
        let nil_uuid = uuid::Uuid::nil();
        let mut section = TabularSection::new(nil_uuid, "ВидыСубконто");
        section.set_name_en(Some("ExtDimensionTypes".to_string()));
        let mut columns = Vec::new();
        for (name, name_en, attr_type) in [
            ("ВидСубконто", "ExtDimensionType", ext_dim_kind_type),
            ("Предопределенное", "Predefined", AttributeType::Boolean),
            ("ТолькоОбороты", "TurnoversOnly", AttributeType::Boolean),
        ] {
            let mut col = TabularSectionAttribute::new(nil_uuid, name, attr_type);
            col.set_name_en(Some(name_en.to_string()));
            columns.push(col);
        }
        for flag in ext_dimension_flags {
            let mut col = TabularSectionAttribute::new(nil_uuid, flag.name, flag.attr_type);
            col.set_name_en(flag.name_en);
            columns.push(col);
        }
        section.set_attributes(columns);
        tabular_sections.push(section);
    }

    if mdo_type == MdoType::ChartOfCalculationTypes && properties.depends_on_calculation_types() {
        tabular_sections.extend(build_calculation_type_dependency_sections(&properties.name));
    }

    let mut mdo = MetadataObject::new(mdo_type, properties.name.clone());
    mdo.standard_props = properties.standard_props();
    mdo.inherited_type_attributes = inherited_type_attributes;
    if include_read_properties {
        mdo.read_properties = super::read_properties::parse_edt_read_properties(root);
    }
    if let Some(template) = object_standard_template(mdo_type) {
        mdo.known_absent_standard_attributes =
            properties.known_absent_conditional_attributes(mdo_type, template);
        mdo.unknown_conditional_standard_attributes =
            properties.unknown_conditional_attributes(mdo_type, template);
    }
    if let Some(uuid_str) = root.attribute("uuid") {
        if let Ok(uuid) = parse_uuid(uuid_str, "MDO root") {
            mdo.set_uuid(uuid);
        }
    }
    mdo.set_object_belonging(properties.object_belonging);
    if let Some(uuid) = properties.extended_configuration_object {
        mdo.set_extends_uuid(uuid);
    }
    if mdo_type == MdoType::Document {
        let records: Vec<(MdoType, String)> = root
            .children()
            .filter(|n| {
                n.is_element()
                    && n.tag_name().namespace().is_none()
                    && n.tag_name().name() == "registerRecords"
            })
            .filter_map(|item| {
                let raw = item.text()?.trim();
                let (prefix, name) = raw.split_once('.')?;
                if name.is_empty() {
                    return None;
                }
                let kind = MdoType::from_str(prefix).ok()?;
                kind.is_register().then(|| (kind, name.to_string()))
            })
            .collect();
        mdo.set_register_records(records);
        let ext_node = edt_extension_node(root);
        let posting_active = properties.object_belonging == crate::ObjectBelonging::Own
            || edt_extension_prop_active(ext_node, "posting");
        mdo.posting = parse_edt_document_posting(root, posting_active);
        let real_time_ext_active = properties.object_belonging == crate::ObjectBelonging::Adopted
            && edt_extension_prop_active(ext_node, "realTimePosting");
        mdo.real_time_posting =
            edt_child_text_or_default(root, "realTimePosting", real_time_ext_active, "Allow")
                .as_deref()
                .and_then(crate::DocumentPosting::parse);
        mdo.register_records_writing = edt_child_text(root, "registerRecordsWritingOnPost")
            .and_then(crate::RegisterRecordsWriting::parse);
    }
    if mdo_type == MdoType::ChartOfAccounts {
        mdo.set_max_ext_dimension_count(
            child_u32(root, "maxExtDimensionCount").or_else(|| {
                (properties.object_belonging == crate::ObjectBelonging::Own).then_some(0)
            }),
        );
    }
    if let Some(predefined_node) = find_child(root, "predefined") {
        match super::predefined_parser::parse_edt_predefined_node(predefined_node) {
            Some(items) => {
                mdo.predefined_items = items;
                if mdo_type == MdoType::ChartOfAccounts {
                    match crate::source_content::parse_edt_predefined_accounts(predefined_node) {
                        Some(accounts) => {
                            mdo.predefined_read = true;
                            if include_read_properties {
                                mdo.read_properties.predefined_accounts = Some(accounts);
                            }
                        }
                        None => mdo.predefined_unread = true,
                    }
                } else {
                    mdo.predefined_read = true;
                }
            }
            None => mdo.predefined_unread = true,
        }
    }
    if include_read_properties && mdo_type == MdoType::ExchangePlan {
        let content = crate::source_content::parse_edt_exchange_plan_content(root);
        mdo.read_properties.exchange_plan_content_complete = content.is_some();
        mdo.read_properties.exchange_plan_content = content;
    }
    for attr in attributes {
        mdo.add_attribute(attr);
    }
    for ts in tabular_sections {
        mdo.add_tabular_section(ts);
    }
    mdo.set_check_unique(properties.check_unique);
    if let Some(code_series_str) = &properties.code_series {
        mdo.set_code_series(parse_code_series(code_series_str));
    }
    Ok(mdo)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CATALOG_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Catalog uuid="d11b89e1-90a2-47e7-b43f-7f231ec64b2f">
        <Properties>
            <Name>Валюты</Name>
        </Properties>
    </Catalog>
</MetaDataObject>"#;

    #[test]
    fn parse_catalog_xml_reads_root_uuid() {
        let mdo = parse_catalog_xml(CATALOG_XML).unwrap();
        assert_eq!(mdo.name, "Валюты");
        assert_eq!(mdo.mdo_type, MdoType::Catalog);
        assert_eq!(
            mdo.uuid().map(|u| u.to_string()),
            Some("d11b89e1-90a2-47e7-b43f-7f231ec64b2f".to_string())
        );
    }

    #[test]
    fn adopted_document_parses_target_uuid_without_inventing_own_token() {
        let mdo = parse_document_xml(
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
                <Document uuid="d11b89e1-90a2-47e7-b43f-7f231ec64b2f">
                    <Properties>
                        <Name>Заказ</Name>
                        <ObjectBelonging>Adopted</ObjectBelonging>
                        <ExtendedConfigurationObject>9de71b46-e9bf-4b0b-8f3c-4abcd6a385de</ExtendedConfigurationObject>
                    </Properties>
                </Document>
            </MetaDataObject>"#,
        )
        .unwrap();

        assert_eq!(mdo.object_belonging(), crate::ObjectBelonging::Adopted);
        assert_eq!(mdo.extends_uuid().unwrap().to_string(), "9de71b46-e9bf-4b0b-8f3c-4abcd6a385de");
        assert_eq!(mdo.uuid().unwrap().to_string(), "d11b89e1-90a2-47e7-b43f-7f231ec64b2f");
    }

    fn code_attr_type(mdo: &crate::metadata_object::MetadataObject) -> &AttributeType {
        mdo.attributes
            .iter()
            .find(|a| a.name == "Код")
            .map(|a| &a.attr_type)
            .expect("catalog must expose the Код standard attribute")
    }

    #[test]
    fn catalog_numeric_code_type_is_typed_as_number() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Catalog uuid="d11b89e1-90a2-47e7-b43f-7f231ec64b30">
        <Properties>
            <Name>ИнтервалыМониторинга</Name>
            <CodeLength>5</CodeLength>
            <DescriptionLength>50</DescriptionLength>
            <CodeType>Number</CodeType>
        </Properties>
    </Catalog>
</MetaDataObject>"#;
        let mdo = parse_catalog_xml(xml).unwrap();
        assert_eq!(code_attr_type(&mdo), &AttributeType::Number { precision: 5, scale: 0 });
    }

    #[test]
    fn catalog_default_code_type_is_string() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Catalog uuid="d11b89e1-90a2-47e7-b43f-7f231ec64b31">
        <Properties>
            <Name>Контрагенты</Name>
            <CodeLength>9</CodeLength>
            <DescriptionLength>50</DescriptionLength>
            <CodeType>String</CodeType>
        </Properties>
    </Catalog>
</MetaDataObject>"#;
        let mdo = parse_catalog_xml(xml).unwrap();
        assert_eq!(code_attr_type(&mdo), &AttributeType::String { length: Some(9) });
    }

    #[test]
    fn document_numeric_number_type_is_typed_as_number() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Document uuid="9de71b46-e9bf-4b0b-8f3c-4abcd6a385de">
        <Properties>
            <Name>ЗаказКлиента</Name>
            <NumberLength>11</NumberLength>
            <NumberType>Number</NumberType>
        </Properties>
    </Document>
</MetaDataObject>"#;
        let mdo = parse_document_xml(xml).unwrap();
        let number = mdo
            .attributes
            .iter()
            .find(|a| a.name == "Номер")
            .expect("document must expose the Номер standard attribute");
        assert_eq!(number.attr_type, AttributeType::Number { precision: 11, scale: 0 });
    }

    #[test]
    fn parse_document_xml_reads_root_uuid() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Document uuid="9de71b46-e9bf-4b0b-8f3c-4abcd6a385dd">
        <Properties><Name>АвансовыйОтчет</Name></Properties>
    </Document>
</MetaDataObject>"#;
        let mdo = parse_document_xml(xml).unwrap();
        assert_eq!(
            mdo.uuid().map(|u| u.to_string()),
            Some("9de71b46-e9bf-4b0b-8f3c-4abcd6a385dd".to_string())
        );
    }

    #[test]
    fn parse_chart_of_accounts_xml_builds_full_account_row() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">
    <ChartOfAccounts uuid="b1c40e57-2a31-44f0-9c91-1d70f25ad101">
        <Properties>
            <Name>Хозрасчетный</Name>
            <ExtDimensionTypes>ChartOfCharacteristicTypes.ВидыСубконто1</ExtDimensionTypes>
            <CodeLength>10</CodeLength>
            <DescriptionLength>50</DescriptionLength>
        </Properties>
        <ChildObjects>
            <Attribute uuid="11111111-1111-1111-1111-111111111111">
                <Properties>
                    <Name>Долгосрочный</Name>
                    <Type><v8:Type>xs:boolean</v8:Type></Type>
                </Properties>
            </Attribute>
            <AccountingFlag uuid="22222222-2222-2222-2222-222222222222">
                <Properties>
                    <Name>Валютный</Name>
                    <Type><v8:Type>xs:boolean</v8:Type></Type>
                </Properties>
            </AccountingFlag>
            <ExtDimensionAccountingFlag uuid="33333333-3333-3333-3333-333333333333">
                <Properties>
                    <Name>Суммовой</Name>
                    <Type><v8:Type>xs:boolean</v8:Type></Type>
                </Properties>
            </ExtDimensionAccountingFlag>
        </ChildObjects>
    </ChartOfAccounts>
</MetaDataObject>"#;
        let mdo = parse_chart_of_accounts_xml(xml).unwrap();
        let names: Vec<&str> = mdo.attributes.iter().map(|a| a.name.as_str()).collect();
        for expected in ["Родитель", "Порядок", "Вид", "Забалансовый", "Валютный", "Долгосрочный"]
        {
            assert!(names.contains(&expected), "account row must have {expected}: {names:?}");
        }
        assert!(!names.contains(&"ЭтоГруппа"), "charts of accounts have no folders: {names:?}");
        assert!(
            !names.contains(&"Суммовой"),
            "ext-dimension flag belongs to ВидыСубконто, not the account row: {names:?}"
        );

        let subkonto =
            mdo.find_tabular_section("ВидыСубконто").expect("implicit ВидыСубконто section");
        let columns: Vec<&str> = subkonto.attributes().iter().map(|a| a.name()).collect();
        for expected in ["ВидСубконто", "Предопределенное", "ТолькоОбороты", "Суммовой"]
        {
            assert!(columns.contains(&expected), "ВидыСубконто must have {expected}: {columns:?}");
        }
        let kind_column = subkonto.attributes().iter().find(|a| a.name() == "ВидСубконто").unwrap();
        assert_eq!(
            kind_column.attr_type(),
            &AttributeType::Ref {
                mdo_type: MdoType::ChartOfCharacteristicTypes,
                name: "ВидыСубконто1".to_string()
            },
            "ВидСубконто is typed by the ExtDimensionTypes property"
        );
    }

    #[test]
    fn parse_chart_of_calculation_types_xml_builds_dependency_sections() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">
    <ChartOfCalculationTypes uuid="b1c40e57-2a31-44f0-9c91-1d70f25ad201">
        <Properties>
            <Name>ОсновныеНачисления</Name>
            <DescriptionLength>50</DescriptionLength>
            <DependenceOnCalculationTypes>OnActionPeriod</DependenceOnCalculationTypes>
        </Properties>
        <ChildObjects>
            <Attribute uuid="11111111-1111-1111-1111-111111111111">
                <Properties>
                    <Name>СпособРасчета</Name>
                    <Type><v8:Type>xs:string</v8:Type></Type>
                </Properties>
            </Attribute>
        </ChildObjects>
    </ChartOfCalculationTypes>
</MetaDataObject>"#;
        let mdo = parse_chart_of_calculation_types_xml(xml).unwrap();
        let names: Vec<&str> = mdo.attributes.iter().map(|a| a.name.as_str()).collect();
        for expected in ["Ссылка", "Наименование", "Предопределенный", "ПериодДействияБазовый"]
        {
            assert!(names.contains(&expected), "ПВР row must have {expected}: {names:?}");
        }

        for expected in ["ВытесняющиеВидыРасчета", "ВедущиеВидыРасчета", "БазовыеВидыРасчета"]
        {
            let section = mdo
                .find_tabular_section(expected)
                .unwrap_or_else(|| panic!("dependent ПВР must carry {expected}"));
            let kind_column =
                section.attributes().iter().find(|a| a.name() == "ВидРасчета").unwrap();
            assert_eq!(
                kind_column.attr_type(),
                &AttributeType::Ref {
                    mdo_type: MdoType::ChartOfCalculationTypes,
                    name: "ОсновныеНачисления".to_string()
                },
                "{expected}.ВидРасчета is a self-reference to the chart"
            );
        }
    }

    #[test]
    fn parse_chart_of_calculation_types_xml_independent_has_no_dependency_sections() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">
    <ChartOfCalculationTypes uuid="b1c40e57-2a31-44f0-9c91-1d70f25ad202">
        <Properties>
            <Name>ПростыеНачисления</Name>
            <DependenceOnCalculationTypes>DontUse</DependenceOnCalculationTypes>
        </Properties>
    </ChartOfCalculationTypes>
</MetaDataObject>"#;
        let mdo = parse_chart_of_calculation_types_xml(xml).unwrap();
        for absent in ["ВытесняющиеВидыРасчета", "ВедущиеВидыРасчета", "БазовыеВидыРасчета"]
        {
            assert!(
                mdo.find_tabular_section(absent).is_none(),
                "independent ПВР must not carry {absent}"
            );
        }
        let names: Vec<&str> = mdo.attributes.iter().map(|a| a.name.as_str()).collect();
        assert!(
            !names.contains(&"ПериодДействияБазовый"),
            "independent ПВР has no ПериодДействияБазовый: {names:?}"
        );
    }

    #[test]
    fn parse_task_xml_reads_addressing_attributes_as_attributes() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">
    <Task uuid="0408002c-9255-43a2-8022-82f02ee0e8f4">
        <Properties><Name>ЗадачаИсполнителя</Name></Properties>
        <ChildObjects>
            <AddressingAttribute uuid="11111111-1111-1111-1111-111111111111">
                <Properties>
                    <Name>Исполнитель</Name>
                    <Type><v8:Type>cfg:CatalogRef.Пользователи</v8:Type></Type>
                </Properties>
            </AddressingAttribute>
            <Attribute uuid="22222222-2222-2222-2222-222222222222">
                <Properties>
                    <Name>Описание</Name>
                    <Type><v8:Type>xs:string</v8:Type></Type>
                </Properties>
            </Attribute>
        </ChildObjects>
    </Task>
</MetaDataObject>"#;
        let mdo = parse_task_xml(xml).unwrap();
        assert_eq!(mdo.mdo_type, MdoType::Task);
        let names: Vec<&str> = mdo.attributes.iter().map(|a| a.name.as_str()).collect();
        assert!(names.contains(&"Исполнитель"), "addressing attribute must resolve: {names:?}");
        assert!(names.contains(&"Описание"), "regular attribute still present: {names:?}");
    }

    #[test]
    fn parse_xml_without_uuid_attribute_degrades_to_none() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Catalog>
        <Properties><Name>NoUuid</Name></Properties>
    </Catalog>
</MetaDataObject>"#;
        let mdo = parse_catalog_xml(xml).unwrap();
        assert_eq!(mdo.uuid(), None);
    }

    #[test]
    fn malformed_uuid_attribute_degrades_to_none() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Catalog uuid="not-a-uuid">
        <Properties><Name>BadUuid</Name></Properties>
    </Catalog>
</MetaDataObject>"#;
        let mdo = parse_catalog_xml(xml).unwrap();
        assert_eq!(mdo.uuid(), None);
    }

    #[test]
    fn edt_inline_predefined_exchange_plan_content_queue_dimensions_and_code_types() {
        // 1. Catalog with BOM, omitted codeType (EMF default Number), and nested inline <predefined>
        let cat_xml = "\u{feff}<mdclass:Catalog xmlns:mdclass=\"http://g5.1c.ru/v8/dt/metadata/mdclass\" uuid=\"00000000-0000-0000-0000-000000000001\">
            <name>Товары</name>
            <codeLength>9</codeLength>
            <predefined>
                <items id=\"11111111-1111-1111-1111-111111111111\">
                    <name>ГруппаУслуги</name>
                    <isFolder>true</isFolder>
                    <content id=\"22222222-2222-2222-2222-222222222222\">
                        <name>Доставка</name>
                    </content>
                </items>
            </predefined>
        </mdclass:Catalog>";
        let cat = parse_catalog_xml(cat_xml).unwrap();
        assert_eq!(
            cat.find_attribute("Код").unwrap().attr_type,
            AttributeType::Number { precision: 9, scale: 0 }
        );
        assert!(cat.predefined_set_known());
        assert_eq!(cat.predefined_items.len(), 2);
        assert!(cat.find_predefined_item("Доставка").is_some());

        // 2. ChartOfAccounts keeps String code (no codeType in MdClass.xcore) and parses predefined accounts
        let coa_xml = r#"<mdclass:ChartOfAccounts xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000002">
            <name>Хозрасчетный</name>
            <codeLength>8</codeLength>
            <predefined>
                <items id="33333333-3333-3333-3333-333333333333">
                    <name>Основной</name>
                    <code>01</code>
                    <childItems id="44444444-4444-4444-4444-444444444444">
                        <name>Субсчет</name>
                        <code>01.01</code>
                    </childItems>
                </items>
            </predefined>
        </mdclass:ChartOfAccounts>"#;
        let coa = parse_chart_of_accounts_xml(coa_xml).unwrap();
        assert_eq!(
            coa.find_attribute("Код").unwrap().attr_type,
            AttributeType::String { length: Some(8) }
        );
        assert_eq!(coa.predefined_items.len(), 2);
        assert_eq!(coa.read_properties.predefined_accounts.as_ref().unwrap().len(), 2);

        // 3. ExchangePlan inline <content> + String code
        let ep_xml = r#"<mdclass:ExchangePlan xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000003">
            <name>Обмен</name>
            <codeLength>10</codeLength>
            <content>
                <mdObject>Catalog.Товары</mdObject>
                <autoRecord>Allow</autoRecord>
            </content>
        </mdclass:ExchangePlan>"#;
        let ep = parse_exchange_plan_xml(ep_xml).unwrap();
        assert_eq!(
            ep.find_attribute("Код").unwrap().attr_type,
            AttributeType::String { length: Some(10) }
        );
        let items = ep.read_properties.exchange_plan_content.as_ref().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].metadata, "Catalog.Товары");
        assert_eq!(items[0].auto_record.as_deref(), Some("Allow"));

        // 4. Queue <dimensions>
        let q_xml = r#"<mdclass:Queue xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000004">
            <name>ОчередьСобытий</name>
            <dimensions uuid="55555555-5555-5555-5555-555555555555">
                <name>Источник</name>
                <type><types>String</types><stringQualifiers><length>50</length></stringQualifiers></type>
            </dimensions>
        </mdclass:Queue>"#;
        let q = parse_queue_xml(q_xml).unwrap();
        assert!(q.find_attribute("Источник").is_some());

        // 5. Malformed ExchangePlan content is NOT marked complete
        let bad_ep = parse_exchange_plan_xml(
            r#"<mdclass:ExchangePlan xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000005"><name>Обмен</name><content><autoRecord>Allow</autoRecord></content></mdclass:ExchangePlan>"#,
        )
        .unwrap();
        assert!(!bad_ep.read_properties.exchange_plan_content_complete);
        assert!(bad_ep.read_properties.exchange_plan_content.is_none());

        // 6. Adopted ChartOfAccounts preserves extensionState AND does not overwrite base
        //    predefined item UUID with AdoptedCheck anchor UUID on overlay merge.
        let adopted_coa = parse_chart_of_accounts_xml(
            r#"<m:ChartOfAccounts xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass/extension"><name>Accounts</name><objectBelonging>Adopted</objectBelonging><predefined><items id="check"><name>Cash</name><extensionState>AdoptedCheck</extensionState><childItems id="own"><name>CashDesk</name><code>50.01</code></childItems></items></predefined></m:ChartOfAccounts>"#,
        )
        .unwrap();
        let mut base_coa = parse_chart_of_accounts_xml(
            r#"<m:ChartOfAccounts xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Accounts</name><predefined><items id="base"><name>Cash</name><code>50</code></items></predefined></m:ChartOfAccounts>"#,
        )
        .unwrap();
        base_coa.apply_extension_overlay(&adopted_coa);
        assert_eq!(base_coa.find_predefined_item("Cash").unwrap().uuid, "base");
        assert_eq!(base_coa.find_predefined_item("CashDesk").unwrap().uuid, "own");
        assert_eq!(base_coa.read_properties.predefined_accounts.as_ref().unwrap()[0].uuid, "base");
        let accts = adopted_coa.read_properties.predefined_accounts.unwrap();
        assert_eq!(accts[0].extension_state.as_deref(), Some("AdoptedCheck"));
        assert_eq!(accts[1].parent.as_deref(), Some("check"));

        // 7. Malformed ChartOfAccounts predefined item yields identical predefined_set_known()
        //    in both full and semantic parse modes.
        let malformed_coa = r#"<m:ChartOfAccounts xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>A</name><predefined><items id="1"><code>50</code></items></predefined></m:ChartOfAccounts>"#;
        let full =
            crate::parse_metadata_object_from_texts(MdoType::ChartOfAccounts, malformed_coa, None)
                .unwrap();
        let semantic = crate::parse_metadata_object_from_texts_semantic(
            MdoType::ChartOfAccounts,
            malformed_coa,
            None,
        )
        .unwrap();
        assert!(!full.predefined_set_known());
        assert!(!semantic.predefined_set_known());

        // 7b. Semantic mode omits inspection-only `read_properties.predefined_accounts` in
        //     both Designer and EDT, while full mode enforces `AdoptedCheck` anchors identically.
        let empty_base = r#"<m:ChartOfAccounts xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>A</name><predefined/></m:ChartOfAccounts>"#;
        let check_ext = r#"<m:ChartOfAccounts xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass/extension"><name>A</name><objectBelonging>Adopted</objectBelonging><predefined><items id="check"><name>Cash</name><extensionState>AdoptedCheck</extensionState></items></predefined></m:ChartOfAccounts>"#;
        let designer_sem = crate::parse_metadata_object_from_texts_semantic(
            MdoType::ChartOfAccounts,
            "<MetaDataObject><ChartOfAccounts><Properties><Name>A</Name></Properties></ChartOfAccounts></MetaDataObject>",
            Some("<PredefinedData><Item id='base'><Name>Cash</Name><Code>50</Code></Item></PredefinedData>"),
        )
        .unwrap();
        assert!(designer_sem.read_properties.predefined_accounts.is_none());
        let edt_sem = crate::parse_metadata_object_from_texts_semantic(
            MdoType::ChartOfAccounts,
            r#"<m:ChartOfAccounts xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>A</name><predefined><items id="base"><name>Cash</name><code>50</code></items></predefined></m:ChartOfAccounts>"#,
            None,
        )
        .unwrap();
        assert!(edt_sem.read_properties.predefined_accounts.is_none());

        let mut a =
            crate::parse_metadata_object_from_texts(MdoType::ChartOfAccounts, empty_base, None)
                .unwrap();
        let check_full =
            crate::parse_metadata_object_from_texts(MdoType::ChartOfAccounts, check_ext, None)
                .unwrap();
        a.apply_extension_overlay(&check_full);
        assert!(!a.predefined_set_known());

        let mut mixed = crate::parse_metadata_object_from_texts(
            MdoType::ChartOfAccounts,
            "<MetaDataObject><ChartOfAccounts><Properties><Name>A</Name></Properties></ChartOfAccounts></MetaDataObject>",
            Some("<PredefinedData><Item id='base'><Name>Cash</Name><Code>50</Code></Item></PredefinedData>"),
        )
        .unwrap();
        mixed.apply_extension_overlay(&check_full);
        assert!(mixed.predefined_set_known());

        // 8. Member with a missing-key <synonym> marks synonym_complete = Some(false).
        let partial_syn = parse_catalog_xml(
            r#"<m:Catalog xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>C</name><attributes><name>A</name><synonym><key>ru</key><value>Код</value></synonym><synonym><value>Code</value></synonym></attributes></m:Catalog>"#,
        )
        .unwrap();
        assert_eq!(partial_syn.read_properties.members[0].synonym_complete, Some(false));

        // 9. Catalog with a nameless <predefined><items> node marks predefined_set_known() false,
        //    ChartOfAccounts missing id agrees in full & semantic modes, and incomplete overlay
        //    synonym keeps synonym_complete == Some(false) on merge.
        let malformed_cat = parse_catalog_xml(
            r#"<m:Catalog xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>C</name><predefined><items id="1"><code>01</code></items></predefined></m:Catalog>"#,
        )
        .unwrap();
        assert!(!malformed_cat.predefined_set_known());

        let no_id_coa = r#"<m:ChartOfAccounts xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>A</name><predefined><items><name>Cash</name></items></predefined></m:ChartOfAccounts>"#;
        assert!(!crate::parse_metadata_object_from_texts(
            MdoType::ChartOfAccounts,
            no_id_coa,
            None
        )
        .unwrap()
        .predefined_set_known());
        assert!(!crate::parse_metadata_object_from_texts_semantic(
            MdoType::ChartOfAccounts,
            no_id_coa,
            None,
        )
        .unwrap()
        .predefined_set_known());

        let mut base_syn = parse_catalog_xml(
            r#"<m:Catalog xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>C</name><synonym><key>ru</key><value>База</value></synonym></m:Catalog>"#,
        )
        .unwrap();
        let dup_ext_syn = parse_catalog_xml(
            r#"<m:Catalog xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass/extension"><name>C</name><objectBelonging>Adopted</objectBelonging><synonym><key>ru</key><value>X</value></synonym><synonym><key>ru</key><value>Y</value></synonym></m:Catalog>"#,
        )
        .unwrap();
        assert_eq!(dup_ext_syn.read_properties.synonym_complete, Some(false));
        base_syn.apply_extension_overlay(&dup_ext_syn);
        assert_eq!(base_syn.read_properties.synonym_complete, Some(false));
    }

    #[test]
    fn edt_partial_standard_attr_and_dependency_and_inactive_type_extension_overlays() {
        // 1. Partial codeType=Checked (default Number) onto String(9) derives Number(9,0),
        //    and reverse codeLength=12 onto String(9) preserves String(12); same for Document numberType.
        let cat = |body: &str| {
            parse_catalog_xml(&format!(
                r#"<m:Catalog xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>C</name>{body}</m:Catalog>"#
            ))
            .unwrap()
        };
        let mut b = cat("<codeLength>9</codeLength><codeType>String</codeType>");
        b.apply_extension_overlay(&cat(
            "<objectBelonging>Adopted</objectBelonging><extension><codeType>Checked</codeType></extension>",
        ));
        assert_eq!(
            b.find_attribute("Код").unwrap().attr_type,
            AttributeType::Number { precision: 9, scale: 0 }
        );
        let mut b2 = cat("<codeLength>9</codeLength><codeType>String</codeType>");
        b2.apply_extension_overlay(&cat(
            "<objectBelonging>Adopted</objectBelonging><codeLength>12</codeLength>",
        ));
        assert_eq!(
            b2.find_attribute("Код").unwrap().attr_type,
            AttributeType::String { length: Some(12) }
        );

        let doc = |body: &str| {
            parse_document_xml(&format!(
                r#"<m:Document xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>D</name>{body}</m:Document>"#
            ))
            .unwrap()
        };
        let mut d = doc("<numberLength>11</numberLength><numberType>String</numberType>");
        d.apply_extension_overlay(&doc(
            "<objectBelonging>Adopted</objectBelonging><extension><numberType>Checked</numberType></extension>",
        ));
        assert_eq!(
            d.find_attribute("Номер").unwrap().attr_type,
            AttributeType::Number { precision: 11, scale: 0 }
        );

        // 2. ChartOfCalculationTypes Checked dependenceOnCalculationTypes (DontUse) removes
        //    both ПериодДействияБазовый and the three dependency tabular sections.
        let cct = |body: &str| {
            parse_chart_of_calculation_types_xml(&format!(
                r#"<m:ChartOfCalculationTypes xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>P</name>{body}</m:ChartOfCalculationTypes>"#
            ))
            .unwrap()
        };
        let mut p =
            cct("<dependenceOnCalculationTypes>OnActionPeriod</dependenceOnCalculationTypes>");
        assert!(p.find_attribute("ПериодДействияБазовый").is_some());
        assert!(p.find_tabular_section("БазовыеВидыРасчета").is_some());
        p.apply_extension_overlay(&cct(
            "<objectBelonging>Adopted</objectBelonging><extension><dependenceOnCalculationTypes>Checked</dependenceOnCalculationTypes></extension>",
        ));
        assert!(p.find_attribute("ПериодДействияБазовый").is_none());
        assert!(p.find_tabular_section("БазовыеВидыРасчета").is_none());
        assert!(p.find_tabular_section("ВедущиеВидыРасчета").is_none());
        assert!(p.find_tabular_section("ВытесняющиеВидыРасчета").is_none());

        // 3. Adopted attribute & tabular section column with only inactive typeExtension (<state>None</state>)
        //    preserve their inherited base types.
        let mut m = cat(
            r#"<attributes><name>Flag</name><type><types>Boolean</types></type></attributes>
               <tabularSections><name>Rows</name><attributes><name>Col</name><type><types>Date</types></type></attributes></tabularSections>"#,
        );
        m.apply_extension_overlay(&cat(
            r#"<objectBelonging>Adopted</objectBelonging>
               <attributes><name>Flag</name><extension><typeExtension><types><state>None</state><type>String</type></types></typeExtension></extension></attributes>
               <tabularSections><name>Rows</name><attributes><name>Col</name><extension><typeExtension><types><state>None</state><type>String</type></types></typeExtension></extension></attributes></tabularSections>"#,
        ));
        assert_eq!(m.find_attribute("Flag").unwrap().attr_type, AttributeType::Boolean);
        assert_eq!(
            m.find_tabular_section("Rows").unwrap().attributes()[0].attr_type(),
            &AttributeType::Date
        );

        // 4. Adopted hierarchical catalog activating hierarchyType=Checked (HierarchyFoldersAndItems)
        //    re-derives `ЭтоГруппа`, and active `codeSeries=Extended` resets `WithinSubordination` -> `WholeCatalog`.
        let mut h =
            cat("<hierarchical>true</hierarchical><hierarchyType>HierarchyOfItems</hierarchyType>");
        h.apply_extension_overlay(&cat(
            "<objectBelonging>Adopted</objectBelonging><extension><hierarchyType>Checked</hierarchyType></extension>",
        ));
        assert_eq!(h.read_properties.hierarchical, Some(true));
        assert_eq!(h.read_properties.hierarchy_type.as_deref(), Some("HierarchyFoldersAndItems"));
        assert!(h.find_attribute("ЭтоГруппа").is_some());

        let mut cs = cat(
            "<hierarchical>true</hierarchical><codeLength>9</codeLength><checkUnique>true</checkUnique><codeSeries>WithinSubordination</codeSeries>",
        );
        let cs_ext = cat(
            "<objectBelonging>Adopted</objectBelonging><extension><codeSeries>Extended</codeSeries></extension>",
        );
        assert!(cs_ext.code_series.is_whole());
        cs.apply_extension_overlay(&cs_ext);
        assert!(cs.is_find_by_code_safe());

        // 5. Adopted overlay omitting codeSeries preserves base WithinSubordination.
        let mut cs_keep = cat(
            "<hierarchical>true</hierarchical><codeLength>9</codeLength><checkUnique>true</checkUnique><codeSeries>WithinSubordination</codeSeries>",
        );
        assert!(!cs_keep.is_find_by_code_safe());
        cs_keep.apply_extension_overlay(&cat("<objectBelonging>Adopted</objectBelonging>"));
        assert!(!cs_keep.is_find_by_code_safe());

        // 6. Explicitly present empty tags (<hierarchical/>, <codeType/>) never substitute EMF defaults.
        assert_eq!(cat("<hierarchical/>").read_properties.hierarchical, None);
        let mut h_base = cat("<hierarchical>true</hierarchical>");
        h_base.apply_extension_overlay(&cat(
            "<objectBelonging>Adopted</objectBelonging><extension><hierarchical>Checked</hierarchical></extension><hierarchical/>",
        ));
        assert_eq!(h_base.read_properties.hierarchical, Some(true));

        let mut ct_base = cat("<codeLength>9</codeLength><codeType>String</codeType>");
        ct_base.apply_extension_overlay(&cat(
            "<objectBelonging>Adopted</objectBelonging><extension><codeType>Checked</codeType></extension><codeType/>",
        ));
        assert_eq!(
            ct_base.find_attribute("Код").unwrap().attr_type,
            AttributeType::String { length: Some(9) }
        );

        // 7. Foreign-namespace child elements are ignored and never overwrite base attributes.
        let mut ns_base =
            cat("<attributes><name>Flag</name><type><types>Boolean</types></type></attributes>");
        ns_base.apply_extension_overlay(&cat(
            r#"<objectBelonging>Adopted</objectBelonging><v:attributes xmlns:v="urn:vendor"><name>Flag</name><extension><typeExtension><types><state>Extended</state><type>String</type></types></typeExtension></extension></v:attributes>"#,
        ));
        assert_eq!(ns_base.find_attribute("Flag").unwrap().attr_type, AttributeType::Boolean);

        // 8. Non-hierarchical catalog keeps proven absence of `ЭтоГруппа` after partial hierarchyType overlay.
        let mut non_hier = cat("<hierarchical>false</hierarchical>");
        assert!(non_hier.absent_conditional_standard_attribute("ЭтоГруппа"));
        non_hier.apply_extension_overlay(&cat(
            "<objectBelonging>Adopted</objectBelonging><extension><hierarchyType>Checked</hierarchyType></extension>",
        ));
        assert!(non_hier.absent_conditional_standard_attribute("ЭтоГруппа"));
        assert!(!non_hier.unknown_conditional_standard_attribute("ЭтоГруппа"));

        // 9. Unknown hierarchyType token never turns `ЭтоГруппа` into proven absence.
        let mut unk_hier = cat("<hierarchical>true</hierarchical>");
        unk_hier.apply_extension_overlay(&cat(
            "<objectBelonging>Adopted</objectBelonging><hierarchyType>Unexpected</hierarchyType>",
        ));
        assert!(!unk_hier.absent_conditional_standard_attribute("ЭтоГруппа"));

        // 10. Unknown codeType token never turns a numeric Code into String.
        let mut unk_code = cat("<codeLength>9</codeLength>");
        unk_code.apply_extension_overlay(&cat(
            "<objectBelonging>Adopted</objectBelonging><codeType>Unexpected</codeType>",
        ));
        assert_eq!(
            unk_code.find_attribute("Код").unwrap().attr_type,
            AttributeType::Number { precision: 9, scale: 0 }
        );
    }
}
