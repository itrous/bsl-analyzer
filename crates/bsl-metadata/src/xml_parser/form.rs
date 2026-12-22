use crate::enums::FormType;
use crate::error::{MetadataError, Result};
use crate::form::{
    Form, FormAdditionalColumns, FormAttribute, FormAttributeColumn, FormElement, FormElementKind,
    FormEventHandler, OrdinaryDialogRejection,
};
use crate::metadata_object::AttributeType;

use super::form_sidecar::{read_ordinary_form_sidecar, SidecarRejection};
use super::helpers::parse_uuid;
use super::type_parser::parse_type_xml;

pub fn parse_form_xml(xml: &str) -> Result<Form> {
    let _span = tracing::debug_span!("parse_form_xml").entered();

    let doc = roxmltree::Document::parse(xml)
        .map_err(|e| MetadataError::InvalidFormat(format!("Invalid form XML: {}", e)))?;

    let root = doc.root_element();

    let form_node = if root.tag_name().name() == "Form" {
        root
    } else {
        root.children()
            .find(|n| n.is_element() && n.tag_name().name() == "Form")
            .ok_or_else(|| MetadataError::InvalidFormat("No <Form> element found".to_string()))?
    };

    let uuid_str = form_node.attribute("uuid").unwrap_or("");
    let uuid = if uuid_str.is_empty() { uuid::Uuid::nil() } else { parse_uuid(uuid_str, "form")? };

    let name = form_node
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "Properties")
        .and_then(|props| {
            props.children().find(|n| n.is_element() && n.tag_name().name() == "Name")
        })
        .and_then(|n| n.text())
        .unwrap_or("")
        .to_string();

    let form_type_str = form_node
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "FormType")
        .and_then(|n| n.text())
        .unwrap_or("");
    let form_type = if form_type_str.is_empty() {
        FormType::Managed
    } else {
        FormType::from_name(form_type_str)
    };

    let mut elements = Vec::new();
    collect_attached_items(form_node, &mut elements, None);
    collect_nested_containers(form_node, &mut elements, None);

    let event_handlers = collect_all_events(form_node);

    let command_handlers: Vec<String> = form_node
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "Commands")
        .map(|commands| {
            commands
                .children()
                .filter(|n| n.is_element() && n.tag_name().name() == "Command")
                .filter_map(|cmd| {
                    cmd.children()
                        .find(|n| n.is_element() && n.tag_name().name() == "Action")
                        .and_then(|n| n.text())
                        .filter(|t| !t.trim().is_empty())
                        .map(|t| t.trim().to_string())
                })
                .collect()
        })
        .unwrap_or_default();

    let attributes: Vec<FormAttribute> = form_node
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "Attributes")
        .map(|attrs| {
            attrs
                .children()
                .filter(|n| n.is_element() && n.tag_name().name() == "Attribute")
                .filter_map(parse_form_attribute)
                .collect()
        })
        .unwrap_or_default();

    let mut form =
        Form::with_handlers(name, form_type, uuid, elements, event_handlers, command_handlers);
    form.attributes = attributes;
    form.has_base_form =
        form_node.children().any(|n| n.is_element() && n.tag_name().name() == "BaseForm");

    tracing::debug!(
        form_name = %form.name(),
        form_type = ?form.form_type(),
        uuid = %form.uuid(),
        elements_count = form.elements().len(),
        event_handlers_count = form.event_handlers().len(),
        command_handlers_count = form.command_handlers().len(),
        attributes_count = form.attributes().len(),
        "parsed form"
    );

    Ok(form)
}

fn parse_form_attribute(node: roxmltree::Node<'_, '_>) -> Option<FormAttribute> {
    let name = node.attribute("name").filter(|s| !s.is_empty())?.to_string();

    let attr_type = node
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "Type")
        .and_then(|t| parse_type_xml(t).ok())
        .unwrap_or(AttributeType::Unknown);

    let is_main = node
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "MainAttribute")
        .and_then(|n| n.text())
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("true"));

    let columns_node = node.children().find(|n| n.is_element() && n.tag_name().name() == "Columns");

    let columns = columns_node
        .map(|cols| {
            cols.children()
                .filter(|n| n.is_element() && n.tag_name().name() == "Column")
                .filter_map(parse_form_attribute_column)
                .collect()
        })
        .unwrap_or_default();

    // `<AdditionalColumns table="Объект.Товары">` sits beside the attribute's own
    // columns and extends a table reached through the attribute, not the attribute.
    let additional_columns = columns_node
        .map(|cols| {
            cols.children()
                .filter(|n| n.is_element() && n.tag_name().name() == "AdditionalColumns")
                .filter_map(parse_form_additional_columns)
                .collect()
        })
        .unwrap_or_default();

    Some(FormAttribute { name, attr_type, is_main, columns, additional_columns })
}

fn parse_form_additional_columns(node: roxmltree::Node<'_, '_>) -> Option<FormAdditionalColumns> {
    let table = node.attribute("table").filter(|s| !s.is_empty())?.to_string();
    let columns = node
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "Column")
        .filter_map(parse_form_attribute_column)
        .collect();
    Some(FormAdditionalColumns { table, columns })
}

fn parse_form_attribute_column(node: roxmltree::Node<'_, '_>) -> Option<FormAttributeColumn> {
    let name = node.attribute("name").filter(|s| !s.is_empty())?.to_string();
    let attr_type = node
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "Type")
        .and_then(|t| parse_type_xml(t).ok())
        .unwrap_or(AttributeType::Unknown);
    Some(FormAttributeColumn { name, attr_type })
}

fn collect_all_events(node: roxmltree::Node<'_, '_>) -> Vec<FormEventHandler> {
    let mut handlers = Vec::new();
    collect_events_recursive(node, &mut handlers);
    handlers
}

fn collect_events_recursive(node: roxmltree::Node<'_, '_>, handlers: &mut Vec<FormEventHandler>) {
    for child in node.children().filter(|n| n.is_element()) {
        if child.tag_name().name() == "Event" {
            if let Some(text) = child.text() {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    let event_type = child.attribute("name").unwrap_or("").to_string();
                    handlers
                        .push(FormEventHandler { event_type, handler_name: trimmed.to_string() });
                }
            }
        } else {
            collect_events_recursive(child, handlers);
        }
    }
}

fn tag_to_kind(tag: &str) -> FormElementKind {
    match tag {
        "Table" => FormElementKind::Table,
        "UsualGroup" => FormElementKind::UsualGroup,
        "Pages" => FormElementKind::Pages,
        "Page" => FormElementKind::Page,
        "CommandBar" => FormElementKind::CommandBar,
        "ButtonGroup" => FormElementKind::ButtonGroup,
        // A submenu and a column group are `ГруппаФормы` at run time (kinds
        // `ВидГруппыФормы.Подменю` / `.ГруппаКолонок`) and serve as parents.
        "Popup" | "ColumnGroup" => FormElementKind::Group,
        "InputField"
        | "LabelField"
        | "CheckBoxField"
        | "RadioButtonField"
        | "HTMLField"
        | "HTMLDocumentField"
        | "PictureField"
        | "SpreadSheetDocumentField"
        | "SpreadsheetDocumentField"
        | "TextField"
        | "TextDocumentField"
        | "FormattedDocumentField"
        | "PDFDocumentField"
        | "RepresentableDocumentField"
        | "ChartField"
        | "GanttChartField"
        | "DendrogramField"
        | "PlannerField"
        | "PeriodField"
        | "GraphicalSchemaField"
        | "GeographicalSchemaField"
        | "ProgressBarField"
        | "TrackBarField"
        | "CalendarField"
        | "TabField"
        | "Switch" => FormElementKind::Field,
        "Button" => FormElementKind::Button,
        // The dump spells a decoration by its kind, never as a bare `Decoration`.
        "Decoration" | "LabelDecoration" | "PictureDecoration" => FormElementKind::Decoration,
        // Companion tags are form items, but not all of them are additions. The
        // platform types of the same objects (the `КонтекстноеМеню` /
        // `РасширеннаяПодсказка` / `КоманднаяПанель` properties) are ГруппаФормы,
        // ДекорацияФормы and a command-bar group. Only the search additions are
        // ДополнениеЭлементаФормы.
        "ContextMenu" => FormElementKind::Group,
        "ExtendedTooltip" => FormElementKind::Decoration,
        "AutoCommandBar" | "RowActionsPanel" | "SelectedItemsActionsPanel" => {
            FormElementKind::CommandBar
        }
        "SearchStringAddition" | "ViewStatusAddition" | "SearchControlAddition" => {
            FormElementKind::Addition
        }
        _ => FormElementKind::Other,
    }
}

