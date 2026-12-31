use crate::dimension::Dimension;
use crate::error::{MetadataError, Result};
use crate::metadata_object::MdoType;
use crate::register::{
    AccumulationRegisterType, Register, RegisterAttribute, RegisterPeriodicity, RegisterResource,
};

use super::helpers::{
    child_bool, child_text, child_u32, find_child, find_mdo_element, is_edt_mdclass_root,
    parse_edt_extension_ownership, parse_extension_ownership, parse_uuid, parse_xml,
    same_ns_find_child,
};
use super::standard_attributes::{
    add_accumulation_register_standard_attrs, add_information_register_standard_attrs,
};
use super::type_parser::{parse_edt_effective_type, parse_type_xml};

pub fn parse_information_register_xml(xml: &str) -> Result<Register> {
    parse_register_xml_with_options(xml, MdoType::InformationRegister, true)
}

pub fn parse_accumulation_register_xml(xml: &str) -> Result<Register> {
    parse_register_xml_with_options(xml, MdoType::AccumulationRegister, true)
}

pub fn parse_accounting_register_xml(xml: &str) -> Result<Register> {
    parse_register_xml_with_options(xml, MdoType::AccountingRegister, true)
}

pub fn parse_calculation_register_xml(xml: &str) -> Result<Register> {
    parse_register_xml_with_options(xml, MdoType::CalculationRegister, true)
}

fn keeps_totals(kind: MdoType) -> bool {
    matches!(kind, MdoType::AccumulationRegister | MdoType::AccountingRegister)
}

