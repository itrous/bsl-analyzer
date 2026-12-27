//! How the `Reads` line of a method's graph context names what the method touches.

use bsl_metadata::MdoType;
use hir::call_graph::GraphNode;

use super::GraphIdKind;

/// Format a metadata read label as `Тип.Объект`, `Тип.Объект.Реквизит`, or
/// `Тип.Объект.Секция.Реквизит` (Russian metadata type name).
pub(super) fn format_read_label(
    mdo_type: MdoType,
    object: &str,
    section: Option<&str>,
    attr: Option<&str>,
) -> String {
    let ru = mdo_type.russian_name();
    match (section, attr) {
        (Some(section), Some(attr)) => format!("{ru}.{object}.{section}.{attr}"),
        (None, Some(attr)) => format!("{ru}.{object}.{attr}"),
        _ => format!("{ru}.{object}"),
    }
}

/// `Тип.Объект`, `Тип.Объект.Реквизит` or `Тип.Объект.Секция.Реквизит`. `None` for a node
/// that is not metadata a method reads.
pub(super) fn read_label(node: &GraphNode) -> Option<String> {
    let label = match node {
        GraphNode::Mdo { mdo_type, object_name } => {
            format_read_label(*mdo_type, object_name.as_str(), None, None)
        }
        GraphNode::Attribute { mdo_type, object_name, attr_name } => {
            format_read_label(*mdo_type, object_name.as_str(), None, Some(attr_name.as_str()))
        }
        GraphNode::TabularSectionAttribute { mdo_type, object_name, section_name, attr_name } => {
            format_read_label(
                *mdo_type,
                object_name.as_str(),
                Some(section_name.as_str()),
                Some(attr_name.as_str()),
            )
        }
        _ => return None,
    };
    Some(label)
}

impl GraphIdKind {
    /// `Тип.Объект`, `Тип.Объект.Реквизит`, or `Тип.Объект.Секция.Реквизит` for metadata
    /// targets that contribute to a method's `Reads` line; `None` for other node kinds.
    pub fn read_label(&self) -> Option<String> {
        let label = match self {
            Self::Mdo { mdo_type, object } => format_read_label(*mdo_type, object, None, None),
            Self::Attribute { mdo_type, object, attr } => {
                format_read_label(*mdo_type, object, None, Some(attr))
            }
            Self::TabularSectionAttribute { mdo_type, object, section, attr } => {
                format_read_label(*mdo_type, object, Some(section), Some(attr))
            }
            _ => return None,
        };
        Some(label)
    }
}