/// The tags an item carries beside its own `<ChildItems>`, as the dump writes them:
/// `<ExtendedTooltip>`, `<ContextMenu>` and the auto command bar sit next to the item
/// they belong to, and the form's own bar next to `<ChildItems>`. They are named form
/// items like any other (`Элементы.СписокКонтекстноеМеню`), so a walk that only
/// descends into `<ChildItems>` loses them — and with them every item they hold.
const ATTACHED_ITEM_TAGS: &[&str] = &[
    "AutoCommandBar",
    "ContextMenu",
    "ExtendedTooltip",
    "SearchStringAddition",
    "ViewStatusAddition",
    "SearchControlAddition",
    "RowActionsPanel",
    "SelectedItemsActionsPanel",
];

fn collect_attached_items(
    owner: roxmltree::Node<'_, '_>,
    elements: &mut Vec<FormElement>,
    parent_id: Option<u32>,
) {
    for node in owner
        .children()
        .filter(|n| n.is_element() && ATTACHED_ITEM_TAGS.contains(&n.tag_name().name()))
    {
        push_item(node, elements, parent_id);
    }
}

/// Form item ids are unsigned. The one exception is the form's own auto command
/// bar, which the dump writes as `id="-1"` and which is kept as that bit pattern
/// so its children can point at it. That bit pattern is `u32::MAX`, so a positive
/// id of the same value is not an id either: accepting both would make two
/// elements one parent. Any other value that does not fit in `u32` is not an id:
/// truncating it would reuse another element's id and attach children to the
/// wrong parent.
fn parse_form_item_id(raw: &str) -> Option<u32> {
    if let Ok(id) = raw.parse::<u32>() {
        return (id != u32::MAX).then_some(id);
    }
    (raw.parse::<i64>().ok() == Some(-1)).then_some(u32::MAX)
}

/// Records `node` as a form item and descends into everything it holds: its attached
/// items and its `<ChildItems>`. An item without a name or an id is not addressable and
/// is skipped, children and all.
fn push_item(
    node: roxmltree::Node<'_, '_>,
    elements: &mut Vec<FormElement>,
    parent_id: Option<u32>,
) {
    let name = match node.attribute("name") {
        Some(n) if !n.is_empty() => n.to_string(),
        _ => return,
    };
    let id = match node.attribute("id").and_then(parse_form_item_id) {
        Some(id) => id,
        None => return,
    };
    let data_path = node
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "DataPath")
        .and_then(|n| n.text())
        .map(|t| t.to_string());

    let kind = tag_to_kind(node.tag_name().name());
    elements.push(FormElement::with_kind(name, id, data_path, kind, parent_id));

    collect_attached_items(node, elements, Some(id));
    collect_nested_containers(node, elements, Some(id));
}

fn collect_nested_containers(
    owner: roxmltree::Node<'_, '_>,
    elements: &mut Vec<FormElement>,
    parent_id: Option<u32>,
) {
    for container in owner.children().filter(|n| {
        n.is_element() && matches!(n.tag_name().name(), "ChildItems" | "PredefinedChildItems")
    }) {
        collect_child_items(container, elements, parent_id);
    }
}

fn collect_child_items(
    child_items: roxmltree::Node<'_, '_>,
    elements: &mut Vec<FormElement>,
    parent_id: Option<u32>,
) {
    for node in child_items.children().filter(|n| n.is_element()) {
        push_item(node, elements, parent_id);
    }
}

pub fn parse_form_from_bsl_path(bsl_path: &std::path::Path) -> Result<Form> {
    let normalized = bsl_path.to_string_lossy().replace('\\', "/");
    if matches!(
        crate::module_path::parse_form_module_path(&normalized),
        Some(
            crate::module_path::FormModulePath::Common { is_edt: true, .. }
                | crate::module_path::FormModulePath::Object { is_edt: true, .. }
        )
    ) {
        return Err(crate::error::MetadataError::InvalidFormat(format!(
            "EDT form dialog parser not yet implemented for {}",
            bsl_path.display()
        )));
    }

    let mut forms_dir = bsl_path.to_path_buf();

    for _ in 0..4 {
        if !forms_dir.pop() {
            return Err(crate::error::MetadataError::InvalidFormat(format!(
                "Invalid form module path: {}",
                bsl_path.display()
            )));
        }
    }

    let form_name = bsl_path
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            crate::error::MetadataError::InvalidFormat(format!(
                "Cannot extract form name from: {}",
                bsl_path.display()
            ))
        })?;

    let ext_form_xml_path = bsl_path
        .parent()
        .and_then(|p| p.parent())
        .map(|p| {
            bsl_conventions::find_child_ci(
                p,
                bsl_conventions::ConventionalName::FormXml.canonical(),
            )
            .unwrap_or_else(|| p.join(bsl_conventions::ConventionalName::FormXml.canonical()))
        })
        .ok_or_else(|| {
            crate::error::MetadataError::InvalidFormat(format!(
                "Cannot build Ext/Form.xml path from: {}",
                bsl_path.display()
            ))
        })?;

    let metadata_xml_path = bsl_conventions::find_child_stem_exact(
        &forms_dir,
        form_name,
        bsl_conventions::XML_EXTENSION,
    )
    .unwrap_or_else(|| forms_dir.join(format!("{}.xml", form_name)));

    let metadata_xml = stdx::read_gate::read_to_string(&metadata_xml_path);
    let descriptor_absent =
        matches!(&metadata_xml, Err(error) if error.kind() == std::io::ErrorKind::NotFound);
    let metadata = metadata_xml.ok().and_then(|xml| parse_form_metadata_xml(&xml).ok());

    let descriptor_ordinary = metadata.as_ref().is_some_and(|m| m.form_type == FormType::Ordinary);
    let mut form = match stdx::read_gate::read_to_string(&ext_form_xml_path) {
        Ok(ext_form_xml) if !descriptor_ordinary => parse_form_xml(&ext_form_xml)?,
        // An ORDINARY descriptor wins over a leftover managed `Ext/Form.xml`:
        // the ordinary form keeps its dialog in the binary
        // `Ext/Form.bin`. A tool that reads it may describe the dialog in
        // `Ext/Form/Form.json` next to the module; without a usable one the form's
        // own descriptor still says `<FormType>Ordinary`, which is enough to stop
        // analyzing the module as a managed one.
        xml_read => {
            let may_be_ordinary = descriptor_absent || descriptor_ordinary;
            let mut rejection_reason: Option<OrdinaryDialogRejection> = None;
            let sidecar_path = bsl_path.parent().filter(|_| may_be_ordinary).and_then(|dir| {
                bsl_conventions::find_child_ci(
                    dir,
                    bsl_conventions::ConventionalName::FormJson.canonical(),
                )
            });
            let sidecar = sidecar_path.and_then(|sidecar_path| {
                match read_ordinary_form_sidecar(&sidecar_path, form_name) {
                    Ok(form) => Some(form),
                    Err(rejection) => {
                        tracing::warn!(
                            path = %sidecar_path.display(),
                            %rejection,
                            "ordinary form sidecar ignored"
                        );
                        rejection_reason = Some(match rejection {
                            SidecarRejection::Unreadable(_) => OrdinaryDialogRejection::Unreadable,
                            SidecarRejection::Malformed(_) => OrdinaryDialogRejection::Malformed,
                            SidecarRejection::InvalidSchema(_) => {
                                OrdinaryDialogRejection::InvalidSchema
                            }
                            SidecarRejection::Stale => OrdinaryDialogRejection::Stale,
                            SidecarRejection::Fingerprint(_) => {
                                OrdinaryDialogRejection::Fingerprint
                            }
                        });
                        None
                    }
                }
            });
            match sidecar {
                Some(form) => form,
                None if descriptor_ordinary => {
                    let mut form = Form::ordinary_without_dialog(form_name);
                    form.ordinary_dialog_rejection = rejection_reason;
                    form
                }
                None => {
                    return Err(crate::error::MetadataError::InvalidFormat(format!(
                        "Cannot read form XML at {}: {}",
                        ext_form_xml_path.display(),
                        xml_read.err().map_or_else(
                            || "ordinary dialog unavailable".to_string(),
                            |error| error.to_string(),
                        )
                    )));
                }
            }
        }
    };

    if let Some(metadata) = metadata {
        form.name = metadata.name;
        form.form_type = metadata.form_type;
        form.uuid = metadata.uuid;
    }

    Ok(form)
}