pub(crate) fn parse_register_xml_with_options(
    xml: &str,
    mdo_type: MdoType,
    include_read_properties: bool,
) -> Result<Register> {
    let _span = tracing::debug_span!("parse_register_xml", ?mdo_type).entered();

    let doc = parse_xml(xml)?;
    let root = doc.root_element();
    if is_edt_mdclass_root(root) {
        use super::helpers::{
            edt_child_text, edt_child_text_or_default, edt_extension_node,
            edt_extension_prop_active, edt_find_child,
        };

        let edt_bool = |node: roxmltree::Node<'_, '_>, tag: &str| {
            edt_child_text(node, tag).is_some_and(|s| s.eq_ignore_ascii_case("true"))
        };
        let edt_optional_bool = |node: roxmltree::Node<'_, '_>, tag: &str| {
            edt_find_child(node, tag).and_then(node_strict_bool)
        };

        let uuid = parse_uuid(root.attribute("uuid").unwrap_or(""), "register")?;
        let object_name = edt_child_text(root, "name").unwrap_or("").to_string();
        let (belonging, target) = parse_edt_extension_ownership(root);
        let is_own = belonging == crate::enums::ObjectBelonging::Own;
        let ext = edt_extension_node(root);
        let prop_active = |tag: &str| is_own || edt_extension_prop_active(ext, tag);
        let periodicity_str = edt_child_text_or_default(
            root,
            "informationRegisterPeriodicity",
            prop_active("informationRegisterPeriodicity")
                && mdo_type == MdoType::InformationRegister,
            "Nonperiodical",
        );
        let write_mode = edt_child_text_or_default(
            root,
            "writeMode",
            prop_active("writeMode") && mdo_type == MdoType::InformationRegister,
            "Independent",
        );
        let recorder_subordinate = mdo_type == MdoType::InformationRegister
            && write_mode.as_deref() == Some("RecorderSubordinate");
        let enable_totals_slice_first = edt_bool(root, "enableTotalsSliceFirst");
        let enable_totals_slice_last = edt_bool(root, "enableTotalsSliceLast");
        let register_type_str = edt_child_text_or_default(
            root,
            "registerType",
            prop_active("registerType") && mdo_type == MdoType::AccumulationRegister,
            "Balance",
        );
        let (correspondence, chart_of_accounts, period_adjustment_length) =
            if mdo_type == MdoType::AccountingRegister {
                let coa = edt_child_text(root, "chartOfAccounts").and_then(|raw| {
                    let (prefix, name) = raw.trim().split_once('.')?;
                    (prefix == "ChartOfAccounts" && !name.is_empty()).then(|| name.to_string())
                });
                let corr = match edt_find_child(root, "correspondence") {
                    Some(_) => edt_optional_bool(root, "correspondence"),
                    None if prop_active("correspondence") => Some(false),
                    None => None,
                };
                let pal = match edt_find_child(root, "periodAdjustmentLength") {
                    Some(length) => length.text().and_then(|s| s.trim().parse().ok()),
                    None if prop_active("periodAdjustmentLength") => Some(0),
                    None => None,
                };
                (corr, coa, pal)
            } else {
                (None, None, None)
            };
        let (schedule, schedule_value) = if mdo_type == MdoType::CalculationRegister {
            (
                edt_child_text(root, "schedule").and_then(parse_schedule_register_ref),
                edt_child_text(root, "scheduleValue").and_then(parse_schedule_value_ref),
            )
        } else {
            (None, None)
        };
        let action_period = (mdo_type == MdoType::CalculationRegister)
            .then(|| match edt_find_child(root, "actionPeriod") {
                Some(_) => edt_optional_bool(root, "actionPeriod"),
                None => prop_active("actionPeriod").then_some(false),
            })
            .flatten();

        let mut dimensions = Vec::new();
        let mut resources = Vec::new();
        let mut attributes = Vec::new();
        if mdo_type == MdoType::InformationRegister {
            add_information_register_standard_attrs(
                &mut attributes,
                &object_name,
                periodicity_str.as_deref(),
                recorder_subordinate,
            );
        } else if mdo_type == MdoType::AccumulationRegister {
            add_accumulation_register_standard_attrs(&mut attributes, &object_name);
        }
        for child in
            root.children().filter(|n| n.is_element() && n.tag_name().namespace().is_none())
        {
            match child.tag_name().name() {
                "dimensions" => {
                    let dim_uuid = child
                        .attribute("uuid")
                        .and_then(|s| parse_uuid(s, "dimension").ok())
                        .unwrap_or_else(uuid::Uuid::nil);
                    let dim_name = edt_child_text(child, "name").unwrap_or("").to_string();
                    let (child_belonging, _) = parse_edt_extension_ownership(child);
                    let child_own = child_belonging == crate::enums::ObjectBelonging::Own;
                    let child_ext = edt_extension_node(child);
                    let child_prop_active =
                        |tag: &str| child_own || edt_extension_prop_active(child_ext, tag);
                    let balance = match edt_find_child(child, "balance") {
                        Some(_) => edt_optional_bool(child, "balance"),
                        None if child_prop_active("balance")
                            && mdo_type == MdoType::AccountingRegister =>
                        {
                            Some(false)
                        }
                        None => None,
                    };
                    let explicit_deny = match edt_find_child(child, "denyIncompleteValues") {
                        Some(_) => edt_optional_bool(child, "denyIncompleteValues"),
                        None if child_prop_active("denyIncompleteValues") => Some(false),
                        None => None,
                    };
                    let explicit_master = match edt_find_child(child, "master") {
                        Some(_) => edt_optional_bool(child, "master"),
                        None if child_prop_active("master") => Some(false),
                        None => None,
                    };
                    let mut dim = Dimension::builder()
                        .uuid(dim_uuid)
                        .name(dim_name)
                        .deny_incomplete_values(explicit_deny.unwrap_or(false))
                        .master(explicit_master.unwrap_or(false))
                        .indexing(match edt_find_child(child, "indexing") {
                            Some(node) => node.text().map(str::trim).unwrap_or("").to_string(),
                            None if child_prop_active("indexing") => "DontIndex".to_string(),
                            None => String::new(),
                        })
                        .balance(balance)
                        .build();
                    dim.explicit_deny_incomplete_values = explicit_deny;
                    dim.explicit_master = explicit_master;
                    if let Some(dim_type) =
                        parse_edt_effective_type(child, "type", "typeExtension")?
                    {
                        dim.set_type_str(format!("{dim_type}"));
                        dim.set_attr_type(dim_type);
                    }
                    dimensions.push(dim);
                }
                "resources" => {
                    let res_uuid = child
                        .attribute("uuid")
                        .and_then(|s| parse_uuid(s, "resource").ok())
                        .unwrap_or_else(uuid::Uuid::nil);
                    let res_name = edt_child_text(child, "name").unwrap_or("").to_string();
                    let (child_belonging, _) = parse_edt_extension_ownership(child);
                    let child_own = child_belonging == crate::enums::ObjectBelonging::Own;
                    let child_balance_active = child_own
                        || edt_extension_prop_active(edt_extension_node(child), "balance");
                    let balance = match edt_find_child(child, "balance") {
                        Some(_) => edt_optional_bool(child, "balance"),
                        None if child_balance_active && mdo_type == MdoType::AccountingRegister => {
                            Some(false)
                        }
                        None => None,
                    };
                    let mut res = RegisterResource::new(res_uuid, res_name);
                    res.set_balance(balance);
                    if let Some(res_type) =
                        parse_edt_effective_type(child, "type", "typeExtension")?
                    {
                        res.set_type_str(format!("{res_type}"));
                        res.set_attr_type(res_type);
                    }
                    resources.push(res);
                }
                "attributes" => {
                    let attr_uuid = child
                        .attribute("uuid")
                        .and_then(|s| parse_uuid(s, "register attribute").ok())
                        .unwrap_or_else(uuid::Uuid::nil);
                    let attr_name = edt_child_text(child, "name").unwrap_or("").to_string();
                    let mut attr = RegisterAttribute::new(attr_uuid, attr_name);
                    if let Some(attr_type) =
                        parse_edt_effective_type(child, "type", "typeExtension")?
                    {
                        attr.set_type_str(format!("{attr_type}"));
                        attr.set_attr_type(attr_type);
                    }
                    attributes.push(attr);
                }
                _ => {}
            }
        }
        let periodicity = parse_periodicity(periodicity_str.as_deref(), mdo_type);
        let register_type = parse_register_type(register_type_str.as_deref(), mdo_type);
        let mut register = Register::builder()
            .uuid(uuid)
            .extension_ownership(belonging, target)
            .name(object_name)
            .mdo_type(mdo_type)
            .dimensions(dimensions)
            .resources(resources)
            .attributes(attributes)
            .periodicity(periodicity)
            .recorder_subordinate(recorder_subordinate)
            .register_type(register_type)
            .enable_totals_slice_first(enable_totals_slice_first)
            .enable_totals_slice_last(enable_totals_slice_last)
            .correspondence(correspondence)
            .chart_of_accounts(chart_of_accounts)
            .period_adjustment_length(period_adjustment_length)
            .schedule(schedule)
            .schedule_value(schedule_value)
            .action_period(action_period)
            .build();
        if keeps_totals(mdo_type) {
            register.set_enable_totals_splitting(
                edt_optional_bool(root, "enableTotalsSplitting").or_else(|| {
                    // EDT leaves a false boolean out.
                    (edt_find_child(root, "enableTotalsSplitting").is_none()
                        && prop_active("enableTotalsSplitting"))
                    .then_some(false)
                }),
            );
        }
        if include_read_properties {
            register.set_read_properties(super::read_properties::parse_edt_read_properties(root));
            if mdo_type == MdoType::InformationRegister {
                register.set_periodicity_raw(periodicity_str);
            }
        }
        // Keep `write_mode` consistent between full and semantic loads so
        // `recorder_subordination()` and `apply_extension_overlay()` always agree.
        if mdo_type == MdoType::InformationRegister {
            register.set_write_mode(write_mode);
        }
        return Ok(register);
    }

    let mdo = find_mdo_element(&doc)
        .ok_or_else(|| MetadataError::InvalidFormat("No register element found".to_string()))?;

    let uuid_str = mdo.attribute("uuid").unwrap_or("");
    let uuid = parse_uuid(uuid_str, "register")?;

    let props = find_child(mdo, "Properties")
        .ok_or_else(|| MetadataError::InvalidFormat("Register missing Properties".to_string()))?;

    let object_name = child_text(props, "Name").unwrap_or("").to_string();
    let (belonging, target) = parse_extension_ownership(props);
    let periodicity_str =
        child_text(props, "InformationRegisterPeriodicity").map(|s| s.to_string());
    let recorder_subordinate = mdo_type == MdoType::InformationRegister
        && child_text(props, "WriteMode") == Some("RecorderSubordinate");
    let enable_totals_slice_first = child_bool(props, "EnableTotalsSliceFirst");
    let enable_totals_slice_last = child_bool(props, "EnableTotalsSliceLast");
    let register_type_str = child_text(props, "RegisterType").map(|s| s.to_string());
    let (correspondence, chart_of_accounts, period_adjustment_length) =
        if mdo_type == MdoType::AccountingRegister {
            (
                optional_bool(props, "Correspondence"),
                child_text(props, "ChartOfAccounts").and_then(|raw| {
                    let (_, name) = raw.trim().split_once('.')?;
                    let name = name.trim();
                    (!name.is_empty()).then(|| name.to_string())
                }),
                child_u32(props, "PeriodAdjustmentLength"),
            )
        } else {
            (None, None, None)
        };
    let (schedule, schedule_value) = if mdo_type == MdoType::CalculationRegister {
        (
            child_text(props, "Schedule").and_then(parse_schedule_register_ref),
            child_text(props, "ScheduleValue").and_then(parse_schedule_value_ref),
        )
    } else {
        (None, None)
    };
    let action_period = (mdo_type == MdoType::CalculationRegister)
        .then(|| same_ns_find_child(props, "ActionPeriod").and_then(node_strict_bool))
        .flatten();

    let mut attributes = Vec::new();
    match mdo_type {
        MdoType::InformationRegister => {
            add_information_register_standard_attrs(
                &mut attributes,
                &object_name,
                periodicity_str.as_deref(),
                recorder_subordinate,
            );
        }
        MdoType::AccumulationRegister => {
            add_accumulation_register_standard_attrs(&mut attributes, &object_name);
        }
        _ => {}
    }

    let mut dimensions = Vec::new();
    let mut resources = Vec::new();

    if let Some(child_objects) = find_child(mdo, "ChildObjects") {
        let count = |kind| {
            child_objects
                .children()
                .filter(|child| child.is_element() && child.tag_name().name() == kind)
                .count()
        };
        dimensions.reserve_exact(count("Dimension"));
        resources.reserve_exact(count("Resource"));
        attributes.reserve_exact(count("Attribute"));
        for child in child_objects.children().filter(|n| n.is_element()) {
            match child.tag_name().name() {
                "Dimension" => {
                    dimensions.push(parse_dimension_node(child)?);
                }
                "Resource" => {
                    resources.push(parse_resource_node(child)?);
                }
                "Attribute" => {
                    parse_register_attr_node(child, &mut attributes)?;
                }
                _ => {}
            }
        }
    }

    let periodicity = parse_periodicity(periodicity_str.as_deref(), mdo_type);
    let register_type = parse_register_type(register_type_str.as_deref(), mdo_type);

    let mut register = Register::builder()
        .uuid(uuid)
        .extension_ownership(belonging, target)
        .name(object_name)
        .mdo_type(mdo_type)
        .dimensions(dimensions)
        .resources(resources)
        .attributes(attributes)
        .periodicity(periodicity)
        .recorder_subordinate(recorder_subordinate)
        .register_type(register_type)
        .enable_totals_slice_first(enable_totals_slice_first)
        .enable_totals_slice_last(enable_totals_slice_last)
        .correspondence(correspondence)
        .chart_of_accounts(chart_of_accounts)
        .period_adjustment_length(period_adjustment_length)
        .schedule(schedule)
        .schedule_value(schedule_value)
        .action_period(action_period)
        .build();
    if keeps_totals(mdo_type) {
        register.set_enable_totals_splitting(
            same_ns_find_child(props, "EnableTotalsSplitting").and_then(node_strict_bool),
        );
    }
    if include_read_properties {
        register.set_read_properties(super::read_properties::parse_read_properties(mdo));
    } else if mdo_type == MdoType::InformationRegister {
        // `recorder_subordination()` inspects `write_mode`; keep that scalar without
        // parsing the full inspection tree.
        register.set_write_mode(child_text(props, "WriteMode").map(str::to_owned));
    }

    tracing::debug!(
        register_name = %register.name(),
        uuid = %register.uuid(),
        mdo_type = ?register.mdo_type(),
        dimensions = register.dimensions().len(),
        resources = register.resources().len(),
        attributes = register.attributes().len(),
        "parsed register"
    );

    Ok(register)
}

