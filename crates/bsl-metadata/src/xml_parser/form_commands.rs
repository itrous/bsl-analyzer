use crate::form::FormCommand;

use super::helpers::{child_text, find_child, node_strict_bool};

pub(crate) fn parse_designer_form_commands(
    commands_node: roxmltree::Node<'_, '_>,
    default_false_when_omitted: bool,
) -> (Vec<String>, Vec<FormCommand>) {
    let mut command_handlers = Vec::new();
    let mut commands = Vec::new();
    for cmd in
        commands_node.children().filter(|n| n.is_element() && n.tag_name().name() == "Command")
    {
        let cmd_name = cmd.attribute("name").unwrap_or("").trim().to_string();
        let modifies_data = parse_command_modifies_data(
            cmd,
            &["ModifiesSavedData", "ModifiesData"],
            default_false_when_omitted,
        );
        let mut actions = Vec::new();
        for action_node in
            cmd.children().filter(|n| n.is_element() && n.tag_name().name() == "Action")
        {
            if let Some(action) = action_node.text().map(str::trim).filter(|t| !t.is_empty()) {
                command_handlers.push(action.to_string());
                actions.push(action.to_string());
            }
        }
        commands.push(FormCommand { name: cmd_name, actions, modifies_data });
    }
    (command_handlers, commands)
}

pub(crate) fn parse_edt_form_commands(
    root: roxmltree::Node<'_, '_>,
    default_false_when_omitted: bool,
) -> (Vec<String>, Vec<FormCommand>) {
    let mut command_handlers = Vec::new();
    let mut commands = Vec::new();
    for cmd in root.children().filter(|n| n.is_element() && n.tag_name().name() == "formCommands") {
        let cmd_name = child_text(cmd, "name").map(str::trim).unwrap_or("").to_string();
        let modifies_data = parse_command_modifies_data(
            cmd,
            &["modifiesSavedData", "modifiesData"],
            default_false_when_omitted,
        );
        let mut actions = Vec::new();
        if let Some(action) = find_child(cmd, "action") {
            for h in action
                .children()
                .filter(|n| n.is_element() && matches!(n.tag_name().name(), "handler" | "handlers"))
            {
                if let Some(name) = child_text(h, "name").map(str::trim).filter(|s| !s.is_empty()) {
                    command_handlers.push(name.to_string());
                    actions.push(name.to_string());
                }
            }
        }
        commands.push(FormCommand { name: cmd_name, actions, modifies_data });
    }
    (command_handlers, commands)
}

fn parse_command_modifies_data(
    cmd: roxmltree::Node<'_, '_>,
    tags: &[&str],
    default_false_when_omitted: bool,
) -> Option<bool> {
    match cmd.children().find(|n| n.is_element() && tags.contains(&n.tag_name().name())) {
        Some(node) => node_strict_bool(node),
        None if default_false_when_omitted => Some(false),
        None => None,
    }
}