struct FormMetadataInfo {
    name: String,
    form_type: FormType,
    uuid: uuid::Uuid,
}

fn parse_form_metadata_xml(xml: &str) -> Result<FormMetadataInfo> {
    let doc = roxmltree::Document::parse(xml)
        .map_err(|e| MetadataError::InvalidFormat(format!("Invalid form metadata XML: {}", e)))?;

    let root = doc.root_element();

    let form_node = if matches!(root.tag_name().name(), "Form" | "CommonForm") {
        root
    } else {
        root.children()
            .find(|n| n.is_element() && matches!(n.tag_name().name(), "Form" | "CommonForm"))
            .ok_or_else(|| {
                MetadataError::InvalidFormat(
                    "No <Form> or <CommonForm> element in MetaDataObject".to_string(),
                )
            })?
    };

    let uuid_str = form_node.attribute("uuid").unwrap_or("");
    let uuid = if uuid_str.is_empty() { uuid::Uuid::nil() } else { parse_uuid(uuid_str, "form")? };

    let properties =
        form_node.children().find(|n| n.is_element() && n.tag_name().name() == "Properties");

    let form_type_str = properties
        .and_then(|props| {
            props.children().find(|n| n.is_element() && n.tag_name().name() == "FormType")
        })
        .or_else(|| {
            form_node.children().find(|n| n.is_element() && n.tag_name().name() == "FormType")
        })
        .and_then(|n| n.text())
        .unwrap_or("");
    let form_type = if form_type_str.is_empty() {
        FormType::Managed
    } else {
        FormType::from_name(form_type_str)
    };

    let name = properties
        .and_then(|props| {
            props.children().find(|n| n.is_element() && n.tag_name().name() == "Name")
        })
        .and_then(|n| n.text())
        .unwrap_or("")
        .to_string();

    Ok(FormMetadataInfo { name, form_type, uuid })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_managed_form() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<FormRoot xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Form uuid="12345678-1234-1234-1234-123456789012">
        <Properties>
            <Name>ФормаЭлемента</Name>
        </Properties>
        <FormType>Managed</FormType>
    </Form>
</FormRoot>"#;

        let form = parse_form_xml(xml).unwrap();
        assert_eq!(form.name(), "ФормаЭлемента");
        assert_eq!(form.form_type(), FormType::Managed);
        assert!(form.is_managed());
    }

    #[test]
    fn test_parse_ordinary_form() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<FormRoot xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Form uuid="12345678-1234-1234-1234-123456789012">
        <Properties>
            <Name>ОбычнаяФорма</Name>
        </Properties>
        <FormType>Ordinary</FormType>
    </Form>
</FormRoot>"#;

        let form = parse_form_xml(xml).unwrap();
        assert_eq!(form.name(), "ОбычнаяФорма");
        assert_eq!(form.form_type(), FormType::Ordinary);
        assert!(form.is_ordinary());
    }

    #[test]
    fn test_parse_form_default_type() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<FormRoot xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Form uuid="12345678-1234-1234-1234-123456789012">
        <Properties>
            <Name>БезТипа</Name>
        </Properties>
    </Form>
</FormRoot>"#;

        let form = parse_form_xml(xml).unwrap();
        assert_eq!(form.form_type(), FormType::Managed);
    }

    #[test]
    fn test_parse_form_with_child_items() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.10">
    <ChildItems>
        <InputField name="Код" id="1">
            <DataPath>Объект.Code</DataPath>
        </InputField>
        <InputField name="Наименование" id="2">
            <DataPath>Объект.Description</DataPath>
        </InputField>
        <InputField name="НесуществующийРеквизит" id="3">
            <DataPath>~Объект.НесуществующийРеквизит</DataPath>
        </InputField>
    </ChildItems>
</Form>"#;

        let form = parse_form_xml(xml).unwrap();
        assert_eq!(form.elements().len(), 3);

        let wrong: Vec<_> = form.elements_with_wrong_data_path().collect();
        assert_eq!(wrong.len(), 1);
        assert_eq!(wrong[0].name, "НесуществующийРеквизит");
        assert_eq!(wrong[0].data_path.as_deref(), Some("~Объект.НесуществующийРеквизит"));
    }

    #[test]
    fn test_parse_form_with_nested_groups() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.10">
    <ChildItems>
        <UsualGroup name="Группа1" id="1">
            <ChildItems>
                <InputField name="ПолеВГруппе" id="2">
                    <DataPath>~Объект.УдаленноеПоле</DataPath>
                </InputField>
            </ChildItems>
        </UsualGroup>
    </ChildItems>
</Form>"#;

        let form = parse_form_xml(xml).unwrap();
        assert_eq!(form.elements().len(), 2);

        let wrong: Vec<_> = form.elements_with_wrong_data_path().collect();
        assert_eq!(wrong.len(), 1);
        assert_eq!(wrong[0].name, "ПолеВГруппе");
    }

    #[test]
    fn test_parse_form_with_events_and_commands() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.20">
    <Events>
        <Event name="OnCreateAtServer">ПриСозданииНаСервере</Event>
        <Event name="OnOpen">ПриОткрытии</Event>
    </Events>
    <Commands>
        <Command name="Ок" id="1">
            <Action>Ок</Action>
        </Command>
        <Command name="Отмена" id="2">
            <Action>Отмена</Action>
        </Command>
    </Commands>
</Form>"#;

        let form = parse_form_xml(xml).unwrap();

        let event_handler_names = form.event_handler_names();
        assert_eq!(event_handler_names.len(), 2);
        assert!(event_handler_names.contains(&"ПриСозданииНаСервере"));
        assert!(event_handler_names.contains(&"ПриОткрытии"));

        assert_eq!(form.command_handlers().len(), 2);
        assert!(form.command_handlers().contains(&"Ок".to_string()));
        assert!(form.command_handlers().contains(&"Отмена".to_string()));

        assert!(form.is_handler("ПриСозданииНаСервере"));
        assert!(form.is_handler("присозданиинасервере"));
        assert!(form.is_handler("Ок"));
        assert!(!form.is_handler("НеСуществующийОбработчик"));
    }

    #[test]
    fn test_parse_form_with_element_events() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.20">
    <Events>
        <Event name="OnCreateAtServer">ПриСозданииНаСервере</Event>
    </Events>
    <ChildItems>
        <Table name="Список" id="1">
            <Events>
                <Event name="OnActivateRow">СписокПриАктивизацииСтроки</Event>
            </Events>
        </Table>
        <InputField name="Поле1" id="2">
            <Events>
                <Event name="OnChange">Поле1ПриИзменении</Event>
            </Events>
        </InputField>
        <CheckBoxField name="Флаг" id="3">
            <Events>
                <Event name="OnChange">ФлагПриИзменении</Event>
            </Events>
        </CheckBoxField>
    </ChildItems>