fn parse_dimension_node(node: roxmltree::Node<'_, '_>) -> Result<Dimension> {
    let uuid_str = node.attribute("uuid").unwrap_or("");
    let dim_uuid = parse_uuid(uuid_str, "dimension")?;

    let props = find_child(node, "Properties")
        .ok_or_else(|| MetadataError::InvalidFormat("Dimension missing Properties".to_string()))?;

    let name = child_text(props, "Name").unwrap_or("").to_string();

    let _span = tracing::debug_span!("parse_dimension", dim_name = %name).entered();

    let deny_incomplete_values = child_bool(props, "DenyIncompleteValues");
    let master = child_bool(props, "Master");
    let indexing = child_text(props, "Indexing").unwrap_or("").to_string();

    let mut dimension = Dimension::builder()
        .uuid(dim_uuid)
        .name(name)
        .deny_incomplete_values(deny_incomplete_values)
        .master(master)
        .indexing(indexing)
        .balance(optional_bool(props, "Balance"))
        .build();

    if let Some(type_node) = find_child(props, "Type") {
        let dim_type = parse_type_xml(type_node)?;
        dimension.set_type_str(format!("{}", dim_type));
        dimension.set_attr_type(dim_type);
    }

    Ok(dimension)
}

fn parse_resource_node(node: roxmltree::Node<'_, '_>) -> Result<RegisterResource> {
    let uuid_str = node.attribute("uuid").unwrap_or("");
    let resource_uuid = parse_uuid(uuid_str, "resource")?;

    let props = find_child(node, "Properties")
        .ok_or_else(|| MetadataError::InvalidFormat("Resource missing Properties".to_string()))?;

    let name = child_text(props, "Name").unwrap_or("").to_string();

    let _span = tracing::debug_span!("parse_resource", resource_name = %name).entered();

    let mut resource = RegisterResource::new(resource_uuid, name);
    resource.set_balance(optional_bool(props, "Balance"));

    let type_node = find_child(props, "Type")
        .ok_or_else(|| MetadataError::InvalidFormat("Resource missing Type".to_string()))?;
    let resource_type = parse_type_xml(type_node)?;
    resource.set_type_str(format!("{}", resource_type));
    resource.set_attr_type(resource_type);

    Ok(resource)
}

