//! How the `Reads` line of a method's graph context names what the method touches.

use hir::call_graph::GraphNode;

/// `Тип.Объект`, `Тип.Объект.Реквизит` or `Тип.Объект.Секция.Реквизит`. `None` for a node
/// that is not metadata a method reads.
pub(super) fn read_label(node: &GraphNode) -> Option<String> {
    let label = match node {
        GraphNode::Mdo { mdo_type, object_name } => {
            format!("{}.{object_name}", mdo_type.russian_name())
        }
        GraphNode::Attribute { mdo_type, object_name, attr_name } => {
            format!("{}.{object_name}.{attr_name}", mdo_type.russian_name())
        }
        GraphNode::TabularSectionAttribute { mdo_type, object_name, section_name, attr_name } => {
            format!("{}.{object_name}.{section_name}.{attr_name}", mdo_type.russian_name())
        }
        _ => return None,
    };
    Some(label)
}