</Form>"#;

        let form = parse_form_xml(xml).unwrap();

        assert_eq!(form.event_handler_names().len(), 4);
        assert!(form.is_handler("ПриСозданииНаСервере"));
        assert!(form.is_handler("СписокПриАктивизацииСтроки"));
        assert!(form.is_handler("Поле1ПриИзменении"));
        assert!(form.is_handler("ФлагПриИзменении"));
    }

    #[test]
    fn test_parse_form_attributes() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">
    <ChildItems>
        <InputField name="Замечание" id="1">
            <DataPath>Замечание</DataPath>
        </InputField>
        <InputField name="ТекущееОписание" id="4">
            <DataPath>ТекущееОписание</DataPath>
        </InputField>
    </ChildItems>
    <Attributes>
        <Attribute name="Замечание" id="1">
            <Title>
                <v8:item>
                    <v8:lang>ru</v8:lang>
                    <v8:content>Замечание</v8:content>
                </v8:item>
            </Title>
        </Attribute>
        <Attribute name="ТекущееОписание" id="2">
            <Title>
                <v8:item>
                    <v8:lang>ru</v8:lang>
                    <v8:content>Текущее описание</v8:content>
                </v8:item>
            </Title>
        </Attribute>
        <Attribute name="ИсправленноеОписание" id="3">
            <Title>
                <v8:item>
                    <v8:lang>ru</v8:lang>
                    <v8:content>Исправленное описание</v8:content>
                </v8:item>
            </Title>
        </Attribute>
    </Attributes>
</Form>"#;

        let form = parse_form_xml(xml).unwrap();

        assert_eq!(form.attributes().len(), 3);
        let names: Vec<&str> = form.attribute_names().collect();
        assert!(names.contains(&"Замечание"));
        assert!(names.contains(&"ТекущееОписание"));
        assert!(names.contains(&"ИсправленноеОписание"));

        for attr in form.attributes() {
            assert_eq!(
                attr.attr_type,
                crate::metadata_object::AttributeType::Unknown,
                "attribute {} has no <Type>, expected Unknown",
                attr.name
            );
            assert!(!attr.is_main, "no <MainAttribute> in fixture");
            assert!(attr.columns.is_empty());
        }

        assert_eq!(form.elements().len(), 2);
    }

    #[test]
    fn test_parse_real_form_xml() {
        let xml = include_str!(
            "../../fixtures/designer/Catalogs/Справочник1/Forms/ФормаЭлемента/Ext/Form.xml"
        );
        let form = parse_form_xml(xml).unwrap();

        assert_eq!(form.elements().len(), 3);

        let wrong: Vec<_> = form.elements_with_wrong_data_path().collect();
        assert_eq!(wrong.len(), 1);
        assert_eq!(wrong[0].name, "НесуществующийРеквизит");

        assert_eq!(form.event_handler_names().len(), 1);
        assert!(form.is_handler("ПриСозданииНаСервере"));
    }

    #[test]
    fn test_parse_form_with_interleaved_groups_and_attributes() {
        let xml = include_str!(
            "../../fixtures/designer/Catalogs/рдт_Рецептура/Forms/ФормаЭлемента/Ext/Form.xml"
        );
        let result = parse_form_xml(xml);
        assert!(result.is_ok(), "Form XML parsing failed: {:?}", result.err());

        let form = result.unwrap();

        assert_eq!(
            form.elements().len(),
            8,
            "Expected 8 elements (3 groups + 2 top-level inputs + 3 nested), got: {:?}",
            form.elements().iter().map(|e| &e.name).collect::<Vec<_>>()
        );

        assert_eq!(form.attributes().len(), 4);
        let attr_names: Vec<String> = form.attribute_names().map(|n| n.to_lowercase()).collect();
        assert!(attr_names.contains(&"объект".to_string()));
        assert!(attr_names.contains(&"новыйобъект".to_string()));
        assert!(attr_names.contains(&"пересчитать".to_string()));
        assert!(
            attr_names.contains(&"рольтекущегопользователявrnd".to_string()),
            "Must contain 'РольТекущегоПользователяВRnD' attribute, got: {:?}",
            form.attributes()
        );
    }

    #[test]
    fn test_parse_form_attributes_with_types() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">
    <Attributes>
        <Attribute name="Объект" id="1">
            <Type>
                <v8:Type>cfg:DocumentObject.Заказ</v8:Type>
            </Type>
            <MainAttribute>true</MainAttribute>
        </Attribute>
        <Attribute name="Замечание" id="2">
            <Type>
                <v8:Type>xs:string</v8:Type>
                <StringQualifiers><Length>100</Length></StringQualifiers>
            </Type>
        </Attribute>
        <Attribute name="Контрагент" id="3">
            <Type>
                <v8:Type>cfg:CatalogRef.Контрагенты</v8:Type>
            </Type>
        </Attribute>
        <Attribute name="Сумма" id="4">
            <Type>
                <v8:TypeSet>cfg:DefinedType.ДенежнаяСумма</v8:TypeSet>
            </Type>
        </Attribute>
        <Attribute name="Источник" id="5">
            <Type>
                <v8:Type>cfg:CatalogRef.Контрагенты</v8:Type>
                <v8:Type>cfg:DocumentRef.Заказ</v8:Type>
            </Type>
        </Attribute>
        <Attribute name="ТаблицаСтрок" id="6">
            <Type>
                <v8:Type>v8:ValueTable</v8:Type>
            </Type>
            <Columns>
                <Column name="Признак">
                    <Type><v8:Type>xs:boolean</v8:Type></Type>
                </Column>
                <Column name="Подразделение">
                    <Type><v8:Type>cfg:CatalogRef.СтруктураПредприятия</v8:Type></Type>
                </Column>
            </Columns>
        </Attribute>
        <Attribute name="БезТипа" id="7"/>
    </Attributes>
</Form>"#;

        let form = parse_form_xml(xml).unwrap();
        assert_eq!(form.attributes().len(), 7);

        let main = form.main_attribute().expect("Объект is MainAttribute");
        assert_eq!(main.name, "Объект");
        assert!(main.is_main);
        match &main.attr_type {
            crate::metadata_object::AttributeType::Ref { mdo_type, name } => {
                assert_eq!(*mdo_type, crate::metadata_object::MdoType::Document);
                assert_eq!(name, "Заказ");
            }
            other => panic!("Expected Ref{{Document,Заказ}}, got: {:?}", other),
        }

        let zamechanie = form.find_attribute("Замечание").unwrap();
        assert!(matches!(
            &zamechanie.attr_type,
            crate::metadata_object::AttributeType::String { length: Some(100) }
        ));
        assert!(!zamechanie.is_main);

        let kontragent = form.find_attribute("Контрагент").unwrap();
        assert!(matches!(
            &kontragent.attr_type,
            crate::metadata_object::AttributeType::Ref {
                mdo_type: crate::metadata_object::MdoType::Catalog,
                ..
            }
        ));

        let summa = form.find_attribute("Сумма").unwrap();
        assert!(matches!(
            &summa.attr_type,
            crate::metadata_object::AttributeType::DefinedType { .. }
        ));

        let source = form.find_attribute("Источник").unwrap();
        match &source.attr_type {
            crate::metadata_object::AttributeType::Composite { types } => {
                assert_eq!(types.len(), 2);
            }
            other => panic!("expected Composite, got {:?}", other),
        }

        let table = form.find_attribute("ТаблицаСтрок").unwrap();
        assert_eq!(table.columns.len(), 2);
        assert_eq!(table.columns[0].name, "Признак");
        assert!(matches!(
            &table.columns[0].attr_type,
            crate::metadata_object::AttributeType::Boolean
        ));
        assert!(matches!(
            &table.columns[1].attr_type,
            crate::metadata_object::AttributeType::Ref {
                mdo_type: crate::metadata_object::MdoType::Catalog,
                ..
            }
        ));

        let bez_tipa = form.find_attribute("БезТипа").unwrap();
        assert_eq!(bez_tipa.attr_type, crate::metadata_object::AttributeType::Unknown);
    }

    #[test]
    fn additional_columns_belong_to_the_table_they_name_not_to_the_attribute() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.10">
    <Attributes>
        <Attribute name="Объект" id="1">
            <Type>
                <v8:Type>cfg:CatalogObject.Товары</v8:Type>
            </Type>
            <MainAttribute>true</MainAttribute>
            <Columns>
                <AdditionalColumns table="Объект.Состав">
                    <Column name="ЭтоНабор" id="1">
                        <Type><v8:Type>xs:boolean</v8:Type></Type>
                    </Column>
                    <Column name="Пояснение" id="2">
                        <Type><v8:Type>xs:string</v8:Type></Type>
                    </Column>
                </AdditionalColumns>
                <AdditionalColumns table="Объект.Цены"/>
            </Columns>
        </Attribute>
    </Attributes>