fn parse_register_attr_node(
    node: roxmltree::Node<'_, '_>,
    attributes: &mut Vec<RegisterAttribute>,
) -> Result<()> {
    let uuid_str = node.attribute("uuid").unwrap_or("");
    let attr_uuid = parse_uuid(uuid_str, "attribute")?;

    let props = find_child(node, "Properties").ok_or_else(|| {
        MetadataError::InvalidFormat("RegisterAttribute missing Properties".to_string())
    })?;

    let name = child_text(props, "Name").unwrap_or("").to_string();

    let _span = tracing::debug_span!("parse_register_attr", attr_name = %name).entered();

    let mut attribute = RegisterAttribute::new(attr_uuid, name);

    let type_node = find_child(props, "Type").ok_or_else(|| {
        MetadataError::InvalidFormat("RegisterAttribute missing Type".to_string())
    })?;
    let attr_type = parse_type_xml(type_node)?;
    attribute.set_type_str(format!("{}", attr_type));
    attribute.set_attr_type(attr_type);

    attributes.push(attribute);
    Ok(())
}

/// Extract the schedule information register name from `InformationRegister.<Name>`.
fn parse_schedule_register_ref(raw: &str) -> Option<String> {
    let (prefix, name) = raw.trim().split_once('.')?;
    let name = name.trim();
    (prefix.eq_ignore_ascii_case("InformationRegister") && !name.is_empty())
        .then(|| name.to_string())
}

/// Extract the schedule resource name from `InformationRegister.<Register>.Resource.<Resource>`.
fn parse_schedule_value_ref(raw: &str) -> Option<String> {
    let parts: Vec<&str> = raw.trim().split('.').collect();
    if parts.len() == 4
        && parts[0].eq_ignore_ascii_case("InformationRegister")
        && parts[2].eq_ignore_ascii_case("Resource")
        && !parts[3].trim().is_empty()
    {
        Some(parts[3].trim().to_string())
    } else {
        None
    }
}

/// Strict tri-state boolean parser: recognises `true`/`1` and `false`/`0` (case-insensitive)
/// and yields `None` for empty or malformed text so invalid XML never masquerades as `false`.
fn parse_strict_bool(raw: &str) -> Option<bool> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("true") || trimmed == "1" {
        Some(true)
    } else if trimmed.eq_ignore_ascii_case("false") || trimmed == "0" {
        Some(false)
    } else {
        None
    }
}

/// Concatenates every text child of `node` (rejecting nested elements) before applying
/// [`parse_strict_bool`], so XML comments/PIs splitting malformed text cannot hide trailing junk.
fn node_strict_bool(node: roxmltree::Node<'_, '_>) -> Option<bool> {
    let mut text = String::new();
    for child in node.children() {
        if child.is_element() {
            return None;
        }
        if child.is_text() {
            if let Some(chunk) = child.text() {
                text.push_str(chunk);
            }
        }
    }
    parse_strict_bool(&text)
}

/// A boolean property that only some register kinds carry: absent stays `None`, so a consumer
/// can tell "the XML says no" from "this kind has no such property".
fn optional_bool(props: roxmltree::Node<'_, '_>, tag: &str) -> Option<bool> {
    child_text(props, tag).map(|text| text.trim().eq_ignore_ascii_case("true"))
}

fn parse_periodicity(periodicity: Option<&str>, mdo_type: MdoType) -> Option<RegisterPeriodicity> {
    if mdo_type != MdoType::InformationRegister {
        return None;
    }

    periodicity.and_then(|p| match p {
        "Nonperiodical" => Some(RegisterPeriodicity::Nonperiodical),
        "Second" => Some(RegisterPeriodicity::Second),
        "Day" => Some(RegisterPeriodicity::Day),
        "Month" => Some(RegisterPeriodicity::Month),
        "RecorderPosition" => Some(RegisterPeriodicity::RecorderPosition),
        _ => None,
    })
}