</Form>"#;

        let form = parse_form_xml(xml).unwrap();
        let main = form.main_attribute().expect("Объект is MainAttribute");
        assert!(main.columns.is_empty(), "additional columns are not the attribute's own");
        assert_eq!(main.additional_columns.len(), 2);

        let composition = &main.additional_columns[0];
        assert_eq!(composition.table, "Объект.Состав");
        let names: Vec<&str> = composition.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["ЭтоНабор", "Пояснение"]);
        assert_eq!(
            composition.columns[0].attr_type,
            crate::metadata_object::AttributeType::Boolean
        );

        assert_eq!(main.additional_columns[1].table, "Объект.Цены");
        assert!(main.additional_columns[1].columns.is_empty());
    }

    #[test]
    fn test_find_attribute_case_insensitive() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">
    <Attributes>
        <Attribute name="Замечание" id="1">
            <Type><v8:Type>xs:string</v8:Type></Type>
        </Attribute>
    </Attributes>
</Form>"#;
        let form = parse_form_xml(xml).unwrap();
        assert!(form.find_attribute("замечание").is_some());
        assert!(form.find_attribute("ЗАМЕЧАНИЕ").is_some());
        assert!(form.find_attribute("Замечание").is_some());
        assert!(form.find_attribute("Замечани").is_none());
    }

    #[test]
    fn test_parse_form_attribute_malformed_type() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.20">
    <Attributes>
        <Attribute name="Странный" id="1">
            <Type><v8:Type>cfg:NoSuchKind.X</v8:Type></Type>
        </Attribute>
        <Attribute name="Пустой" id="2">
            <Type/>
        </Attribute>
    </Attributes>
</Form>"#;
        let form = parse_form_xml(xml).unwrap();
        assert_eq!(form.attributes().len(), 2);
        assert_eq!(
            form.find_attribute("Странный").unwrap().attr_type,
            crate::metadata_object::AttributeType::UnknownNamed("cfg:NoSuchKind.X".into())
        );
        assert_eq!(
            form.find_attribute("Пустой").unwrap().attr_type,
            crate::metadata_object::AttributeType::Unknown
        );
    }

    #[test]
    fn test_parse_form_from_bsl_path() {
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let bsl_path = manifest_dir
            .join("fixtures/designer/Catalogs/Справочник1/Forms/ФормаЭлемента/Ext/Form/Module.bsl");

        let module_dir = bsl_path.parent().unwrap();
        std::fs::create_dir_all(module_dir).ok();
        if !bsl_path.exists() {
            std::fs::write(&bsl_path, "// dummy").ok();
        }

        let form = parse_form_from_bsl_path(&bsl_path).unwrap();

        assert_eq!(form.name(), "ФормаЭлемента");
        assert_eq!(form.form_type(), FormType::Managed);

        assert_eq!(form.event_handler_names().len(), 1);
        assert!(form.is_handler("ПриСозданииНаСервере"));
    }

    #[test]
    fn test_parse_common_form_from_bsl_path() {
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let bsl_path =
            manifest_dir.join("fixtures/designer/CommonForms/ТестоваяФорма/Ext/Form/Module.bsl");

        let form = parse_form_from_bsl_path(&bsl_path).unwrap();

        assert_eq!(form.name(), "ТестоваяФорма");
        assert_eq!(form.form_type(), FormType::Ordinary);
        assert!(is_descriptor_only(&form));
        assert!(!form.is_handler("ПриСозданииНаСервере"));
        assert!(!form.is_handler("КомандаОК"));
    }

    #[test]
    fn ordinary_form_without_form_xml_is_read_from_its_descriptor() {
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let forms = manifest_dir.join("fixtures/designer/Catalogs/Справочник1/Forms");
        assert!(!forms.join("ФормаОбычная/Ext/Form.xml").exists());

        let form =
            parse_form_from_bsl_path(&forms.join("ФормаОбычная/Ext/Form/Module.bsl")).unwrap();

        assert_eq!(form.name(), "ФормаОбычная");
        assert_eq!(form.form_type(), FormType::Ordinary);
        assert_eq!(form.uuid().to_string(), "0f0e0d0c-0b0a-4908-8706-050403020101");
        assert!(form.elements().is_empty());
        // The dialog is unreadable, so the form's own events get their default handlers ...
        assert!(form.is_handler("ПередОткрытием"));
        assert!(form.is_handler("OnOpen"));
        assert!(form.is_handler("ПередЗаписью"));
        assert!(form.is_handler("ПослеВосстановленияЗначений"));
        // ... and nothing else: element events and managed-form events are not guessed.
        assert!(!form.is_handler("ПриСозданииНаСервере"));
        assert!(!form.is_handler("СписокПриАктивизацииСтроки"));
    }

    #[test]
    fn a_form_without_form_xml_needs_an_ordinary_descriptor() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let forms = dir.path().join("Catalogs/Справочник/Forms");
        let module = forms.join("Ф/Ext/Form/Module.bsl");
        std::fs::create_dir_all(module.parent().unwrap()).unwrap();
        std::fs::write(&module, "").unwrap();
        let descriptor = |form_type: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
	<Form uuid="0f0e0d0c-0b0a-4908-8706-050403020102">
		<Properties>
			<Name>Ф</Name>
			<FormType>{form_type}</FormType>
		</Properties>
	</Form>
</MetaDataObject>"#
            )
        };

        // No descriptor at all: nothing says what the form is.
        assert!(parse_form_from_bsl_path(&module).is_err());

        // A managed form whose `Form.xml` is missing is a broken dump, not an ordinary form.
        std::fs::write(forms.join("Ф.xml"), descriptor("Managed")).unwrap();
        assert!(parse_form_from_bsl_path(&module).is_err());

        std::fs::write(forms.join("Ф.xml"), descriptor("Ordinary")).unwrap();
        let form = parse_form_from_bsl_path(&module).unwrap();
        assert!(form.is_ordinary());
        assert_eq!(form.name(), "Ф");
    }

    /// An ordinary form `Ф` on disk: its descriptor, a binary dialog and the module.
    /// Returns the module path; the sidecar goes next to it.
    fn ordinary_form_on_disk(root: &std::path::Path) -> std::path::PathBuf {
        let forms = root.join("Catalogs/Справочник/Forms");
        let module = forms.join("Ф/Ext/Form/Module.bsl");
        std::fs::create_dir_all(module.parent().unwrap()).unwrap();
        std::fs::write(&module, "").unwrap();
        std::fs::write(forms.join("Ф/Ext/Form.bin"), b"\x00").unwrap();
        std::fs::write(
            forms.join("Ф.xml"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
	<Form uuid="0f0e0d0c-0b0a-4908-8706-050403020103">
		<Properties>
			<Name>Ф</Name>
			<FormType>Ordinary</FormType>
		</Properties>
	</Form>
</MetaDataObject>"#,
        )
        .unwrap();
        module
    }

    fn sidecar_json(schema: impl std::fmt::Display) -> String {
        format!(
            r#"{{"schema": {schema},
 "form": {{"name": "Ф", "handlers": {{"ПриОткрытии": "ПриОткрытии"}}, "boundHandlers": ["КнопкаНажатие"]}},
 "attributes": [{{"id": 1, "name": "Реквизит1"}}],
 "controls": [{{"kind": "button", "id": 2, "name": "Кнопка1"}},
              {{"kind": "input", "id": 3, "name": "Поле1", "handlers": {{"ПриИзменении": "Поле1ПриИзменении"}}}}]}}"#
        )
    }

    fn set_mtime(path: &std::path::Path, time: std::time::SystemTime) {
        std::fs::File::options().write(true).open(path).unwrap().set_modified(time).unwrap();
    }

    fn reads_dialog(form: &Form) -> bool {
        form.find_element("Кнопка1").is_some()
            && form.find_attribute("Реквизит1").is_some()
            && form.is_handler("Поле1ПриИзменении")
            && form.is_handler("КнопкаНажатие")
    }

    /// The descriptor-only stand-in: no controls, default event handler names.
    fn is_descriptor_only(form: &Form) -> bool {
        form.elements().is_empty()
            && form.attributes().is_empty()
            && form.is_handler("ПередОткрытием")
            && !form.is_handler("Поле1ПриИзменении")
    }

    #[test]
    fn ordinary_descriptor_ignores_a_managed_form_xml() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let module = ordinary_form_on_disk(dir.path());
        let ext = module.parent().unwrap().parent().unwrap();
        std::fs::write(ext.join("Form.xml"), r#"<Form><Attributes><Attribute name="ManagedOnly" id="1"><Type/></Attribute></Attributes></Form>"#).unwrap();
        let form = parse_form_from_bsl_path(&module).unwrap();
        assert!(is_descriptor_only(&form), "{form:?}");
        std::fs::write(module.with_file_name("Form.json"), sidecar_json(2)).unwrap();
        let form = parse_form_from_bsl_path(&module).unwrap();
        assert!(reads_dialog(&form), "{form:?}");
        assert!(form.find_attribute("ManagedOnly").is_none());
    }

    #[test]
    fn ordinary_form_sidecar_supplies_the_dialog() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let module = ordinary_form_on_disk(dir.path());
        std::fs::write(module.with_file_name("Form.json"), sidecar_json(2)).unwrap();

        let form = parse_form_from_bsl_path(&module).unwrap();
        assert!(form.is_ordinary());
        // Name and uuid still come from the descriptor, as for any form.
        assert_eq!(form.uuid().to_string(), "0f0e0d0c-0b0a-4908-8706-050403020103");
        assert!(reads_dialog(&form), "{form:?}");
        // The sidecar names the bindings: a default-named event it does not bind is unbound.
        assert!(form.is_handler("ПриОткрытии"));
        assert!(!form.is_handler("ПередОткрытием"));
    }

    #[test]
    fn ordinary_form_without_sidecar_keeps_the_descriptor_only_form() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let module = ordinary_form_on_disk(dir.path());
        let form = parse_form_from_bsl_path(&module).unwrap();
        assert!(is_descriptor_only(&form), "{form:?}");
    }

    #[test]
    fn a_sidecar_does_not_mask_an_invalid_descriptor() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let module = ordinary_form_on_disk(dir.path());
        let descriptor = dir.path().join("Catalogs/Справочник/Forms/Ф.xml");
        std::fs::write(&descriptor, "<broken").unwrap();
        std::fs::write(module.with_file_name("Form.json"), sidecar_json(2)).unwrap();
        assert!(parse_form_from_bsl_path(&module).is_err());

        std::fs::remove_file(&descriptor).unwrap();
        assert!(reads_dialog(&parse_form_from_bsl_path(&module).unwrap()));

        std::fs::create_dir(&descriptor).unwrap();
        assert!(parse_form_from_bsl_path(&module).is_err());
    }

    #[test]
    fn a_sidecar_older_than_form_bin_is_ignored() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let module = ordinary_form_on_disk(dir.path());
        let sidecar = module.with_file_name("Form.json");
        let form_bin = module.parent().unwrap().parent().unwrap().join("Form.bin");
        std::fs::write(&sidecar, sidecar_json(2)).unwrap();
        let earlier =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let later = earlier + std::time::Duration::from_secs(60);

        // The dialog changed after the sidecar was written: the sidecar may lie.
        set_mtime(&sidecar, earlier);
        set_mtime(&form_bin, later);
        let stale = parse_form_from_bsl_path(&module).unwrap();
        assert!(is_descriptor_only(&stale), "{stale:?}");

        // Written in the same pass (equal times) or later: it describes the dialog.
        set_mtime(&sidecar, later);
        assert!(reads_dialog(&parse_form_from_bsl_path(&module).unwrap()));
    }

    #[test]
    fn ordinary_form_fallback_carries_the_rejection_reason() {
        use crate::form::OrdinaryDialogRejection as Reason;

        let dir = stdx::test_temp::tempdir().unwrap();
        let module = ordinary_form_on_disk(dir.path());
        let sidecar = module.with_file_name("Form.json");
        let form_bin = module.parent().unwrap().parent().unwrap().join("Form.bin");

        let absent = parse_form_from_bsl_path(&module).unwrap();
        assert_eq!(absent.ordinary_dialog_rejection(), None);
        assert!(!absent.ordinary_dialog_known());

        std::fs::write(&sidecar, "{ not json").unwrap();
        let malformed = parse_form_from_bsl_path(&module).unwrap();
        assert_eq!(malformed.ordinary_dialog_rejection(), Some(Reason::Malformed));

        std::fs::write(&sidecar, sidecar_json(0)).unwrap();
        let schema = parse_form_from_bsl_path(&module).unwrap();
        assert_eq!(schema.ordinary_dialog_rejection(), Some(Reason::InvalidSchema));

        std::fs::write(&sidecar, sidecar_json(2)).unwrap();
        let earlier =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let later = earlier + std::time::Duration::from_secs(60);
        set_mtime(&sidecar, earlier);
        set_mtime(&form_bin, later);
        let stale = parse_form_from_bsl_path(&module).unwrap();
        assert_eq!(stale.ordinary_dialog_rejection(), Some(Reason::Stale));
        assert!(!stale.ordinary_dialog_known());

        set_mtime(&sidecar, later);
        let read = parse_form_from_bsl_path(&module).unwrap();
        assert_eq!(read.ordinary_dialog_rejection(), None);
        assert!(read.ordinary_dialog_known());
    }

    #[test]
    fn a_sidecar_of_an_invalid_version_or_shape_is_ignored() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let module = ordinary_form_on_disk(dir.path());
        let sidecar = module.with_file_name("Form.json");

        for invalid in ["0", "-1", "1.5", "\"2\"", "null", "true", "{}", "[]"] {
            std::fs::write(&sidecar, sidecar_json(invalid)).unwrap();
            let form = parse_form_from_bsl_path(&module).unwrap();
            assert!(is_descriptor_only(&form), "{invalid}: {form:?}");
        }

        std::fs::write(&sidecar, "{ not json").unwrap();
        assert!(is_descriptor_only(&parse_form_from_bsl_path(&module).unwrap()));

        std::fs::write(&sidecar, sidecar_json(2)).unwrap();
        assert!(reads_dialog(&parse_form_from_bsl_path(&module).unwrap()));
    }

    /// The format only grows: a version the reader has never seen keeps the
    /// meaning of the fields it reads.
    #[test]
    fn a_sidecar_of_a_future_version_is_read() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let module = ordinary_form_on_disk(dir.path());
        std::fs::write(module.with_file_name("Form.json"), sidecar_json(99)).unwrap();
        let form = parse_form_from_bsl_path(&module).unwrap();
        assert!(reads_dialog(&form), "{form:?}");
    }

    #[test]
    fn test_tag_to_kind_table() {
        let cases = [
            ("Table", FormElementKind::Table),
            ("UsualGroup", FormElementKind::UsualGroup),
            ("Pages", FormElementKind::Pages),
            ("Page", FormElementKind::Page),
            ("CommandBar", FormElementKind::CommandBar),
            ("ButtonGroup", FormElementKind::ButtonGroup),
            ("InputField", FormElementKind::Field),
            ("LabelField", FormElementKind::Field),
            ("CheckBoxField", FormElementKind::Field),
            ("RadioButtonField", FormElementKind::Field),
            ("HTMLField", FormElementKind::Field),
            ("PictureField", FormElementKind::Field),
            ("SpreadSheetDocumentField", FormElementKind::Field),
            ("SpreadsheetDocumentField", FormElementKind::Field),
            ("TextField", FormElementKind::Field),
            ("ProgressBarField", FormElementKind::Field),
            ("TrackBarField", FormElementKind::Field),
            ("CalendarField", FormElementKind::Field),
            ("TabField", FormElementKind::Field),
            ("Switch", FormElementKind::Field),
            ("Button", FormElementKind::Button),
            ("Decoration", FormElementKind::Decoration),
            ("LabelDecoration", FormElementKind::Decoration),
            ("PictureDecoration", FormElementKind::Decoration),
            ("Popup", FormElementKind::Group),
            ("ColumnGroup", FormElementKind::Group),
            ("HTMLDocumentField", FormElementKind::Field),
            ("TextDocumentField", FormElementKind::Field),
            ("FormattedDocumentField", FormElementKind::Field),
            ("PlannerField", FormElementKind::Field),
            ("PeriodField", FormElementKind::Field),
            ("ContextMenu", FormElementKind::Group),
            ("ExtendedTooltip", FormElementKind::Decoration),
            ("SearchStringAddition", FormElementKind::Addition),
            ("ViewStatusAddition", FormElementKind::Addition),
            ("SearchControlAddition", FormElementKind::Addition),
            ("AutoCommandBar", FormElementKind::CommandBar),
            ("CompletelyUnknownTag", FormElementKind::Other),
        ];
        for (tag, expected) in cases {
            assert_eq!(
                tag_to_kind(tag),
                expected,
                "tag {tag:?} expected {expected:?}, got {:?}",
                tag_to_kind(tag)
            );
        }
    }

    #[test]
    fn test_collect_child_items_kind_and_parent_id() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.10">
    <ChildItems>
        <UsualGroup name="Группа1" id="1">
            <ChildItems>
                <InputField name="ПолеВГруппе" id="2">
                    <DataPath>Объект.Code</DataPath>
                </InputField>
                <Button name="КнопкаВГруппе" id="3"/>
            </ChildItems>
        </UsualGroup>
        <Decoration name="Картинка" id="4"/>
    </ChildItems>