fn parse_register_type(
    register_type: Option<&str>,
    mdo_type: MdoType,
) -> Option<AccumulationRegisterType> {
    if mdo_type != MdoType::AccumulationRegister {
        return None;
    }

    register_type.and_then(|rt| match rt {
        "Balance" => Some(AccumulationRegisterType::Balance),
        "Turnovers" => Some(AccumulationRegisterType::Turnovers),
        "BalanceAndTurnovers" => Some(AccumulationRegisterType::BalanceAndTurnovers),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edt_accounting_register_parses_balance_and_types() {
        let xml = r#"<mdclass:AccountingRegister xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000001">
            <name>Хозрасчетный</name>
            <chartOfAccounts>ChartOfAccounts.Хозрасчетный</chartOfAccounts>
            <correspondence>true</correspondence>
            <periodAdjustmentLength>1</periodAdjustmentLength>
            <dimensions uuid="00000000-0000-0000-0000-000000000002">
                <name>Организация</name>
                <type><types>CatalogRef.Организации</types></type>
                <balance>true</balance>
            </dimensions>
            <dimensions uuid="00000000-0000-0000-0000-000000000003">
                <name>Валюта</name>
                <type><types>CatalogRef.Валюты</types></type>
            </dimensions>
            <resources uuid="00000000-0000-0000-0000-000000000004">
                <name>Сумма</name>
                <type><types>Number</types><numberQualifiers><precision>15</precision><scale>2</scale></numberQualifiers></type>
                <balance>true</balance>
            </resources>
        </mdclass:AccountingRegister>"#;
        let reg = parse_accounting_register_xml(xml).unwrap();
        assert_eq!(reg.period_adjustment_length(), Some(1));
        assert_eq!(reg.dimensions()[0].balance(), Some(true));
        assert_eq!(reg.dimensions()[1].balance(), Some(false));
        assert!(!reg.dimensions()[0].type_str().is_empty());
        assert_eq!(reg.resources()[0].balance(), Some(true));
        assert!(!reg.resources()[0].type_str().is_empty());

        let padded = xml.replace("<balance>true</balance>", "<balance> TRUE </balance>");
        let padded_reg = parse_accounting_register_xml(&padded).unwrap();
        assert_eq!(padded_reg.dimensions()[0].balance(), Some(true));
        assert_eq!(padded_reg.resources()[0].balance(), Some(true));

        // Adopted dimension/resource with Checked omitted <balance> resets base true -> false.
        let parse_ar = |s: &str| {
            parse_accounting_register_xml(&format!(
                r#"<m:AccountingRegister xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="10000000-0000-0000-0000-000000000001"><name>R</name>{s}</m:AccountingRegister>"#
            ))
            .unwrap()
        };
        let mut ar_base = parse_ar(
            "<correspondence>true</correspondence><dimensions><name>D</name><balance>true</balance></dimensions><resources><name>S</name><balance>true</balance></resources>",
        );
        ar_base.apply_extension_overlay(&parse_ar(
            "<objectBelonging>Adopted</objectBelonging><dimensions><name>D</name><objectBelonging>Adopted</objectBelonging><extension><balance>Checked</balance></extension></dimensions><resources><name>S</name><objectBelonging>Adopted</objectBelonging><extension><balance>Checked</balance></extension></resources>",
        ));
        assert_eq!(ar_base.dimensions()[0].balance(), Some(false));
        assert_eq!(ar_base.resources()[0].balance(), Some(false));

        // Partial Adopted dimension preserves base indexing, master, and denyIncompleteValues.
        let parse_acc = |body: &str| {
            parse_accumulation_register_xml(&format!(
                r#"<m:AccumulationRegister xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="10000000-0000-0000-0000-000000000001"><name>R</name>{body}</m:AccumulationRegister>"#
            ))
            .unwrap()
        };
        let mut acc = parse_acc(
            "<dimensions><name>A</name></dimensions><dimensions><name>B</name><indexing>Index</indexing><master>true</master><denyIncompleteValues>true</denyIncompleteValues></dimensions>",
        );
        acc.apply_extension_overlay(&parse_acc(
            "<objectBelonging>Adopted</objectBelonging><dimensions><name>B</name><objectBelonging>Adopted</objectBelonging></dimensions>",
        ));
        assert_eq!(acc.dimensions()[1].indexing(), "Index");
        assert!(acc.dimensions()[1].is_master());
        assert!(acc.dimensions()[1].is_deny_incomplete_values());

        // Unsupported explicit periodicity in Adopted overlay clears base periodicity to None.
        let parse_ir = |body: &str| {
            parse_information_register_xml(&format!(
                r#"<m:InformationRegister xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="10000000-0000-0000-0000-000000000001"><name>IR</name>{body}</m:InformationRegister>"#
            ))
            .unwrap()
        };
        let mut ir =
            parse_ir("<informationRegisterPeriodicity>Day</informationRegisterPeriodicity>");
        ir.apply_extension_overlay(&parse_ir(
            "<objectBelonging>Adopted</objectBelonging><informationRegisterPeriodicity>Year</informationRegisterPeriodicity>",
        ));
        assert_eq!(ir.read_properties().periodicity.as_deref(), Some("Year"));
        assert_eq!(ir.periodicity(), None);

        // Semantic load (`include_read_properties = false`) agrees on unsupported periodicity.
        let parse_ir_sem = |body: &str| {
            parse_register_xml_with_options(
                &format!(
                    r#"<m:InformationRegister xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="10000000-0000-0000-0000-000000000001"><name>IR</name>{body}</m:InformationRegister>"#
                ),
                MdoType::InformationRegister,
                false,
            )
            .unwrap()
        };
        let mut ir_sem =
            parse_ir_sem("<informationRegisterPeriodicity>Day</informationRegisterPeriodicity>");
        ir_sem.apply_extension_overlay(&parse_ir_sem(
            "<objectBelonging>Adopted</objectBelonging><informationRegisterPeriodicity>Year</informationRegisterPeriodicity>",
        ));
        assert_eq!(ir_sem.periodicity(), None);

        // Designer Adopted dimension explicit Master/DenyIncompleteValues override base values.
        let parse_designer = |v: bool, owner: &str| {
            parse_information_register_xml(&format!(
                r#"<MetaDataObject><InformationRegister uuid="10000000-0000-0000-0000-000000000001"><Properties><Name>R</Name><ObjectBelonging>{owner}</ObjectBelonging></Properties><ChildObjects><Dimension uuid="10000000-0000-0000-0000-000000000002"><Properties><Name>D</Name><Master>{v}</Master><DenyIncompleteValues>{v}</DenyIncompleteValues></Properties></Dimension></ChildObjects></InformationRegister></MetaDataObject>"#
            ))
            .unwrap()
        };
        let mut des_base = parse_designer(false, "Own");
        des_base.apply_extension_overlay(&parse_designer(true, "Adopted"));
        assert_eq!(
            (
                des_base.dimensions()[0].is_master(),
                des_base.dimensions()[0].is_deny_incomplete_values()
            ),
            (true, true)
        );
    }

    #[test]
    fn edt_information_register_default_write_mode_matches_in_full_and_semantic_loads() {
        let xml = r#"<mdclass:InformationRegister xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000010">
            <name>КурсыВалют</name>
            <dimensions uuid="00000000-0000-0000-0000-000000000011">
                <name>Валюта</name>
                <type><types>CatalogRef.Валюты</types></type>
            </dimensions>
        </mdclass:InformationRegister>"#;
        let full = parse_information_register_xml(xml).unwrap();
        let semantic =
            parse_register_xml_with_options(xml, MdoType::InformationRegister, false).unwrap();
        assert_eq!(full.recorder_subordination(), Some(false));
        assert_eq!(semantic.recorder_subordination(), Some(false));
        assert_eq!(full.periodicity(), Some(RegisterPeriodicity::Nonperiodical));
        assert_eq!(full.dimensions()[0].indexing(), "DontIndex");

        // Adopted EDT overlay with Checked periodicity & writeMode (omitted EMF defaults)
        // resets base Day/RecorderSubordinate to Nonperiodical/Independent + clears virtual tables
        // and standard attrs, while an inactive typeExtension preserves inherited member types.
        let parse_ir = |body: &str| {
            parse_information_register_xml(&format!(
                r#"<m:InformationRegister xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="10000000-0000-0000-0000-000000000001"><name>R</name>{body}</m:InformationRegister>"#
            ))
            .unwrap()
        };
        let mut base = parse_ir(
            r#"<informationRegisterPeriodicity>Day</informationRegisterPeriodicity>
               <writeMode>RecorderSubordinate</writeMode>
               <dimensions uuid="10000000-0000-0000-0000-000000000002"><name>D</name><type><types>Boolean</types></type></dimensions>
               <resources uuid="10000000-0000-0000-0000-000000000003"><name>V</name><type><types>String</types></type></resources>
               <attributes uuid="10000000-0000-0000-0000-000000000004"><name>A</name><type><types>Date</types></type></attributes>"#,
        );
        let overlay = parse_ir(
            r#"<objectBelonging>Adopted</objectBelonging>
               <extension>
                 <informationRegisterPeriodicity>Checked</informationRegisterPeriodicity>
                 <writeMode>Checked</writeMode>
               </extension>
               <dimensions uuid="10000000-0000-0000-0000-000000000002"><name>D</name><extension><typeExtension><types><state>None</state><type>String</type></types></typeExtension></extension></dimensions>
               <resources uuid="10000000-0000-0000-0000-000000000003"><name>V</name><extension><typeExtension><types><state>None</state><type>Boolean</type></types></typeExtension></extension></resources>
               <attributes uuid="10000000-0000-0000-0000-000000000004"><name>A</name><extension><typeExtension><types><state>None</state><type>Boolean</type></types></typeExtension></extension></attributes>"#,
        );
        base.apply_extension_overlay(&overlay);
        assert_eq!(base.periodicity(), Some(RegisterPeriodicity::Nonperiodical));
        assert_eq!(base.recorder_subordination(), Some(false));
        assert!(!base.is_recorder_subordinate());
        assert!(base.virtual_tables().is_empty());
        assert!(!base
            .attributes()
            .iter()
            .any(|a| a.name() == "Период" || a.name() == "Регистратор"));
        assert_eq!(base.dimensions()[0].attr_type(), Some(&crate::AttributeType::Boolean));
        assert_eq!(
            base.resources()[0].attr_type(),
            Some(&crate::AttributeType::String { length: None })
        );
        assert_eq!(base.attributes()[0].attr_type(), Some(&crate::AttributeType::Date));

        // Foreign-namespace element never overrides active EDT periodicity in semantic model.
        let ns_reg = parse_ir(
            r#"<objectBelonging>Adopted</objectBelonging>
               <extension><informationRegisterPeriodicity>Checked</informationRegisterPeriodicity></extension>
               <v:informationRegisterPeriodicity xmlns:v="urn:vendor">Day</v:informationRegisterPeriodicity>"#,
        );
        assert_eq!(ns_reg.read_properties().periodicity.as_deref(), Some("Nonperiodical"));
        assert_eq!(ns_reg.periodicity(), Some(RegisterPeriodicity::Nonperiodical));

        // Changing only writeMode preserves `Период` for periodicities outside RegisterPeriodicity (Year).
        let mut year_reg = parse_ir(
            "<informationRegisterPeriodicity>Year</informationRegisterPeriodicity><writeMode>RecorderSubordinate</writeMode>",
        );
        assert!(year_reg.attributes().iter().any(|a| a.name() == "Период"));
        year_reg.apply_extension_overlay(&parse_ir(
            "<objectBelonging>Adopted</objectBelonging><extension><writeMode>Checked</writeMode></extension>",
        ));
        assert!(year_reg.attributes().iter().any(|a| a.name() == "Период"));
        assert!(!year_reg.attributes().iter().any(|a| a.name() == "Регистратор"));
    }

    #[test]
    fn edt_omitted_period_adjustment_length_is_zero_unless_left_to_the_base() {
        let length = |properties: &str| {
            let xml = format!(
                r#"<mdclass:AccountingRegister xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000001">
            <name>Хозрасчетный</name>
            {properties}
        </mdclass:AccountingRegister>"#
            );
            parse_accounting_register_xml(&xml).unwrap().period_adjustment_length()
        };

        assert_eq!(length("<periodAdjustmentLength>1</periodAdjustmentLength>"), Some(1));
        assert_eq!(length(""), Some(0));
        assert_eq!(length("<objectBelonging>Adopted</objectBelonging>"), None);
        assert_eq!(
            length(
                "<objectBelonging>Adopted</objectBelonging><extension><periodAdjustmentLength>Checked</periodAdjustmentLength></extension>"
            ),
            Some(0)
        );

        let non_accounting = r#"<mdclass:AccumulationRegister xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000002">
            <name>Остатки</name>
            <periodAdjustmentLength>1</periodAdjustmentLength>
        </mdclass:AccumulationRegister>"#;
        assert_eq!(
            parse_accumulation_register_xml(non_accounting).unwrap().period_adjustment_length(),
            None
        );
    }

    #[test]
    fn edt_all_four_register_kinds_match_designer_semantics() {
        let info_edt = r#"<mdclass:InformationRegister xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000021">
            <name>Цены</name>
            <informationRegisterPeriodicity>Day</informationRegisterPeriodicity>
            <writeMode>RecorderSubordinate</writeMode>
            <enableTotalsSliceLast>true</enableTotalsSliceLast>
            <dimensions uuid="00000000-0000-0000-0000-000000000022">
                <name>Номенклатура</name>
                <type><types>CatalogRef.Номенклатура</types></type>
                <indexing>Index</indexing>
            </dimensions>
            <resources uuid="00000000-0000-0000-0000-000000000023">
                <name>Цена</name>
                <type><types>Number</types><numberQualifiers><precision>15</precision><scale>2</scale></numberQualifiers></type>
            </resources>
        </mdclass:InformationRegister>"#;
        let info = parse_information_register_xml(info_edt).unwrap();
        assert_eq!(info.periodicity(), Some(RegisterPeriodicity::Day));
        assert!(info.is_recorder_subordinate());
        assert!(info.enable_totals_slice_last());
        assert!(!info.enable_totals_slice_first());
        assert_eq!(info.dimensions()[0].indexing(), "Index");
        assert!(info.attributes().iter().any(|a| a.name() == "Период"));
        assert!(info.attributes().iter().any(|a| a.name() == "Регистратор"));

        let accum_edt = r#"<mdclass:AccumulationRegister xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000024">
            <name>Остатки</name>
            <dimensions uuid="00000000-0000-0000-0000-000000000025"><name>Склад</name><type><types>CatalogRef.Склады</types></type></dimensions>
            <resources uuid="00000000-0000-0000-0000-000000000026"><name>Количество</name><type><types>Number</types><numberQualifiers><precision>10</precision></numberQualifiers></type></resources>
        </mdclass:AccumulationRegister>"#;
        let accum = parse_accumulation_register_xml(accum_edt).unwrap();
        assert_eq!(accum.register_type(), Some(AccumulationRegisterType::Balance));
        assert!(accum.attributes().iter().any(|a| a.name() == "Регистратор"));

        let calc_edt = r#"<mdclass:CalculationRegister xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000027">
            <name>Начисления</name>
            <actionPeriod>true</actionPeriod>
            <schedule>InformationRegister.ГрафикиРаботы</schedule>
            <scheduleValue>InformationRegister.ГрафикиРаботы.Resource.Часы</scheduleValue>
            <dimensions uuid="00000000-0000-0000-0000-000000000028"><name>Сотрудник</name><type><types>CatalogRef.Сотрудники</types></type></dimensions>
            <resources uuid="00000000-0000-0000-0000-000000000029"><name>Результат</name><type><types>Number</types><numberQualifiers><precision>15</precision><scale>2</scale></numberQualifiers></type></resources>
        </mdclass:CalculationRegister>"#;
        let calc = parse_calculation_register_xml(calc_edt).unwrap();
        assert_eq!(calc.mdo_type(), MdoType::CalculationRegister);
        assert_eq!(calc.dimensions().len(), 1);
        assert_eq!(calc.resources().len(), 1);
        assert_eq!(calc.schedule(), Some("ГрафикиРаботы"));
        assert_eq!(calc.schedule_value(), Some("Часы"));
        assert_eq!(calc.action_period(), Some(true));
        let without =
            parse_calculation_register_xml(&calc_edt.replace("actionPeriod>", "comment>")).unwrap();
        assert_eq!(without.action_period(), Some(false));
        assert_eq!(accum.action_period(), None);

        let calc_designer = r#"<?xml version="1.0" encoding="UTF-8"?>
        <MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses">
            <CalculationRegister uuid="00000000-0000-0000-0000-00000000002a">
                <Properties>
                    <Name>Начисления</Name>
                    <ActionPeriod>true</ActionPeriod>
                    <Schedule>InformationRegister.ГрафикиРаботы</Schedule>
                    <ScheduleValue>InformationRegister.ГрафикиРаботы.Resource.Часы</ScheduleValue>
                </Properties>
                <ChildObjects/>
            </CalculationRegister>
        </MetaDataObject>"#;
        let calc_d = parse_calculation_register_xml(calc_designer).unwrap();
        assert_eq!(calc_d.schedule(), Some("ГрафикиРаботы"));
        assert_eq!(calc_d.schedule_value(), Some("Часы"));
        assert_eq!(calc_d.action_period(), Some(true));
        assert_eq!(
            parse_calculation_register_xml(
                &calc_designer.replace(">true</ActionPeriod>", ">1</ActionPeriod>")
            )
            .unwrap()
            .action_period(),
            Some(true)
        );
        assert_eq!(
            parse_calculation_register_xml(
                &calc_designer.replace(">true</ActionPeriod>", ">0</ActionPeriod>")
            )
            .unwrap()
            .action_period(),
            Some(false)
        );
        assert_eq!(
            parse_calculation_register_xml(
                &calc_designer.replace(">true</ActionPeriod>", ">maybe</ActionPeriod>")
            )
            .unwrap()
            .action_period(),
            None
        );
        let foreign_ns = r#"<?xml version="1.0" encoding="UTF-8"?>
        <MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:x="urn:foreign">
            <CalculationRegister uuid="00000000-0000-0000-0000-00000000002a">
                <Properties>
                    <Name>Начисления</Name>
                    <x:ActionPeriod>true</x:ActionPeriod>
                </Properties>
            </CalculationRegister>
        </MetaDataObject>"#;
        assert_eq!(parse_calculation_register_xml(foreign_ns).unwrap().action_period(), None);

        let mut adopted_base = parse_calculation_register_xml(calc_designer).unwrap();
        let adopted_overlay = parse_calculation_register_xml(
            &calc_designer.replace("<ActionPeriod>true</ActionPeriod>", ""),
        )
        .unwrap();
        assert_eq!(adopted_overlay.action_period(), None);
        adopted_base.apply_extension_overlay(&adopted_overlay);
        assert_eq!(adopted_base.action_period(), Some(true));
    }

    #[test]
    fn designer_enable_totals_splitting_parses_strictly_and_respects_namespace() {
        let accum = |extra: &str| {
            let xml = format!(
                r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v="http://example.com/foreign">
                    <AccumulationRegister uuid="00000000-0000-0000-0000-000000000031">
                        <Properties>
                            <Name>Партии</Name>
                            <RegisterType>Balance</RegisterType>
                            {extra}
                        </Properties>
                        <ChildObjects/>
                    </AccumulationRegister>
                </MetaDataObject>"#
            );
            parse_accumulation_register_xml(&xml).unwrap().enable_totals_splitting()
        };

        assert_eq!(accum("<EnableTotalsSplitting>true</EnableTotalsSplitting>"), Some(true));
        assert_eq!(accum("<EnableTotalsSplitting>1</EnableTotalsSplitting>"), Some(true));
        assert_eq!(accum("<EnableTotalsSplitting>false</EnableTotalsSplitting>"), Some(false));
        assert_eq!(accum("<EnableTotalsSplitting>0</EnableTotalsSplitting>"), Some(false));
        assert_eq!(accum(""), None);
        assert_eq!(accum("<EnableTotalsSplitting/>"), None);
        assert_eq!(accum("<EnableTotalsSplitting>invalid</EnableTotalsSplitting>"), None);
        assert_eq!(accum("<EnableTotalsSplitting>false<!--x-->oops</EnableTotalsSplitting>"), None);
        assert_eq!(
            accum("<EnableTotalsSplitting>false<!--x--></EnableTotalsSplitting>"),
            Some(false)
        );
        assert_eq!(accum("<EnableTotalsSplitting>false<sub/></EnableTotalsSplitting>"), None);
        assert_eq!(accum("<v:EnableTotalsSplitting>false</v:EnableTotalsSplitting>"), None);

        let accounting = r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses">
            <AccountingRegister uuid="00000000-0000-0000-0000-000000000032">
                <Properties>
                    <Name>Хозрасчетный</Name>
                    <EnableTotalsSplitting>false</EnableTotalsSplitting>
                </Properties>
                <ChildObjects/>
            </AccountingRegister>
        </MetaDataObject>"#;
        assert_eq!(
            parse_accounting_register_xml(accounting).unwrap().enable_totals_splitting(),
            Some(false)
        );

        let info = r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses">
            <InformationRegister uuid="00000000-0000-0000-0000-000000000033">
                <Properties>
                    <Name>Цены</Name>
                    <EnableTotalsSplitting>false</EnableTotalsSplitting>
                </Properties>
                <ChildObjects/>
            </InformationRegister>
        </MetaDataObject>"#;
        assert_eq!(parse_information_register_xml(info).unwrap().enable_totals_splitting(), None);

        let calc = r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses">
            <CalculationRegister uuid="00000000-0000-0000-0000-000000000034">
                <Properties>
                    <Name>Начисления</Name>
                    <EnableTotalsSplitting>false</EnableTotalsSplitting>
                </Properties>
                <ChildObjects/>
            </CalculationRegister>
        </MetaDataObject>"#;
        assert_eq!(parse_calculation_register_xml(calc).unwrap().enable_totals_splitting(), None);
    }

    #[test]
    fn edt_enable_totals_splitting_defaults_when_omitted_and_respects_adopted_overlay() {
        let parse_accum = |extra: &str| {
            let xml = format!(
                r#"<mdclass:AccumulationRegister xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000041">
                    <name>Партии</name>
                    {extra}
                </mdclass:AccumulationRegister>"#
            );
            parse_accumulation_register_xml(&xml).unwrap()
        };

        assert_eq!(
            parse_accum("<enableTotalsSplitting>true</enableTotalsSplitting>")
                .enable_totals_splitting(),
            Some(true)
        );
        assert_eq!(
            parse_accum("<enableTotalsSplitting>false</enableTotalsSplitting>")
                .enable_totals_splitting(),
            Some(false)
        );
        assert_eq!(parse_accum("").enable_totals_splitting(), Some(false));
        assert_eq!(parse_accum("<enableTotalsSplitting/>").enable_totals_splitting(), None);
        assert_eq!(
            parse_accum("<enableTotalsSplitting>bogus</enableTotalsSplitting>")
                .enable_totals_splitting(),
            None
        );
        assert_eq!(
            parse_accum("<enableTotalsSplitting>false<!--x-->oops</enableTotalsSplitting>")
                .enable_totals_splitting(),
            None
        );
        assert_eq!(
            parse_accum("<enableTotalsSplitting>false<!--x--></enableTotalsSplitting>")
                .enable_totals_splitting(),
            Some(false)
        );
        assert_eq!(
            parse_accum("<objectBelonging>Adopted</objectBelonging>").enable_totals_splitting(),
            None
        );
        assert_eq!(
            parse_accum(
                "<objectBelonging>Adopted</objectBelonging><extension><enableTotalsSplitting>Checked</enableTotalsSplitting></extension>"
            )
            .enable_totals_splitting(),
            Some(false)
        );

        let mut base = parse_accum("<enableTotalsSplitting>true</enableTotalsSplitting>");
        let adopted_unchanged = parse_accum("<objectBelonging>Adopted</objectBelonging>");
        base.apply_extension_overlay(&adopted_unchanged);
        assert_eq!(base.enable_totals_splitting(), Some(true));

        let adopted_disables = parse_accum(
            "<objectBelonging>Adopted</objectBelonging><extension><enableTotalsSplitting>Checked</enableTotalsSplitting></extension>",
        );
        base.apply_extension_overlay(&adopted_disables);
        assert_eq!(base.enable_totals_splitting(), Some(false));

        let accounting_edt = r#"<mdclass:AccountingRegister xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000042">
            <name>Хозрасчетный</name>
        </mdclass:AccountingRegister>"#;
        assert_eq!(
            parse_accounting_register_xml(accounting_edt).unwrap().enable_totals_splitting(),
            Some(false)
        );
    }
}