</Form>"#;

        let form = parse_form_xml(xml).unwrap();
        assert_eq!(form.elements().len(), 4);

        let group = form.find_element("Группа1").unwrap();
        assert_eq!(group.kind, FormElementKind::UsualGroup);
        assert_eq!(group.parent_id, None);

        let inner_field = form.find_element("ПолеВГруппе").unwrap();
        assert_eq!(inner_field.kind, FormElementKind::Field);
        assert_eq!(inner_field.parent_id, Some(1));

        let inner_button = form.find_element("КнопкаВГруппе").unwrap();
        assert_eq!(inner_button.kind, FormElementKind::Button);
        assert_eq!(inner_button.parent_id, Some(1));

        let decoration = form.find_element("Картинка").unwrap();
        assert_eq!(decoration.kind, FormElementKind::Decoration);
        assert_eq!(decoration.parent_id, None);

        let group_children: Vec<_> = form.children_of(1).map(|e| e.name.as_str()).collect();
        assert_eq!(group_children, vec!["ПолеВГруппе", "КнопкаВГруппе"]);
    }

    #[test]
    fn test_spreadsheet_document_field_parses_as_field() {
        // Report forms expose their result as a SpreadSheetDocumentField (note the
        // capital S in "Sheet" — the canonical 1C tag); it must type as ПолеФормы.
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.10">
    <ChildItems>
        <SpreadSheetDocumentField name="Результат" id="3">
            <DataPath>Результат</DataPath>
        </SpreadSheetDocumentField>
    </ChildItems>
</Form>"#;
        let form = parse_form_xml(xml).unwrap();
        let result = form.find_element("Результат").unwrap();
        assert_eq!(result.kind, FormElementKind::Field);
        assert_eq!(result.kind.base_platform_type_name(), Some("ПолеФормы"));
    }

    #[test]
    fn test_collect_child_items_multilevel_parent_chain() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.10">
    <ChildItems>
        <UsualGroup name="Внешняя" id="1">
            <ChildItems>
                <UsualGroup name="Внутренняя" id="2">
                    <ChildItems>
                        <Table name="ТабВнутри" id="3">
                            <ChildItems>
                                <InputField name="КолонкаА" id="4">
                                    <DataPath>Объект.Таб.А</DataPath>
                                </InputField>
                            </ChildItems>
                        </Table>
                    </ChildItems>
                </UsualGroup>
            </ChildItems>
        </UsualGroup>
    </ChildItems>
</Form>"#;
        let form = parse_form_xml(xml).unwrap();
        assert_eq!(form.elements().len(), 4);

        let outer = form.find_element("Внешняя").unwrap();
        assert_eq!(outer.kind, FormElementKind::UsualGroup);
        assert_eq!(outer.parent_id, None);

        let inner = form.find_element("Внутренняя").unwrap();
        assert_eq!(inner.kind, FormElementKind::UsualGroup);
        assert_eq!(inner.parent_id, Some(outer.id));

        let table = form.find_element("ТабВнутри").unwrap();
        assert_eq!(table.kind, FormElementKind::Table);
        assert_eq!(table.parent_id, Some(inner.id));

        let column = form.find_element("КолонкаА").unwrap();
        assert_eq!(column.kind, FormElementKind::Field);
        assert_eq!(column.parent_id, Some(table.id));

        assert_eq!(form.children_of(outer.id).count(), 1);
        assert_eq!(form.children_of(inner.id).count(), 1);
        assert_eq!(form.children_of(table.id).count(), 1);
        assert_eq!(form.children_of(column.id).count(), 0);
    }

    #[test]
    fn test_parse_real_form_with_table_kind_propagation() {
        let xml = include_str!(
            "../../fixtures/designer/Documents/Документ1/Forms/ФормаДокумента/Ext/Form.xml"
        );
        let form = parse_form_xml(xml).unwrap();

        let table = form
            .find_element("ТабличнаяЧасть1")
            .expect("fixture has <Table name=\"ТабличнаяЧасть1\">");
        assert_eq!(table.kind, FormElementKind::Table);
        assert_eq!(table.parent_id, None, "table is top-level under form's <ChildItems>");

        let table_children: Vec<_> = form.children_of(table.id).collect();
        assert!(
            !table_children.is_empty(),
            "table id={} has no children in <ChildItems>",
            table.id
        );
        assert!(
            table_children.iter().all(|c| c.parent_id == Some(table.id)),
            "every child of Table must carry parent_id=Some(table.id)"
        );
        assert!(
            table_children.iter().any(|c| c.kind == FormElementKind::Field),
            "table must have at least one Field column inside its <ChildItems>"
        );

        assert!(
            form.elements()
                .iter()
                .any(|e| e.kind == FormElementKind::Field && e.parent_id.is_none()),
            "fixture must contain at least one top-level <InputField>"
        );
    }

    #[test]
    fn items_attached_beside_child_items_are_collected_with_their_parents() {
        // The dump writes the form's own bar, and a field's context menu and tooltip,
        // next to `<ChildItems>` rather than inside it.
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.10">
    <AutoCommandBar name="ФормаКоманднаяПанель" id="-1">
        <ChildItems>
            <Button name="ФормаЗаписать" id="5">
                <ExtendedTooltip name="ФормаЗаписатьРасширеннаяПодсказка" id="9"/>
            </Button>
        </ChildItems>
    </AutoCommandBar>
    <ChildItems>
        <InputField name="Список" id="6">
            <DataPath>Объект.Code</DataPath>
            <ContextMenu name="СписокКонтекстноеМеню" id="7"/>
            <ExtendedTooltip name="СписокРасширеннаяПодсказка" id="8"/>
            <SearchStringAddition name="СписокСтрокаПоиска" id="10"/>
            <ViewStatusAddition name="СписокСостояниеПросмотра" id="11"/>
            <SearchControlAddition name="СписокУправлениеПоиском" id="12"/>
        </InputField>
    </ChildItems>
</Form>"#;

        let form = parse_form_xml(xml).unwrap();

        let field = form.find_element("Список").expect("ordinary field is collected");
        assert_eq!(field.kind, FormElementKind::Field);
        assert_eq!(field.parent_id, None);

        let bar = form
            .find_element("ФормаКоманднаяПанель")
            .expect("the form's own command bar (id=\"-1\") is collected");
        // `-1` is kept by its bit pattern so a child's parent_id can point at the bar.
        assert_eq!(bar.id, u32::MAX);
        assert_eq!(bar.kind, FormElementKind::CommandBar);
        assert_eq!(bar.parent_id, None);

        let button = form
            .find_element("ФормаЗаписать")
            .expect("a button of the form's command bar is collected");
        assert_eq!(button.id, 5);
        assert_eq!(button.kind, FormElementKind::Button);
        assert_eq!(button.parent_id, Some(bar.id));

        let menu = form
            .find_element("СписокКонтекстноеМеню")
            .expect("the field's context menu is collected");
        assert_eq!(menu.kind, FormElementKind::Group);
        assert_eq!(menu.parent_id, Some(field.id));

        let tooltip = form
            .find_element("СписокРасширеннаяПодсказка")
            .expect("the field's extended tooltip is collected");
        assert_eq!(tooltip.kind, FormElementKind::Decoration);
        assert_eq!(tooltip.parent_id, Some(field.id));

        let button_tooltip = form
            .find_element("ФормаЗаписатьРасширеннаяПодсказка")
            .expect("a tooltip attached to a command-bar button is collected");
        assert_eq!(button_tooltip.parent_id, Some(button.id));

        for (name, id) in [
            ("СписокСтрокаПоиска", 10),
            ("СписокСостояниеПросмотра", 11),
            ("СписокУправлениеПоиском", 12),
        ] {
            let addition = form.find_element(name).expect(name);
            assert_eq!(addition.kind, FormElementKind::Addition, "{name}");
            assert_eq!(addition.id, id, "{name}");
            assert_eq!(addition.parent_id, Some(field.id), "{name}");
        }
    }

    #[test]
    fn an_id_outside_u32_is_skipped_instead_of_truncated() {
        // `4294967297` does not fit in u32. Truncating it to 1 would make this field
        // share the group's id, and its context menu would show up as the group's child.
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.10">
    <ChildItems>
        <UsualGroup name="Группа" id="1">
            <ChildItems>
                <Button name="Кнопка" id="2"/>
            </ChildItems>
        </UsualGroup>
        <InputField name="Поле" id="4294967297">
            <ContextMenu name="ПолеМеню" id="3"/>
        </InputField>
        <InputField name="Другое" id="-2"/>
        <InputField name="Максимум" id="4294967295"/>
    </ChildItems>
    <AutoCommandBar name="ФормаКоманднаяПанель" id="-1">
        <ChildItems>
            <Button name="КнопкаПанели" id="4"/>
        </ChildItems>
    </AutoCommandBar>
</Form>"#;
        let form = parse_form_xml(xml).unwrap();
        assert!(form.find_element("Поле").is_none(), "an id past u32::MAX is not an id");
        assert!(
            form.find_element("Максимум").is_none(),
            "u32::MAX is reserved for id=\"-1\" and is not a second element"
        );
        let bar = form.find_element("ФормаКоманднаяПанель").unwrap();
        assert_eq!(bar.id, u32::MAX);
        let bar_children: Vec<_> = form.children_of(bar.id).map(|e| e.name.as_str()).collect();
        assert_eq!(bar_children, ["КнопкаПанели"]);
        assert!(
            form.find_element("ПолеМеню").is_none(),
            "children of an unaddressable item are skipped with it"
        );
        assert!(form.find_element("Другое").is_none(), "a negative id other than -1 is not an id");
        let kids: Vec<_> = form.children_of(1).map(|e| e.name.as_str()).collect();
        assert_eq!(kids, ["Кнопка"]);
    }

    #[test]
    fn platform_8_5_field_and_action_panels_and_predefined_child_items_are_collected() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.22">
    <PredefinedChildItems>
        <SelectedItemsActionsPanel name="ФормаПанельВыделенных" id="100">
            <ChildItems>
                <Button name="КнопкаВыделенных" id="101"/>
            </ChildItems>
        </SelectedItemsActionsPanel>
    </PredefinedChildItems>
    <ChildItems>
        <RepresentableDocumentField name="ПолеДокумента" id="1">
            <DataPath>ПредставляемыйДокумент</DataPath>
        </RepresentableDocumentField>
        <Table name="Список" id="2">
            <RowActionsPanel name="СписокПанельСтроки" id="3">
                <ChildItems>
                    <Button name="КнопкаСтроки" id="4"/>
                </ChildItems>
            </RowActionsPanel>
            <PredefinedChildItems>
                <SelectedItemsActionsPanel name="СписокПанельВыделенных" id="5">
                    <ChildItems>
                        <Button name="КнопкаТаблицы" id="6"/>
                    </ChildItems>
                </SelectedItemsActionsPanel>
            </PredefinedChildItems>
        </Table>
    </ChildItems>
</Form>"#;
        let form = parse_form_xml(xml).unwrap();

        let doc_field = form.find_element("ПолеДокумента").expect("RepresentableDocumentField");
        assert_eq!(doc_field.kind, FormElementKind::Field);
        assert_eq!(doc_field.data_path.as_deref(), Some("ПредставляемыйДокумент"));
        assert_eq!(doc_field.parent_id, None);

        let form_panel =
            form.find_element("ФормаПанельВыделенных").expect("form SelectedItemsActionsPanel");
        assert_eq!(form_panel.kind, FormElementKind::CommandBar);
        assert_eq!(form_panel.parent_id, None);
        let form_panel_btn =
            form.find_element("КнопкаВыделенных").expect("nested form panel button");
        assert_eq!(form_panel_btn.kind, FormElementKind::Button);
        assert_eq!(form_panel_btn.parent_id, Some(100));

        let row_panel = form.find_element("СписокПанельСтроки").expect("Table RowActionsPanel");
        assert_eq!(row_panel.kind, FormElementKind::CommandBar);
        assert_eq!(row_panel.parent_id, Some(2));
        let row_btn = form.find_element("КнопкаСтроки").expect("RowActionsPanel nested button");
        assert_eq!(row_btn.kind, FormElementKind::Button);
        assert_eq!(row_btn.parent_id, Some(3));

        let table_sel_panel =
            form.find_element("СписокПанельВыделенных").expect("Table PredefinedChildItems panel");
        assert_eq!(table_sel_panel.kind, FormElementKind::CommandBar);
        assert_eq!(table_sel_panel.parent_id, Some(2));
        let table_sel_btn = form.find_element("КнопкаТаблицы").expect("Table panel nested button");
        assert_eq!(table_sel_btn.kind, FormElementKind::Button);
        assert_eq!(table_sel_btn.parent_id, Some(5));
    }
}
