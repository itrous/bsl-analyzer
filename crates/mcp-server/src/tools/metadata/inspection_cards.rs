use super::*;

use base_db::SourceDatabase as _;
use bsl_conventions::ConventionalName;

use bsl_metadata::inspection_sources::InspectionIdentity;
use bsl_metadata::source_layout::{
    inspection_container_aliases, is_common_templates_container, owner_kind_and_name_for_container,
    role_inspection_layouts_for_format, template_inspection_layouts_for_format,
};
use serde_json::{json, Value};

fn segment(value: &str) -> Result<&str, McpError> {
    if value.is_empty()
        || value.contains('/')
        || value.contains('\\')
        || matches!(value, "." | "..")
    {
        return Err(McpError::invalid_params(
            "Expected one metadata name without path separators",
            None,
        ));
    }
    Ok(value)
}

fn container(object_type: &str, object_name: Option<&str>, form: bool) -> Result<String, McpError> {
    let common = if form {
        matches!(object_type.to_lowercase().as_str(), "commonform" | "общаяформа")
    } else {
        matches!(object_type.to_lowercase().as_str(), "commontemplate" | "общиймакет")
    };
    if common {
        return Ok(if form { "CommonForms" } else { "CommonTemplates" }.into());
    }
    let directory = mdo_type_to_dir(object_type).ok_or_else(|| {
        McpError::invalid_params(format!("Unsupported metadata owner type: {object_type}"), None)
    })?;
    let name = segment(object_name.ok_or_else(|| {
        McpError::invalid_params("object_name is required for an object's forms/templates", None)
    })?)?;
    Ok(format!(
        "{directory}/{name}/{}",
        if form { ConventionalName::Forms.canonical() } else { "Templates" }
    ))
}

#[cfg(test)]
pub fn form_from_db(
    db: &ide::RootDatabaseImpl,
    root_id: Option<&str>,
    object_type: &str,
    object_name: Option<&str>,
    form_name: Option<&str>,
) -> Result<CallToolResult, McpError> {
    form_from_db_in(db, None, root_id, None, object_type, object_name, form_name)
}

fn unreadable_extension_reasons(
    container: &str,
    unreadable: &[(String, std::path::PathBuf, &'static str)],
) -> Vec<Value> {
    unreadable
        .iter()
        .map(|(id, _, code)| json!({"code": code, "origin": format!("{id}:{container}")}))
        .collect()
}

fn unavailable_form_card(name: &str, root_id: &str, reasons: Vec<Value>) -> CallToolResult {
    card(
        format!("# Форма: {name}\n\nСодержимое недоступно."),
        json!({"name": name, "form": null, "root_id": root_id}),
        reasons,
    )
}

pub(crate) fn form_from_db_in(
    db: &ide::RootDatabaseImpl,
    workspace_roots: Option<&bsl_search::WorkspaceRoots>,
    root_id: Option<&str>,
    exact_path: Option<&std::path::Path>,
    object_type: &str,
    object_name: Option<&str>,
    form_name: Option<&str>,
) -> Result<CallToolResult, McpError> {
    let container = container(object_type, object_name, true)?;
    let Some(name) = form_name else {
        let roots = disk_probe::resolve_inspection_roots_for_listing(
            db,
            workspace_roots,
            root_id,
            exact_path,
            object_type,
            object_name,
        )?;
        return listing_for_owner(db, &roots, &container, "forms", object_type, object_name);
    };
    let name = segment(name)?;
    let scope = disk_probe::resolve_inspection_roots_for_named_item(
        db,
        workspace_roots,
        root_id,
        exact_path,
        object_type,
        object_name,
    )?;
    let (mut selected_root_id, mut roots, mut try_extensions, mut extra_unreadable) = match scope {
        disk_probe::NamedInspectionScope::Roots { roots, try_extensions_on_miss } => {
            (root_id.map(str::to_owned), roots, try_extensions_on_miss, Vec::new())
        }
        disk_probe::NamedInspectionScope::ExtensionsOnly => {
            let lookup =
                disk_probe::find_extension_declaring(db, workspace_roots, &container, name, true)?;
            let unreadable = unreadable_extension_reasons(&container, &lookup.unreadable);
            let Some((id, path)) = lookup.sole else {
                if let Some((first_id, _, _)) = lookup.unreadable.first() {
                    return Ok(unavailable_form_card(name, first_id, unreadable));
                }
                return Err(McpError::invalid_params(
                    format!("Form {name} not found in selected source scope"),
                    None,
                ));
            };
            let ext_roots = disk_probe::resolve_declaring_extension_roots(
                db,
                workspace_roots,
                &id,
                &path,
                &lookup.unreadable,
            )?;
            (Some(id), ext_roots, false, unreadable)
        }
    };

    loop {
        let fallback_root_id = selected_root_id
            .clone()
            .or_else(|| (roots.len() == 1).then(|| roots[0].0.clone()))
            .unwrap_or_default();
        let origin_suffix = format!(":{container}/{name}");
        let composition = db
            .metadata_inspect_form(roots, &container, name)
            .map_err(|error| McpError::internal_error(error, None))?;
        let mut reasons = composition
            .inspection_reasons()
            .map(|(code, origin, detail)| match detail {
                Some(detail) => json!({"code":code,"origin":origin,"detail":detail}),
                None => json!({"code":code,"origin":origin}),
            })
            .collect::<Vec<_>>();
        reasons.append(&mut extra_unreadable);
        let Some((identity, view)) = composition.inspection() else {
            if reasons.is_empty() && try_extensions {
                let lookup = disk_probe::find_extension_declaring(
                    db,
                    workspace_roots,
                    &container,
                    name,
                    true,
                )?;
                let unreadable = unreadable_extension_reasons(&container, &lookup.unreadable);
                if let Some((id, path)) = lookup.sole {
                    roots = disk_probe::resolve_declaring_extension_roots(
                        db,
                        workspace_roots,
                        &id,
                        &path,
                        &lookup.unreadable,
                    )?;
                    selected_root_id = Some(id);
                    try_extensions = false;
                    extra_unreadable = unreadable;
                    continue;
                }
                if let Some((first_id, _, _)) = lookup.unreadable.first() {
                    return Ok(unavailable_form_card(name, first_id, unreadable));
                }
            }
            if reasons.is_empty() {
                return Err(McpError::invalid_params(
                    format!("Form {name} not found in selected source scope"),
                    None,
                ));
            }
            let reason_root_id = selected_root_id
                .or_else(|| {
                    composition
                        .inspection_reasons()
                        .last()
                        .and_then(|(_, origin, _)| origin.strip_suffix(&origin_suffix))
                        .map(str::to_owned)
                })
                .unwrap_or(fallback_root_id);
            return Ok(unavailable_form_card(name, &reason_root_id, reasons));
        };
        let effective_root_id = selected_root_id
            .or_else(|| {
                view.origins
                    .last()
                    .and_then(|origin| origin.strip_suffix(&origin_suffix))
                    .map(str::to_owned)
            })
            .unwrap_or(fallback_root_id);
        if view.parameters.is_none() {
            reasons.push(json!({"code":"form_parameters_unread","path":"/object/form/parameters"}));
        }
        if view.attributes.is_none() {
            reasons.push(json!({"code":"form_attributes_unread","path":"/object/form/attributes"}));
        }
        for (index, parameter) in view.parameters.as_deref().unwrap_or_default().iter().enumerate()
        {
            let path = format!("/object/form/parameters/{index}/attr_type");
            if let Some(ty) = &parameter.attr_type {
                let mut type_reasons = Vec::new();
                collect_type_reasons(ty, &path, &mut type_reasons);
                reasons.extend(
                    type_reasons.into_iter().map(|(path, code)| json!({"code":code,"path":path})),
                );
            } else {
                reasons.push(json!({"code":"parameter_type_unread","path":path}));
            }
        }
        for (index, attribute) in view.attributes.as_deref().unwrap_or_default().iter().enumerate()
        {
            let path = format!("/object/form/attributes/{index}/attr_type");
            if let Some(ty) = &attribute.attr_type {
                let mut type_reasons = Vec::new();
                collect_type_reasons(ty, &path, &mut type_reasons);
                reasons.extend(
                    type_reasons.into_iter().map(|(path, code)| json!({"code":code,"path":path})),
                );
            } else {
                reasons.push(json!({"code":"attribute_type_unread","path":path}));
            }
        }
        let mut text = format!(
            "# Форма: {name}\n\nТип: {}\nUUID: {}\n",
            view.form_type,
            if identity.uuid.is_nil() {
                "недоступен".into()
            } else {
                identity.uuid.to_string()
            }
        );
        text.push_str("\n## Параметры формы\n");
        match &view.parameters {
            None => text.push_str("unknown\n"),
            Some(parameters) => {
                for parameter in parameters {
                    let _ = writeln!(
                        text,
                        "- {}: {} [{}]",
                        parameter.name,
                        parameter
                            .attr_type
                            .as_ref()
                            .map(format_source_type)
                            .unwrap_or_else(|| "unknown".into()),
                        parameter.origin
                    );
                }
            }
        };
        text.push_str("\n## Реквизиты формы\n");
        match &view.attributes {
            None => text.push_str("unknown\n"),
            Some(attributes) => {
                for attribute in attributes {
                    let _ = writeln!(
                        text,
                        "- {}: {} [{}]\n  Choice/fill: {}",
                        attribute.path.join("."),
                        attribute
                            .attr_type
                            .as_ref()
                            .map(format_source_type)
                            .unwrap_or_else(|| "unknown".into()),
                        attribute.type_origin.as_deref().unwrap_or("unknown"),
                        json!(attribute.properties)
                    );
                }
            }
        }
        text.push_str("\n## Элементы формы\n");
        for element in &view.elements {
            let _ = writeln!(
                text,
                "- {} ({}, id={}, parent={:?}, page={:?}) DataPath={} [{}]",
                element.name,
                element.kind,
                element.id,
                element.parent_id,
                element.page,
                element.data_path.as_deref().unwrap_or("unknown"),
                element.origin
            );
            let _ = writeln!(text, "  Choice/fill: {}", json!(element.properties));
        }
        text.push_str("\n## Привязки\n");
        for binding in &view.bindings {
            let _ = writeln!(
                text,
                "- {} {:?}.{} → {} ({}) [{}]",
                binding.owner_kind,
                binding.owner,
                binding.event,
                binding.procedure,
                binding.call_type.as_deref().unwrap_or("normal"),
                binding.origin
            );
        }
        if !reasons.is_empty() {
            let _ = writeln!(text, "\nПолнота: partial; {}", json!(reasons));
        }
        return Ok(card(
            text,
            json!({"name":name,"identity":identity,"form":view,"root_id":effective_root_id}),
            reasons,
        ));
    }
}

fn listing_for_owner(
    db: &ide::RootDatabaseImpl,
    roots: &[(String, std::path::PathBuf)],
    container: &str,
    category: &str,
    object_type: &str,
    object_name: Option<&str>,
) -> Result<CallToolResult, McpError> {
    let mut objects = Vec::new();
    let mut reasons = Vec::new();
    let mut text = format!("# {category}\n\n");
    for (label, root) in roots {
        let (names, incomplete) = db.inspection_names_with_status(root, container);
        for name in names {
            let _ = writeln!(text, "- {name} [{label}]");
            objects.push(json!({"name":name,"root_id":label}));
        }
        if let Some(code) = incomplete {
            reasons.push(json!({"code":code,"origin":format!("{label}:{container}")}));
        }
    }
    if objects.is_empty() && reasons.is_empty() {
        if let Some(owner) = object_name {
            if disk_probe::owner_exists_in_roots(db, roots, object_type, owner, container)
                == Some(false)
            {
                return Err(McpError::invalid_params(
                    format!(
                        "Объект {object_type}.{owner} не найден в выбранной области метаданных"
                    ),
                    None,
                ));
            }
        }
    }
    Ok(card(text, json!({"name":category,"items":objects}), reasons))
}

#[cfg(test)]
pub fn template_from_db(
    db: &ide::RootDatabaseImpl,
    root_id: Option<&str>,
    object_type: &str,
    object_name: Option<&str>,
    template_name: Option<&str>,
) -> Result<CallToolResult, McpError> {
    template_from_db_in(db, None, root_id, None, object_type, object_name, template_name)
}

pub(crate) fn template_from_db_in(
    db: &ide::RootDatabaseImpl,
    workspace_roots: Option<&bsl_search::WorkspaceRoots>,
    root_id: Option<&str>,
    exact_path: Option<&std::path::Path>,
    object_type: &str,
    object_name: Option<&str>,
    template_name: Option<&str>,
) -> Result<CallToolResult, McpError> {
    let container = container(object_type, object_name, false)?;
    let Some(name) = template_name else {
        let roots = disk_probe::resolve_inspection_roots_for_listing(
            db,
            workspace_roots,
            root_id,
            exact_path,
            object_type,
            object_name,
        )?;
        return listing_for_owner(db, &roots, &container, "templates", object_type, object_name);
    };
    let name = segment(name)?;
    let scope = disk_probe::resolve_inspection_roots_for_named_item(
        db,
        workspace_roots,
        root_id,
        exact_path,
        object_type,
        object_name,
    )?;
    let (mut roots, mut try_extensions, mut extra_unreadable) = match scope {
        disk_probe::NamedInspectionScope::Roots { roots, try_extensions_on_miss } => {
            (roots, try_extensions_on_miss, Vec::new())
        }
        disk_probe::NamedInspectionScope::ExtensionsOnly => {
            let lookup =
                disk_probe::find_extension_declaring(db, workspace_roots, &container, name, false)?;
            let unreadable = unreadable_extension_reasons(&container, &lookup.unreadable);
            let Some((id, path)) = lookup.sole else {
                if !unreadable.is_empty() {
                    return Ok(card(
                        format!("# Макет: {name}\n\nСодержимое недоступно."),
                        json!({"name": name, "content": null}),
                        unreadable,
                    ));
                }
                return Err(McpError::invalid_params(
                    format!("Template {name} not found in selected source scope"),
                    None,
                ));
            };
            let ext_roots = disk_probe::resolve_declaring_extension_roots(
                db,
                workspace_roots,
                &id,
                &path,
                &lookup.unreadable,
            )?;
            (ext_roots, false, unreadable)
        }
    };
    type TemplateCard = (String, Value, Vec<Value>);
    let container_aliases = inspection_container_aliases(&container);
    let template_kind =
        if is_common_templates_container(&container) { "CommonTemplate" } else { "Template" };
    loop {
        let mut result: Option<TemplateCard> = None;
        let mut proved: Option<(InspectionIdentity, TemplateCard)> = None;
        let mut extra_reasons = std::mem::take(&mut extra_unreadable);
        for (label, root) in &roots {
            let is_extension = db.is_extension_root(root);
            let active_format = db.inspection_root_format(root);
            let root_layouts: Vec<(String, bsl_metadata::source_layout::TemplateInspectionPaths)> =
                container_aliases
                    .iter()
                    .flat_map(|alias| {
                        template_inspection_layouts_for_format(alias, name, active_format)
                            .into_iter()
                            .map(move |layout| (alias.clone(), layout))
                    })
                    .collect();
            let mut matched = None;
            let mut unread_descriptor = false;
            for (alias, layout) in &root_layouts {
                let expected_owner = owner_kind_and_name_for_container(alias);
                let Some(file) = db.inspection_file_id(root, &layout.descriptor.relative) else {
                    continue;
                };
                if db.file_is_unread(file) {
                    unread_descriptor = true;
                    break;
                }
                let descriptor = db.file_text_ref(file);
                if let Some(inline_name) = &layout.descriptor.inline_item {
                    match db
                        .edt_owner_inline_index(file)
                        .lookup(template_kind, inline_name, is_extension, expected_owner)
                        .map_err(|e| McpError::internal_error(e.to_string(), None))?
                    {
                        Some(id) => {
                            matched = Some((file, layout, id));
                            break;
                        }
                        None => continue,
                    }
                } else {
                    let id = if is_extension {
                        InspectionIdentity::from_extension_form_xml(descriptor, template_kind)
                    } else {
                        InspectionIdentity::from_xml(descriptor, template_kind)
                    }
                    .map_err(|e| McpError::internal_error(e.to_string(), None))?;
                    if !id.name.is_empty() && !stdx::case::eq_ignore_case(&id.name, name) {
                        return Err(McpError::internal_error(
                            format!(
                                "Template descriptor name mismatch: expected {name}, got {}",
                                id.name
                            ),
                            None,
                        ));
                    }
                    matched = Some((file, layout, id));
                    break;
                }
            }
            let origin = format!("{label}:{container}/{name}");
            if unread_descriptor {
                extra_reasons.push(json!({
                    "code": "template_descriptor_unavailable",
                    "origin": origin,
                }));
                continue;
            }
            let Some((descriptor_file, layout, mut identity)) = matched else {
                continue;
            };
            let is_adopted = identity.object_belonging == bsl_metadata::ObjectBelonging::Adopted;
            let adopts_proved =
                is_adopted && proved.as_ref().is_some_and(|(base, _)| identity.adopts(base));
            let proved_type = proved.as_ref().and_then(|(base, _)| base.template_type.as_deref());
            let same_or_inherited_type = identity.template_type.is_none()
                || identity.template_type.as_deref() == proved_type;
            if identity.template_type.is_none() && adopts_proved {
                identity.template_type = proved_type.map(str::to_owned);
            }
            let exact_base_dir = db
                .inspection_file_path(descriptor_file)
                .and_then(|path| bsl_metadata::source_layout::descriptor_base_dir(&path));
            enum TemplateContentRead {
                Text(std::sync::Arc<str>),
                Unread,
                Absent,
            }
            let read_template_content =
                |candidate_layout: &bsl_metadata::source_layout::TemplateInspectionPaths| {
                    let Some(cand) =
                        candidate_layout.content_for_type(identity.template_type.as_deref())
                    else {
                        return TemplateContentRead::Absent;
                    };
                    let id = if let Some(dir) = &exact_base_dir {
                        let Some(tail) = candidate_layout
                            .relative_to_descriptor_dir_for(cand, Some(&identity.name))
                        else {
                            return TemplateContentRead::Absent;
                        };
                        db.inspection_file_id_in_exact_dir(dir, &tail)
                    } else {
                        db.inspection_file_id(root, cand)
                    };
                    match id {
                        Some(file_id) if db.file_is_unread(file_id) => TemplateContentRead::Unread,
                        Some(file_id) => {
                            TemplateContentRead::Text(db.file_text_ref(file_id).clone())
                        }
                        None => TemplateContentRead::Absent,
                    }
                };
            let content_read = match read_template_content(layout) {
                TemplateContentRead::Absent if layout.descriptor.inline_item.is_some() => {
                    root_layouts
                        .iter()
                        .filter(|(_, sibling)| {
                            sibling.descriptor.relative == layout.descriptor.relative
                        })
                        .find_map(|(_, sibling)| match read_template_content(sibling) {
                            TemplateContentRead::Absent => None,
                            other => Some(other),
                        })
                        .unwrap_or(TemplateContentRead::Absent)
                }
                other => other,
            };
            if matches!(content_read, TemplateContentRead::Absent)
                && adopts_proved
                && same_or_inherited_type
            {
                if let Some((_, (prev_text, mut prev_obj, prev_reasons))) = proved.take() {
                    prev_obj["identity"] = json!(&identity);
                    prev_obj["origin"] = json!(&origin);
                    let inherited = (prev_text, prev_obj, prev_reasons);
                    proved = Some((identity, inherited.clone()));
                    result = Some(inherited);
                    continue;
                }
            }
            let content = match content_read {
                TemplateContentRead::Text(text) => Some(text),
                TemplateContentRead::Unread | TemplateContentRead::Absent => None,
            };
            let mut reasons = Vec::new();
            let value = match (identity.template_type.as_deref(), content) {
                (Some("DataCompositionSchema"), Some(text)) => {
                    bsl_metadata::xml_parser::content_inspection::parse_composition_inspection(
                        &text, &origin,
                    )
                    .map(|value| json!({"composition":value}))
                }
                (Some("SpreadsheetDocument"), Some(text)) => {
                    bsl_metadata::xml_parser::content_inspection::parse_spreadsheet_inspection(
                        &text, &origin,
                    )
                    .map(|value| json!({"spreadsheet":value}))
                }
                (kind, _) => {
                    reasons.push(json!({
                        "code":"template_representation_unavailable",
                        "template_type":kind,
                        "origin":origin,
                    }));
                    Ok(Value::Null)
                }
            }
            .unwrap_or_else(|error| {
                reasons.push(json!({
                    "code":"template_content_unread",
                    "detail":error.to_string(),
                    "origin":origin,
                }));
                Value::Null
            });
            if let Some(paths) =
                value.pointer("/composition/unsupported_paths").and_then(Value::as_array)
            {
                if !paths.is_empty() {
                    reasons.push(
                    json!({"code":"composition_content_unsupported","paths":paths,"origin":origin}),
                );
                }
            }
            let text = format!(
                "# Макет: {name}\n\nИсточник: {origin}\nТип: {}\n\n{}\n",
                identity.template_type.as_deref().unwrap_or("unknown"),
                serde_json::to_string_pretty(&value).unwrap_or_default()
            );
            let obj = json!({"name":name,"identity":&identity,"content":value,"origin":origin});
            let entry = (text, obj, reasons);
            if !is_adopted || adopts_proved {
                proved = Some((identity, entry.clone()));
            }
            result = Some(entry);
        }
        if let Some((text, object, mut reasons)) = result {
            reasons.extend(extra_reasons);
            return Ok(card(text, object, reasons));
        }
        if !extra_reasons.is_empty() {
            return Ok(card(
                format!("# Макет: {name}\n\nСодержимое недоступно."),
                json!({"name":name,"content":null}),
                extra_reasons,
            ));
        }
        if try_extensions {
            let lookup =
                disk_probe::find_extension_declaring(db, workspace_roots, &container, name, false)?;
            let unreadable = unreadable_extension_reasons(&container, &lookup.unreadable);
            if let Some((id, path)) = lookup.sole {
                roots = disk_probe::resolve_declaring_extension_roots(
                    db,
                    workspace_roots,
                    &id,
                    &path,
                    &lookup.unreadable,
                )?;
                try_extensions = false;
                extra_unreadable = unreadable;
                continue;
            }
            if !unreadable.is_empty() {
                return Ok(card(
                    format!("# Макет: {name}\n\nСодержимое недоступно."),
                    json!({"name": name, "content": null}),
                    unreadable,
                ));
            }
        }
        return Err(McpError::invalid_params(
            format!("Template {name} not found in selected source scope"),
            None,
        ));
    }
}

#[cfg(test)]
pub fn role_from_db(
    db: &ide::RootDatabaseImpl,
    root_id: Option<&str>,
    name: &str,
) -> Result<CallToolResult, McpError> {
    role_from_db_in(db, None, root_id, None, name)
}

pub(crate) fn role_from_db_in(
    db: &ide::RootDatabaseImpl,
    workspace_roots: Option<&bsl_search::WorkspaceRoots>,
    root_id: Option<&str>,
    exact_path: Option<&std::path::Path>,
    name: &str,
) -> Result<CallToolResult, McpError> {
    segment(name)?;
    let roots = disk_probe::resolve_inspection_roots(db, workspace_roots, root_id, exact_path)?;
    let selected =
        roots.last().ok_or_else(|| McpError::invalid_params("No metadata roots", None))?;
    let (label, root) = selected;
    let active_format = db.inspection_root_format(root);
    let (descriptor_file, layout) = inspection_container_aliases("Roles")
        .into_iter()
        .flat_map(|roles_dir| role_inspection_layouts_for_format(&roles_dir, name, active_format))
        .find_map(|layout| {
            let file = db.inspection_file_id(root, &layout.descriptor)?;
            Some((file, layout))
        })
        .ok_or_else(|| {
            McpError::invalid_params(format!("Role {name} not found in root {label}"), None)
        })?;
    if db.file_is_unread(descriptor_file) {
        return Err(McpError::internal_error(
            format!("Role {name} descriptor is unread in root {label}"),
            None,
        ));
    }
    let descriptor = db.file_text_ref(descriptor_file).clone();
    let identity = InspectionIdentity::from_xml(&descriptor, "Role")
        .map_err(|e| McpError::internal_error(e.to_string(), None))?;
    if !identity.name.is_empty() && !stdx::case::eq_ignore_case(&identity.name, name) {
        return Err(McpError::internal_error(
            format!("Role descriptor name mismatch: expected {name}, got {}", identity.name),
            None,
        ));
    }
    // The lookup ignores case, so the request's spelling is not a fact about the role.
    let name = if identity.name.is_empty() { name } else { identity.name.as_str() };
    let origin = format!("{label}:Roles/{name}");
    let mut reasons = Vec::new();
    let rights_text = db
        .inspection_file_path(descriptor_file)
        .and_then(|desc_path| bsl_metadata::source_layout::descriptor_base_dir(&desc_path))
        .and_then(|sibling_dir| {
            let tail = layout.relative_to_descriptor_dir(&layout.rights)?;
            db.inspection_file_in_exact_dir(&sibling_dir, tail)
        });
    let rights = rights_text.and_then(|text| {
        match bsl_metadata::xml_parser::content_inspection::parse_role_inspection(&text, &origin) {
            Ok(value) => Some(value),
            Err(error) => {
                reasons.push(json!({"code":"rights_unread","detail":error.to_string()}));
                None
            }
        }
    });
    if rights.is_none() && reasons.is_empty() {
        reasons.push(json!({"code":"rights_unavailable"}));
    }
    if let Some(rights) = &rights {
        if !rights.unsupported_paths.is_empty() {
            reasons.push(json!({"code":"rights_content_unsupported","paths":rights.unsupported_paths,"origin":origin}));
        }
    }
    let text = format!(
        "# Роль: {name}\n\nИсточник: {origin}\nЭто объявленные права роли.\n\n{}\n",
        serde_json::to_string_pretty(&rights).unwrap_or_default()
    );
    Ok(card(
        text,
        json!({"name":name,"identity":identity,"rights":rights,"origin":origin}),
        reasons,
    ))
}

fn card(text: String, object: Value, reasons: Vec<Value>) -> CallToolResult {
    let status = if reasons.is_empty() { "complete" } else { "partial" };
    crate::tools::response::structured_with_text(
        text,
        json!({
            "schema_version": "2",
            "source": "source",
            "object": object,
            "completeness": {"status": status, "reasons": reasons},
            "truncated": false,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use base_db::{SourceDatabase, SourceRoot, METADATA_SOURCE_ROOT};
    use bsl_metadata::inspection_sources::BinaryFingerprint;
    use vfs::{file_set::FileSet, FileId, VfsPath};

    fn database(files: &[(&str, &str)]) -> ide::RootDatabaseImpl {
        let mut db = ide::RootDatabaseImpl::new();
        db.set_all_config_paths(
            vec![
                (None, "/inspection/base".into()),
                (Some("Extension".into()), "/inspection/ext".into()),
                (Some("Other".into()), "/inspection/other".into()),
            ],
            None,
        );
        let mut set = FileSet::new();
        let mut fingerprints = Vec::new();
        for (index, (path, text)) in files.iter().enumerate() {
            if path.ends_with("Form.bin") {
                let value = serde_json::from_str::<
                    bsl_metadata::inspection_sources::BinaryFingerprint,
                >(text)
                .unwrap();
                fingerprints
                    .push((std::path::PathBuf::from(format!("/inspection/{path}")), Some(value)));
                continue;
            }
            let id = FileId::from_raw(index as u32 + 100);
            set.insert(id, VfsPath::new(std::path::PathBuf::from(format!("/inspection/{path}"))));
            db.set_file_source_root(id, METADATA_SOURCE_ROOT);
            db.set_file_text(id, text);
        }
        db.set_source_root(METADATA_SOURCE_ROOT, SourceRoot::new_metadata(set));
        if !fingerprints.is_empty() {
            db.set_ordinary_form_fingerprints(std::sync::Arc::new(fingerprints));
        }
        db
    }

    fn descriptor(kind: &str, name: &str, uuid: &str, properties: &str) -> String {
        format!("<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'><{kind} uuid='{uuid}'><Properties><Name>{name}</Name>{properties}</Properties></{kind}></MetaDataObject>")
    }

    #[test]
    fn unknown_extension_form_keeps_only_proven_content() {
        let base = descriptor(
            "CommonForm",
            "Dialog",
            "10000000-0000-0000-0000-000000000001",
            "<FormType>Managed</FormType>",
        );
        let form = "<Form xmlns='http://v8.1c.ru/8.3/xcf/logform'>
            <ChildItems><InputField name='BaseField' id='1'/></ChildItems>
            <Parameters/><Attributes/>
        </Form>";
        let fragment = form.replace("BaseField", "ExtensionField");
        for (has_base, ownership, has_base_snapshot) in [
            (true, Some("<ObjectBelonging>Unknown</ObjectBelonging>"), false),
            (false, Some("<ObjectBelonging/>"), false),
            (
                true,
                Some("<ExtendedConfigurationObject>invalid</ExtendedConfigurationObject>"),
                false,
            ),
            (true, Some(""), true),
            (true, None, false),
        ] {
            let extension = ownership.map(|ownership| {
                descriptor(
                    "CommonForm",
                    "Dialog",
                    "10000000-0000-0000-0000-000000000002",
                    &format!("<FormType>Managed</FormType>{ownership}"),
                )
            });
            let fragment = if has_base_snapshot {
                fragment.replace("</Form>", "<BaseForm/></Form>")
            } else {
                fragment.clone()
            };
            let mut files = vec![("ext/CommonForms/Dialog/Ext/Form.xml", fragment.as_str())];
            if has_base {
                files.extend([
                    ("base/CommonForms/Dialog.xml", base.as_str()),
                    ("base/CommonForms/Dialog/Ext/Form.xml", form),
                ]);
            }
            if let Some(extension) = &extension {
                files.push(("ext/CommonForms/Dialog.xml", extension));
            }
            let db = database(&files);
            let body = form_from_db(&db, Some("Extension"), "CommonForm", None, Some("Dialog"))
                .unwrap()
                .structured_content
                .unwrap();
            if has_base {
                assert_eq!(body["object"]["form"]["elements"][0]["name"], "BaseField");
                assert_eq!(body["object"]["form"]["elements"].as_array().unwrap().len(), 1);
            } else {
                assert!(body["object"]["form"].is_null());
            }
            let mut reasons = vec![json!({
                "code":"adopted_base_identity_unavailable",
                "origin":"Extension:CommonForms/Dialog"
            })];
            if extension.is_none() {
                reasons.push(json!({
                    "code":"form_descriptor_unavailable",
                    "origin":"Extension:CommonForms/Dialog"
                }));
            }
            assert_eq!(body["completeness"]["reasons"], json!(reasons));
            assert_eq!(body["completeness"]["status"], "partial");
        }
    }

    #[test]
    fn unread_extension_descriptor_without_content_is_partial() {
        let base = descriptor(
            "CommonForm",
            "Dialog",
            "10000000-0000-0000-0000-000000000001",
            "<FormType>Managed</FormType>",
        );
        let extension = base.replace("000000000001", "000000000002");
        let form = "<Form xmlns='http://v8.1c.ru/8.3/xcf/logform'>
            <ChildItems><InputField name='BaseField' id='1'/></ChildItems>
            <Parameters/><Attributes/>
        </Form>";
        let read = |has_base| {
            let mut files = vec![("ext/CommonForms/Dialog.xml", extension.as_str())];
            if has_base {
                files.extend([
                    ("base/CommonForms/Dialog.xml", base.as_str()),
                    ("base/CommonForms/Dialog/Ext/Form.xml", form),
                ]);
            }
            let mut db = database(&files);
            db.set_file_unreadable(FileId::from_raw(100));
            form_from_db(&db, Some("Extension"), "CommonForm", None, Some("Dialog"))
                .map(|result| result.structured_content.unwrap())
        };
        let with_base = read(true);
        let without_base = read(false);
        assert_eq!(
            [with_base.as_ref().ok(), without_base.as_ref().ok()]
                .map(|body| body.map(|body| &body["completeness"]["status"])),
            [Some(&json!("partial")), Some(&json!("partial"))]
        );
        let with_base = with_base.unwrap();
        let without_base = without_base.unwrap();
        assert_form_elements(&with_base, &["BaseField"]);
        assert!(without_base["object"]["form"].is_null());
        for body in [with_base, without_base] {
            let reasons = body["completeness"]["reasons"].as_array().unwrap();
            for code in ["adopted_base_identity_unavailable", "form_descriptor_unavailable"] {
                assert!(reasons.contains(&json!({
                    "code": code,
                    "origin": "Extension:CommonForms/Dialog"
                })));
            }
        }
    }

    #[test]
    fn orphan_form_fragment_cannot_supply_the_base_for_a_later_extension() {
        let extension = descriptor(
            "CommonForm",
            "Dialog",
            "10000000-0000-0000-0000-000000000002",
            concat!(
                "<FormType>Managed</FormType><ObjectBelonging>Adopted</ObjectBelonging>",
                "<ExtendedConfigurationObject>10000000-0000-0000-0000-000000000001",
                "</ExtendedConfigurationObject>"
            ),
        );
        let other = extension.replace("000000000002", "000000000003");
        let fragment = "<Form xmlns='http://v8.1c.ru/8.3/xcf/logform'>
            <BaseForm/><ChildItems><InputField name='First' id='1'/></ChildItems>
            <Parameters/><Attributes/>
        </Form>";
        let later = fragment.replace("'First' id='1'", "'Second' id='2'");
        let mut db = database(&[
            ("ext/CommonForms/Dialog.xml", &extension),
            ("ext/CommonForms/Dialog/Ext/Form.xml", fragment),
            ("other/CommonForms/Dialog.xml", &other),
            ("other/CommonForms/Dialog/Ext/Form.xml", &later),
        ]);
        let mut scope = db.workspace_configs_snapshot().as_ref().clone();
        scope.closures[2] = vec![1];
        db.set_workspace_configs_snapshot(scope);
        let read = |db: &ide::RootDatabaseImpl, root: &str| {
            form_from_db(db, Some(root), "CommonForm", None, Some("Dialog"))
                .unwrap()
                .structured_content
                .unwrap()
        };
        assert_form_elements(&read(&db, "Extension"), &["First"]);
        let body = read(&db, "Other");
        assert_form_elements(&body, &["Second"]);
        assert_eq!(
            body["completeness"]["reasons"][0],
            json!({"code":"adopted_base_identity_unavailable","origin":"Other:CommonForms/Dialog"})
        );

        db.set_file_text(
            FileId::from_raw(102),
            &descriptor(
                "CommonForm",
                "Dialog",
                "10000000-0000-0000-0000-000000000003",
                "<FormType>Managed</FormType><ObjectBelonging>Own</ObjectBelonging>",
            ),
        );
        let body = read(&db, "Other");
        assert!(body["object"]["form"].is_null());
        assert_eq!(body["completeness"]["reasons"][0]["code"], "adopted_base_identity_unavailable");
    }

    #[test]
    fn form_composition_tracks_vfs_contents_and_visible_root_chain() {
        let base = descriptor(
            "CommonForm",
            "Dialog",
            "10000000-0000-0000-0000-000000000001",
            "<FormType>Managed</FormType>",
        );
        let extension = descriptor(
            "CommonForm",
            "Dialog",
            "10000000-0000-0000-0000-000000000002",
            concat!(
                "<FormType>Managed</FormType><ObjectBelonging>Adopted</ObjectBelonging>",
                "<ExtendedConfigurationObject>10000000-0000-0000-0000-000000000001",
                "</ExtendedConfigurationObject>"
            ),
        );
        let form = "<Form xmlns='http://v8.1c.ru/8.3/xcf/logform'>
            <ChildItems><InputField name='Base' id='1'/></ChildItems>
            <Parameters/><Attributes/>
        </Form>";
        let overlay = form.replace("'Base' id='1'", "'Extension' id='2'");
        let mut db = database(&[
            ("base/CommonForms/Dialog.xml", &base),
            ("base/CommonForms/Dialog/Ext/Form.xml", form),
            ("ext/CommonForms/Dialog.xml", &extension),
            ("ext/CommonForms/Dialog/Ext/Form.xml", &overlay),
        ]);
        let read = |db: &ide::RootDatabaseImpl| {
            form_from_db(db, Some("Other"), "CommonForm", None, Some("Dialog"))
                .unwrap()
                .structured_content
                .unwrap()
        };
        assert_form_elements(&read(&db), &["Base"]);

        let mut scope = db.workspace_configs_snapshot().as_ref().clone();
        scope.closures[2] = vec![1];
        db.set_workspace_configs_snapshot(scope.clone());
        assert_form_elements(&read(&db), &["Base", "Extension"]);

        db.set_file_text(FileId::from_raw(103), &overlay.replace("Extension", "Revised"));
        assert_form_elements(&read(&db), &["Base", "Revised"]);

        db.set_file_text(
            FileId::from_raw(102),
            &descriptor(
                "CommonForm",
                "Dialog",
                "10000000-0000-0000-0000-000000000002",
                "<FormType>Managed</FormType>",
            ),
        );
        let body = read(&db);
        assert_form_elements(&body, &["Revised"]);
        assert_eq!(body["completeness"]["status"], "complete");

        let source = db.try_source_root_input(METADATA_SOURCE_ROOT).unwrap();
        let mut files = source.root(&db).file_set().clone();
        files.remove(FileId::from_raw(103));
        db.set_source_root(METADATA_SOURCE_ROOT, SourceRoot::new_metadata(files));
        let body = read(&db);
        assert!(body["object"]["form"].is_null());
        assert_eq!(body["completeness"]["reasons"][0]["code"], "form_content_unavailable");

        scope.closures[2].clear();
        db.set_workspace_configs_snapshot(scope);
        assert_form_elements(&read(&db), &["Base"]);
    }

    fn assert_form_elements(body: &Value, expected: &[&str]) {
        let elements = body["object"]["form"]["elements"].as_array().unwrap();
        assert_eq!(
            elements.iter().map(|element| element["name"].as_str().unwrap()).collect::<Vec<_>>(),
            expected
        );
    }

    #[test]
    fn form_composition_tracks_initial_and_changed_ordinary_fingerprints() {
        let descriptor = descriptor(
            "CommonForm",
            "Dialog",
            "10000000-0000-0000-0000-000000000001",
            "<FormType>Ordinary</FormType>",
        );
        let sidecar = include_str!("../../../../bsl-metadata/fixtures/inspection/ordinary.json");
        let mut db = database(&[
            ("base/CommonForms/Dialog.xml", &descriptor),
            ("base/CommonForms/Dialog/Ext/Form/Form.json", sidecar),
        ]);
        let read = |db: &ide::RootDatabaseImpl| {
            form_from_db(db, None, "CommonForm", None, Some("Dialog"))
                .unwrap()
                .structured_content
                .unwrap()
        };
        let fingerprint = |db: &mut ide::RootDatabaseImpl, hash: &str, stale| {
            db.set_ordinary_form_fingerprints(std::sync::Arc::new(vec![(
                "/inspection/base/CommonForms/Dialog/Ext/Form.bin".into(),
                Some(BinaryFingerprint { sha256: hash.repeat(64), legacy_sidecar_stale: stale }),
            )]));
        };

        assert!(read(&db)["object"]["form"].is_null());
        fingerprint(&mut db, "a", Some(true));
        assert_eq!(read(&db)["object"]["form"]["freshness"], "sha256");
        fingerprint(&mut db, "b", Some(true));
        assert!(read(&db)["object"]["form"].is_null());

        let mut legacy: Value = serde_json::from_str(sidecar).unwrap();
        legacy.as_object_mut().unwrap().remove("source");
        db.set_file_text(FileId::from_raw(101), &legacy.to_string());
        assert_eq!(
            read(&db)["completeness"]["reasons"][0],
            json!({
                "code":"form_content_unavailable",
                "origin":":CommonForms/Dialog",
                "detail":"ordinary_sidecar_stale"
            })
        );
        fingerprint(&mut db, "b", Some(false));
        assert_eq!(read(&db)["object"]["form"]["freshness"], "mtime_only");
    }

    #[test]
    fn source_form_uses_selected_root_adoption_and_current_event_slots() {
        let base = descriptor(
            "Form",
            "Dialog",
            "10000000-0000-0000-0000-000000000001",
            "<FormType>Managed</FormType>",
        );
        let ext = descriptor(
            "Form",
            "Dialog",
            "10000000-0000-0000-0000-000000000002",
            concat!(
                "<FormType>Managed</FormType><ObjectBelonging>Adopted</ObjectBelonging>",
                "<ExtendedConfigurationObject>10000000-0000-0000-0000-000000000001",
                "</ExtendedConfigurationObject>"
            ),
        );
        let db = database(&[
            ("base/Documents/Order/Forms/Dialog.xml", &base),
            (
                "base/Documents/Order/Forms/Dialog/Ext/Form.xml",
                include_str!("../../../../bsl-metadata/fixtures/inspection/managed-base.xml"),
            ),
            ("ext/Documents/Order/Forms/Dialog.xml", &ext),
            (
                "ext/Documents/Order/Forms/Dialog/Ext/Form.xml",
                include_str!("../../../../bsl-metadata/fixtures/inspection/managed.xml"),
            ),
            (
                "other/Documents/Order/Forms/Dialog/Ext/Form.xml",
                "<Form xmlns='http://v8.1c.ru/8.3/xcf/logform'>
                    <ChildItems><InputField name='Unrelated' id='55'/></ChildItems>
                </Form>",
            ),
        ]);
        let result =
            form_from_db(&db, Some("Extension"), "Document", Some("Order"), Some("Dialog"))
                .unwrap();
        let body = result.structured_content.as_ref().unwrap();
        let form = &body["object"]["form"];
        assert_eq!(form["elements"].as_array().unwrap().len(), 6);
        let elements = form["elements"].as_array().unwrap();
        assert_eq!(
            elements
                .iter()
                .map(|e| (
                    e["name"].as_str().unwrap(),
                    e["id"].as_u64().unwrap(),
                    e["parent_id"].as_u64()
                ))
                .collect::<Vec<_>>(),
            [
                ("BaseField", 10, None),
                ("Rows", 1, None),
                ("RowsBar", 2, Some(1)),
                ("Actions", 3, Some(2)),
                ("Refresh", 4, Some(3)),
                ("Partner", 5, Some(1))
            ]
        );
        let ids = elements
            .iter()
            .map(|e| e["id"].as_u64().unwrap())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(ids.len(), elements.len());
        assert_eq!(elements[2]["kind"], "AutoCommandBar");
        assert_eq!(elements[3]["kind"], "ButtonGroup");
        assert_eq!(elements[4]["kind"], "Button");
        assert_eq!(elements[0]["origin"], ":Documents/Order/Forms/Dialog");
        assert!(elements[1..]
            .iter()
            .all(|e| e["origin"] == "Extension:Documents/Order/Forms/Dialog"));
        let parameters = form["parameters"].as_array().unwrap();
        assert_eq!(
            parameters.iter().map(|p| p["name"].as_str().unwrap()).collect::<Vec<_>>(),
            ["Kind", "Inherited", "UnreadType"]
        );
        assert_eq!(parameters[0]["attr_type"], json!({"Ref":{"mdo_type":"Enum","name":"Kinds"}}));
        assert_eq!(parameters[0]["key_parameter"], true);
        assert_eq!(parameters[0]["type_origin"], "Extension:Documents/Order/Forms/Dialog");
        assert_eq!(
            parameters[1]["attr_type"],
            json!({"Ref":{"mdo_type":"Catalog","name":"Partners"}})
        );
        assert_eq!(parameters[1]["type_origin"], ":Documents/Order/Forms/Dialog");
        assert_eq!(parameters[1]["key_parameter"], false);
        assert!(parameters[2]["attr_type"].is_null());
        assert_eq!(form["attributes"].as_array().unwrap().len(), 1);
        assert_eq!(form["attributes"][0]["path"], json!(["Kind"]));
        assert_eq!(form["attributes"][0]["attr_type"], json!({"String":{"length":null}}));
        assert_eq!(body["completeness"]["status"], "partial");
        assert_eq!(body["completeness"]["reasons"][0]["code"], "parameter_type_unread");
        assert_eq!(
            body["completeness"]["reasons"][0]["path"],
            "/object/form/parameters/2/attr_type"
        );
        assert!(form["bindings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["procedure"] == "BasePrepare"
                && b["origin"] == ":Documents/Order/Forms/Dialog"));
        assert!(form["bindings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["procedure"] == "PrepareAfter" && b["call_type"] == "After"));
        assert!(!form.to_string().contains("Unrelated"));
        assert_eq!(form["elements"][0]["data_path_origin"], ":Documents/Order/Forms/Dialog");
        let text = result
            .content
            .iter()
            .filter_map(|c| c.as_text())
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("## Параметры формы\n- Kind: Перечисление.Kinds"));
        assert!(text.contains("## Реквизиты формы\n- Kind: Строка"));
        assert!(text.contains("RowsBar (AutoCommandBar, id=2, parent=Some(1)"));
        assert!(text.contains("Refresh (Button, id=4, parent=Some(3)"));
        assert!(!text.contains("HistoricalField"));
        let bounded = bound_source_response(result, 128).unwrap();
        assert!(bounded.structured_content.as_ref().unwrap()["object"].is_null());
        assert_eq!(
            bounded.structured_content.as_ref().unwrap()["completeness"]["reasons"][0]["code"],
            "output_budget"
        );
        assert!(live_result_payload_bytes(&bounded) <= 512);
        let base = form_from_db(&db, Some(""), "Document", Some("Order"), Some("Dialog")).unwrap();
        assert_eq!(base.structured_content.as_ref().unwrap()["completeness"]["status"], "complete");
        assert_eq!(
            base.structured_content.as_ref().unwrap()["object"]["form"]["parameters"][0]
                ["attr_type"],
            json!({"String":{"length":null}})
        );
        assert_eq!(
            base.structured_content.unwrap()["object"]["form"]["elements"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn form_contract_adoption_chain_retains_original_anchor_and_source_scopes() {
        let original = "10000000-0000-0000-0000-000000000001";
        let base = descriptor(
            "Form",
            "Dialog",
            original,
            "<FormType>Managed</FormType><ObjectBelonging>Own</ObjectBelonging>",
        );
        let first = descriptor(
            "Form",
            "Dialog",
            "10000000-0000-0000-0000-000000000002",
            &format!(
                "<FormType>Managed</FormType><ObjectBelonging>Adopted</ObjectBelonging>
                 <ExtendedConfigurationObject>{original}</ExtendedConfigurationObject>"
            ),
        );
        let content = |element: &str, id: u32, event: &str, procedure: &str, attribute: &str| {
            format!("<Form xmlns='http://v8.1c.ru/8.3/xcf/logform' xmlns:v8='http://v8.1c.ru/8.1/data/core' xmlns:xs='http://www.w3.org/2001/XMLSchema'><Events><Event name='{event}'>{procedure}</Event></Events><ChildItems><InputField name='{element}' id='{id}'/></ChildItems><Parameters/><Attributes><Attribute name='{attribute}' id='1'><Type><v8:Type>xs:string</v8:Type></Type></Attribute></Attributes></Form>")
        };
        let base_content =
            content("BaseField", 10, "OnCreateAtServer", "BasePrepare", "BaseAttribute");
        let first_content = content("E1Field", 11, "OnOpen", "E1Open", "E1Attribute");
        let second_content = content("E2Field", 12, "OnClose", "E2Close", "E2Attribute");
        for (belonging, target, merged) in [
            ("Adopted", Some(original), true),
            ("Own", None, false),
            ("Adopted", Some("10000000-0000-0000-0000-000000000099"), false),
        ] {
            let target = target
                .map(|target| {
                    format!("<ExtendedConfigurationObject>{target}</ExtendedConfigurationObject>")
                })
                .unwrap_or_default();
            let second = descriptor(
                "Form",
                "Dialog",
                "10000000-0000-0000-0000-000000000003",
                &format!(
                    "<FormType>Managed</FormType><ObjectBelonging>{belonging}</ObjectBelonging>
                     {target}"
                ),
            );
            let mut db = database(&[
                ("base/Documents/Order/Forms/Dialog.xml", &base),
                ("base/Documents/Order/Forms/Dialog/Ext/Form.xml", &base_content),
                ("ext/Documents/Order/Forms/Dialog.xml", &first),
                ("ext/Documents/Order/Forms/Dialog/Ext/Form.xml", &first_content),
                ("other/Documents/Order/Forms/Dialog.xml", &second),
                ("other/Documents/Order/Forms/Dialog/Ext/Form.xml", &second_content),
            ]);
            let mut scope = ide::WorkspaceConfigsSnapshot::from_paths(vec![
                (None, "/inspection/base".into()),
                (Some("E1".into()), "/inspection/ext".into()),
                (Some("E2".into()), "/inspection/other".into()),
            ]);
            scope.closures[2] = vec![1];
            db.set_workspace_configs_snapshot(scope);
            let body = form_from_db(&db, Some("E2"), "Document", Some("Order"), Some("Dialog"))
                .unwrap()
                .structured_content
                .unwrap();
            let form = &body["object"]["form"];
            assert_eq!(body["object"]["identity"]["uuid"], "10000000-0000-0000-0000-000000000003");
            let elements = form["elements"].as_array().unwrap();
            if merged {
                assert_eq!(
                    elements.iter().map(|e| e["name"].as_str().unwrap()).collect::<Vec<_>>(),
                    ["BaseField", "E1Field", "E2Field"]
                );
                assert_eq!(
                    form["attributes"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|a| a["path"][0].as_str().unwrap())
                        .collect::<Vec<_>>(),
                    ["BaseAttribute", "E1Attribute", "E2Attribute"]
                );
                assert_eq!(
                    form["origins"],
                    json!([
                        ":Documents/Order/Forms/Dialog",
                        "E1:Documents/Order/Forms/Dialog",
                        "E2:Documents/Order/Forms/Dialog"
                    ])
                );
                for (name, origin) in [
                    ("BasePrepare", ":Documents/Order/Forms/Dialog"),
                    ("E1Open", "E1:Documents/Order/Forms/Dialog"),
                    ("E2Close", "E2:Documents/Order/Forms/Dialog"),
                ] {
                    assert!(form["bindings"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|b| b["procedure"] == name && b["origin"] == origin));
                }
                assert_eq!(body["object"]["identity"]["extends"], original);
                assert_eq!(body["completeness"]["status"], "complete");
            } else {
                assert_eq!(elements.len(), 1);
                assert_eq!(elements[0]["name"], "E2Field");
                assert_eq!(form["attributes"].as_array().unwrap().len(), 1);
                assert_eq!(form["origins"], json!(["E2:Documents/Order/Forms/Dialog"]));
                assert_eq!(
                    body["completeness"]["status"],
                    if belonging == "Own" { "complete" } else { "partial" }
                );
                if belonging == "Adopted" {
                    assert!(body["completeness"]["reasons"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|r| r["code"] == "adopted_base_identity_unavailable"));
                }
            }
        }
    }

    #[test]
    fn form_contract_attribute_types_drive_completeness_without_losing_raw_types() {
        let identity = descriptor(
            "CommonForm",
            "Dialog",
            "10000000-0000-0000-0000-000000000001",
            "<FormType>Managed</FormType><ObjectBelonging>Own</ObjectBelonging>",
        );
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../bsl-metadata/fixtures/inspection/managed-attribute-types.xml"
        ));
        let db = database(&[
            ("base/CommonForms/Dialog.xml", &identity),
            ("base/CommonForms/Dialog/Ext/Form.xml", source),
        ]);
        let result = form_from_db(&db, Some(""), "CommonForm", None, Some("Dialog")).unwrap();
        let body = result.structured_content.as_ref().unwrap();
        let attributes = &body["object"]["form"]["attributes"];
        assert_eq!(
            attributes[0]["attr_type"],
            json!({"Ref":{"mdo_type":"Catalog","name":"Partners"}})
        );
        assert_eq!(attributes[1]["attr_type"], json!({"UnknownNamed":"future:Unresolved"}));
        assert_eq!(attributes[2]["attr_type"], "Unknown");
        assert!(attributes[3]["attr_type"].is_null());
        assert_eq!(
            attributes[4]["attr_type"]["Composite"]["types"],
            json!([{"String":{"length":null}},{"UnknownNamed":"future:Unresolved"}])
        );
        assert_eq!(attributes[7]["path"], json!(["Rows", "Future"]));
        assert_eq!(attributes[8]["path"], json!(["Rows", "Unstated"]));
        assert!(attributes[8]["attr_type"].is_null());
        assert_eq!(attributes[9]["path"], json!(["Rows", "Lines", "Extra"]));
        assert_eq!(attributes[9]["attr_type"], json!({"UnknownNamed":"future:Unresolved"}));
        assert_eq!(body["completeness"]["status"], "partial");
        assert_eq!(
            body["completeness"]["reasons"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| (r["path"].as_str().unwrap(), r["code"].as_str().unwrap()))
                .collect::<Vec<_>>(),
            [
                ("/object/form/attributes/1/attr_type", "unknown_technical_name"),
                ("/object/form/attributes/2/attr_type", "technical_name_unavailable"),
                ("/object/form/attributes/3/attr_type", "attribute_type_unread"),
                ("/object/form/attributes/4/attr_type", "unknown_technical_name"),
                ("/object/form/attributes/7/attr_type", "unknown_technical_name"),
                ("/object/form/attributes/8/attr_type", "attribute_type_unread"),
                ("/object/form/attributes/9/attr_type", "unknown_technical_name")
            ]
        );
        let text = result
            .content
            .iter()
            .filter_map(|c| c.as_text())
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("- Future: Не разрешён: future:Unresolved"));
        assert!(text.contains("- PartialComposite: Строка; Не разрешён: future:Unresolved"));
        assert!(text.contains("- Rows.Future: Не разрешён: future:Unresolved"));
        let known="<Form xmlns='http://v8.1c.ru/8.3/xcf/logform' xmlns:v8='http://v8.1c.ru/8.1/data/core' xmlns:cfg='http://v8.1c.ru/8.1/data/enterprise/current-config' xmlns:xs='http://www.w3.org/2001/XMLSchema'><Parameters/><Attributes><Attribute name='Partner'><Type><v8:Type>cfg:CatalogRef.Partners</v8:Type></Type></Attribute><Attribute name='Rows'><Type><v8:Type>v8:ValueTable</v8:Type></Type><Columns><Column name='Title'><Type><v8:Type>xs:string</v8:Type></Type></Column></Columns></Attribute></Attributes></Form>";
        let db = database(&[
            ("base/CommonForms/Dialog.xml", &identity),
            ("base/CommonForms/Dialog/Ext/Form.xml", known),
        ]);
        let known = form_from_db(&db, Some(""), "CommonForm", None, Some("Dialog"))
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(known["completeness"]["status"], "complete");
        assert_eq!(known["object"]["form"]["attributes"].as_array().unwrap().len(), 3);
        assert_eq!(known["object"]["form"]["attributes"][2]["path"], json!(["Rows", "Title"]));
    }

    #[test]
    fn source_form_parameter_technical_types_are_complete_only_when_known() {
        let identity = descriptor(
            "CommonForm",
            "Dialog",
            "10000000-0000-0000-0000-000000000001",
            "<FormType>Managed</FormType>",
        );
        let db = database(&[
            ("base/CommonForms/Dialog.xml", &identity),
            (
                "base/CommonForms/Dialog/Ext/Form.xml",
                include_str!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../bsl-metadata/fixtures/inspection/managed-parameter-types.xml"
                )),
            ),
        ]);
        let result = form_from_db(&db, Some(""), "CommonForm", None, Some("Dialog")).unwrap();
        let body = result.structured_content.as_ref().unwrap();
        let parameters = &body["object"]["form"]["parameters"];
        assert_eq!(
            parameters[0]["attr_type"],
            json!({"Ref":{"mdo_type":"Catalog","name":"Partners"}})
        );
        assert_eq!(parameters[1]["attr_type"], json!({"UnknownNamed":"future:Unresolved"}));
        assert_eq!(parameters[2]["attr_type"], "Unknown");
        assert_eq!(
            parameters[3]["attr_type"]["Composite"]["types"],
            json!([{"String":{"length":null}},{"Ref":{"mdo_type":"Catalog","name":"Partners"}}])
        );
        assert_eq!(
            parameters[4]["attr_type"]["Composite"]["types"][1],
            json!({"UnknownNamed":"future:Unresolved"})
        );
        assert!(parameters[5]["attr_type"].is_null());
        assert_eq!(
            body["object"]["form"]["attributes"][0]["attr_type"],
            json!({"String":{"length":null}})
        );
        let reasons = body["completeness"]["reasons"].as_array().unwrap();
        assert_eq!(
            reasons
                .iter()
                .map(|r| (r["path"].as_str().unwrap(), r["code"].as_str().unwrap()))
                .collect::<Vec<_>>(),
            [
                ("/object/form/parameters/1/attr_type", "unknown_technical_name"),
                ("/object/form/parameters/2/attr_type", "technical_name_unavailable"),
                ("/object/form/parameters/4/attr_type", "unknown_technical_name"),
                ("/object/form/parameters/5/attr_type", "parameter_type_unread")
            ]
        );
        assert_eq!(body["completeness"]["status"], "partial");
        let text = result
            .content
            .iter()
            .filter_map(|c| c.as_text())
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("- Partner: Справочник.Partners"));
        assert!(
            text.contains("- Future: Не разрешён: future:Unresolved (technical_name_unavailable)")
        );
        assert!(text.contains("- KnownComposite: Строка; Справочник.Partners"));
        assert!(text.contains("- PartialComposite: Строка; Не разрешён: future:Unresolved (technical_name_unavailable)"));
    }

    #[test]
    fn source_form_missing_and_empty_sections_remain_distinct() {
        let identity = descriptor(
            "CommonForm",
            "Dialog",
            "10000000-0000-0000-0000-000000000001",
            "<FormType>Managed</FormType>",
        );
        for (content, missing) in [
            ("<Form xmlns='http://v8.1c.ru/8.3/xcf/logform'/>", true),
            (
                "<Form xmlns='http://v8.1c.ru/8.3/xcf/logform'><Parameters/><Attributes/></Form>",
                false,
            ),
        ] {
            let db = database(&[
                ("base/CommonForms/Dialog.xml", &identity),
                ("base/CommonForms/Dialog/Ext/Form.xml", content),
            ]);
            let result = form_from_db(&db, Some(""), "CommonForm", None, Some("Dialog")).unwrap();
            let body = result.structured_content.as_ref().unwrap();
            let form = &body["object"]["form"];
            assert_eq!(form["parameters"].is_null(), missing);
            assert_eq!(form["attributes"].is_null(), missing);
            assert_eq!(
                body["completeness"]["status"],
                if missing { "partial" } else { "complete" }
            );
            let text = result
                .content
                .iter()
                .filter_map(|c| c.as_text())
                .map(|c| c.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            if missing {
                assert_eq!(
                    body["completeness"]["reasons"],
                    json!([{"code":"form_parameters_unread","path":"/object/form/parameters"},{"code":"form_attributes_unread","path":"/object/form/attributes"}])
                );
                assert!(text.contains("## Параметры формы\nunknown"));
                assert!(text.contains("## Реквизиты формы\nunknown"));
            } else {
                assert_eq!(form["parameters"], json!([]));
                assert_eq!(form["attributes"], json!([]));
                assert!(!text.contains("unknown"));
            }
        }
    }

    #[test]
    fn source_form_mismatched_base_and_missing_representation_are_explicit() {
        let ext = descriptor(
            "Form",
            "Dialog",
            "10000000-0000-0000-0000-000000000002",
            concat!(
                "<FormType>Managed</FormType><ObjectBelonging>Adopted</ObjectBelonging>",
                "<ExtendedConfigurationObject>10000000-0000-0000-0000-000000000099",
                "</ExtendedConfigurationObject>"
            ),
        );
        let ordinary = descriptor(
            "Form",
            "Legacy",
            "10000000-0000-0000-0000-000000000003",
            "<FormType>Ordinary</FormType>",
        );
        let db = database(&[
            ("ext/Documents/Order/Forms/Dialog.xml", &ext),
            (
                "ext/Documents/Order/Forms/Dialog/Ext/Form.xml",
                "<Form xmlns='http://v8.1c.ru/8.3/xcf/logform'/>",
            ),
            ("base/Documents/Order/Forms/Legacy.xml", &ordinary),
        ]);
        let body = form_from_db(&db, Some("Extension"), "Document", Some("Order"), Some("Dialog"))
            .unwrap()
            .structured_content
            .unwrap();
        assert!(body["completeness"]["reasons"]
            .to_string()
            .contains("adopted_base_identity_unavailable"));
        let body = form_from_db(&db, Some(""), "Document", Some("Order"), Some("Legacy"))
            .unwrap()
            .structured_content
            .unwrap();
        assert!(body["object"]["form"].is_null());
        assert_eq!(body["completeness"]["status"], "partial");
    }

    #[test]
    fn declared_managed_form_requires_managed_representation() {
        let identity = descriptor(
            "Form",
            "Dialog",
            "10000000-0000-0000-0000-000000000004",
            "<FormType>Managed</FormType>",
        );
        let source = ("base/Documents/Order/Forms/Dialog.xml", identity.as_str());
        let ordinary = (
            "base/Documents/Order/Forms/Dialog/Ext/Form/Form.json",
            r#"{"schema":2,"form":{"name":"Dialog"},"controls":[]}"#,
        );
        for files in [vec![source], vec![source, ordinary]] {
            let db = database(&files);
            let body = form_from_db(&db, Some(""), "Document", Some("Order"), Some("Dialog"))
                .unwrap()
                .structured_content
                .unwrap();
            assert!(body["object"]["form"].is_null());
            assert_eq!(body["completeness"]["status"], "partial");
            assert_eq!(
                body["completeness"]["reasons"][0]["detail"],
                "managed_representation_unavailable"
            );
        }
    }

    #[test]
    fn source_ordinary_form_preserves_pages_and_requires_matching_hash() {
        let identity = descriptor(
            "Form",
            "Dialog",
            "10000000-0000-0000-0000-000000000003",
            "<FormType>Ordinary</FormType>",
        );
        let fingerprint = json!({"sha256":"a".repeat(64),"legacy_sidecar_stale":false}).to_string();
        let db = database(&[
            ("base/Documents/Order/Forms/Dialog.xml", &identity),
            (
                "base/Documents/Order/Forms/Dialog/Ext/Form/Form.json",
                include_str!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../bsl-metadata/fixtures/inspection/ordinary.json"
                )),
            ),
            ("base/Documents/Order/Forms/Dialog/Ext/Form.bin", &fingerprint),
        ]);
        let body = form_from_db(&db, None, "Document", Some("Order"), Some("Dialog"))
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(body["object"]["form"]["form_type"], "Ordinary");
        assert_eq!(body["object"]["form"]["pages"], json!(["Main", "Details"]));
        assert_eq!(body["object"]["form"]["elements"][1]["data_path"], "Document");
        assert_eq!(body["object"]["form"]["freshness"], "sha256");
        assert_eq!(body["completeness"]["status"], "partial");

        let identity = descriptor(
            "Form",
            "ФормаОбычнаяСОписанием",
            "10000000-0000-0000-0000-000000000003",
            "<FormType>Ordinary</FormType>",
        );
        let mut source: Value = serde_json::from_str(include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../bsl-metadata/fixtures/designer/Catalogs/Справочник1/Forms/ФормаОбычнаяСОписанием/Ext/Form/Form.json"))).unwrap();
        source["controls"].as_array_mut().unwrap().last_mut().unwrap()["handlers"] =
            json!({"ПриОткрытии":"БезымянныйПриОткрытии"});
        source["controls"].as_array_mut().unwrap().push(json!({"kind":"list","id":22,"name":"Список","columns":[{"name":"Код","handlers":{"ПриИзменении":"КодПриИзменении","Пустое":""}}]}));
        source["form"]["boundHandlers"]
            .as_array_mut()
            .unwrap()
            .extend(["КодПриИзменении", "БезымянныйПриОткрытии"].map(|name| json!(name)));
        let source = source.to_string();
        let db = database(&[
            ("base/Catalogs/Справочник1/Forms/ФормаОбычнаяСОписанием.xml", &identity),
            ("base/Catalogs/Справочник1/Forms/ФормаОбычнаяСОписанием/Ext/Form/Form.json", &source),
        ]);
        let result = form_from_db(
            &db,
            Some(""),
            "Catalog",
            Some("Справочник1"),
            Some("ФормаОбычнаяСОписанием"),
        )
        .unwrap();
        let body = result.structured_content.as_ref().unwrap();
        let bindings = body["object"]["form"]["bindings"].as_array().unwrap();
        let flat = bindings
            .iter()
            .filter(|b| b["procedure"] == "ДействияФормыВыполнить")
            .collect::<Vec<_>>();
        assert_eq!(flat.len(), 1);
        assert_eq!(flat[0]["event"], "Привязка");
        assert_eq!(flat[0]["owner_kind"], "unknown");
        assert!(flat[0]["owner"].is_null());
        assert!(flat[0]["call_type"].is_null());
        assert_eq!(flat[0]["origin"], ":Catalogs/Справочник1/Forms/ФормаОбычнаяСОписанием");
        assert_eq!(bindings.iter().filter(|b| b["procedure"] == "ПриОткрытии").count(), 1);
        assert_eq!(bindings.len(), 5);
        let column = bindings.iter().find(|b| b["procedure"] == "КодПриИзменении").unwrap();
        assert_eq!(column["owner_kind"], "column");
        assert_eq!(column["owner"], "Список.Код");
        assert_eq!(column["event"], "ПриИзменении");
        let nameless = bindings.iter().find(|b| b["procedure"] == "БезымянныйПриОткрытии").unwrap();
        assert_eq!(nameless["owner_kind"], "unknown");
        assert!(nameless["owner"].is_null());
        assert_eq!(nameless["event"], "ПриОткрытии");
        let text = result
            .content
            .iter()
            .filter_map(|c| c.as_text())
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Привязка → ДействияФормыВыполнить"));
        assert!(text.contains("ПриИзменении → КодПриИзменении"));
    }

    /// A filter criterion and a settings storage own forms like any other object, though neither
    /// has a metadata type of its own.
    #[test]
    fn a_filter_criterion_and_a_settings_storage_answer_for_their_forms() {
        let form = descriptor(
            "Form",
            "Dialog",
            "10000000-0000-0000-0000-000000000021",
            "<FormType>Managed</FormType>",
        );
        let content = "<Form xmlns='http://v8.1c.ru/8.3/xcf/logform'>
            <ChildItems><InputField name='Period' id='1'/></ChildItems>
            <Parameters/><Attributes/>
        </Form>";
        for (kind, alias, dir) in [
            ("FilterCriterion", "КритерийОтбора", "FilterCriteria"),
            ("SettingsStorage", "ХранилищеНастроек", "SettingsStorages"),
        ] {
            let owner = descriptor(kind, "Owner", "10000000-0000-0000-0000-000000000022", "");
            let empty_owner = descriptor(kind, "Empty", "10000000-0000-0000-0000-000000000023", "");
            let header = format!(
                "<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'>\
                 <Configuration uuid='10000000-0000-0000-0000-000000000001'>\
                 <Properties><Name>Test</Name></Properties>\
                 <ChildObjects><{kind}>DeclaredOnly</{kind}></ChildObjects>\
                 </Configuration></MetaDataObject>"
            );
            let mut db = database(&[
                ("base/Configuration.xml", &header),
                (&format!("base/{dir}/Owner.xml"), &owner),
                (&format!("base/{dir}/Owner/Forms/Dialog.xml"), &form),
                (&format!("base/{dir}/Owner/Forms/Dialog/Ext/Form.xml"), content),
                (&format!("base/{dir}/Empty.xml"), &empty_owner),
            ]);
            db.set_metadata_listing("/inspection/base", Default::default());
            for spelling in [kind, alias] {
                let read = |owner, form| form_from_db(&db, Some(""), spelling, Some(owner), form);
                let list = read("Owner", None).unwrap().structured_content.unwrap();
                assert_eq!(list["object"]["items"][0]["name"], "Dialog", "{spelling}");
                let card = read("Owner", Some("Dialog")).unwrap().structured_content.unwrap();
                assert_form_elements(&card, &["Period"]);

                // Descriptor-only owner with no child form/template files is still recognized.
                let empty_forms = read("Empty", None).unwrap().structured_content.unwrap();
                assert_eq!(empty_forms["object"]["items"], json!([]), "{spelling}");
                let empty_templates =
                    template_from_db(&db, Some(""), spelling, Some("Empty"), None)
                        .unwrap()
                        .structured_content
                        .unwrap();
                assert_eq!(empty_templates["object"]["items"], json!([]), "{spelling}");

                // Owner declared in Configuration.xml header is recognized even without its file.
                let declared_forms =
                    read("DeclaredOnly", None).unwrap().structured_content.unwrap();
                assert_eq!(declared_forms["object"]["items"], json!([]), "{spelling}");

                let missing = read("Absent", None).unwrap_err();
                assert!(missing.message.contains(&format!("{spelling}.Absent")), "{missing:?}");
                let templates =
                    template_from_db(&db, Some(""), spelling, Some("Owner"), None).unwrap();
                assert_eq!(templates.structured_content.unwrap()["object"]["items"], json!([]));
            }
        }

        let refused = form_from_db(&database(&[]), Some(""), "Роль", Some("Admin"), None);
        assert!(refused.unwrap_err().message.contains("Роль"));
    }

    /// A list that leaves the extensions out looks complete, and a form known only to an
    /// extension could not be opened without guessing which one it is.
    #[test]
    fn a_request_without_a_root_reaches_forms_and_templates_of_extensions() {
        let uuid = "10000000-0000-0000-0000-000000000031";
        let form = |name| descriptor("Form", name, uuid, "<FormType>Managed</FormType>");
        let template =
            |name| descriptor("Template", name, uuid, "<TemplateType>TextDocument</TemplateType>");
        let content = |field: &str| {
            format!(
                "<Form xmlns='http://v8.1c.ru/8.3/xcf/logform'>
                    <ChildItems><InputField name='{field}' id='1'/></ChildItems>
                    <Parameters/><Attributes/>
                </Form>"
            )
        };
        let mut files = Vec::new();
        for (root, name) in [
            ("base", "Main"),
            ("ext", "Main"),
            ("ext", "Added"),
            ("ext", "Shared"),
            ("other", "Shared"),
        ] {
            let owner = format!("{root}/Catalogs/Goods");
            files.push((format!("{owner}/Forms/{name}.xml"), form(name)));
            files.push((format!("{owner}/Forms/{name}/Ext/Form.xml"), content(root)));
            files.push((format!("{owner}/Templates/{name}.xml"), template(name)));
        }
        let files: Vec<_> = files.iter().map(|(path, text)| (&**path, &**text)).collect();
        let db = database(&files);

        for read in [form_from_db, template_from_db] {
            let ask = |root, name| {
                read(&db, root, "Catalog", Some("Goods"), name)
                    .map(|answer| answer.structured_content.unwrap())
            };
            let listed = |root| {
                let body = ask(root, None).unwrap();
                let rows = body["object"]["items"].as_array().unwrap().iter();
                let text = |value: &Value| value.as_str().unwrap().to_owned();
                let mut rows: Vec<_> =
                    rows.map(|row| (text(&row["root_id"]), text(&row["name"]))).collect();
                rows.sort();
                rows
            };
            let row = |root: &str, name: &str| (root.to_owned(), name.to_owned());
            assert_eq!(listed(Some("")), [row("", "Main")]);
            assert_eq!(
                listed(None),
                [
                    row("", "Main"),
                    row("Extension", "Added"),
                    row("Extension", "Main"),
                    row("Extension", "Shared"),
                    row("Other", "Shared"),
                ]
            );

            assert_eq!(ask(None, Some("Main")).unwrap(), ask(Some(""), Some("Main")).unwrap());
            assert_eq!(
                ask(None, Some("added")).unwrap(),
                ask(Some("Extension"), Some("added")).unwrap()
            );
            assert!(ask(Some(""), Some("Added")).is_err());
            assert!(ask(None, Some("Absent")).is_err());

            let several = ask(None, Some("Shared")).unwrap_err();
            assert!(several.message.contains("\"Extension\", \"Other\""), "{several:?}");
        }
    }

    #[test]
    fn extension_only_workspace_without_base_reaches_forms_and_templates_without_root() {
        let uuid = "10000000-0000-0000-0000-000000000031";
        let form = |name| descriptor("Form", name, uuid, "<FormType>Managed</FormType>");
        let template =
            |name| descriptor("Template", name, uuid, "<TemplateType>TextDocument</TemplateType>");
        let content = |field: &str| {
            format!(
                "<Form xmlns='http://v8.1c.ru/8.3/xcf/logform'>
                    <ChildItems><InputField name='{field}' id='1'/></ChildItems>
                    <Parameters/><Attributes/>
                </Form>"
            )
        };
        let mut files = Vec::new();
        for (root, name) in [("ext", "Added"), ("ext", "Shared"), ("other", "Shared")] {
            let owner = format!("{root}/Catalogs/Goods");
            files.push((format!("{owner}/Forms/{name}.xml"), form(name)));
            files.push((format!("{owner}/Forms/{name}/Ext/Form.xml"), content(root)));
            files.push((format!("{owner}/Templates/{name}.xml"), template(name)));
        }
        let refs: Vec<_> = files.iter().map(|(p, t)| (&**p, &**t)).collect();
        let mut db = database(&refs);
        db.set_all_config_paths(
            vec![
                (Some("Extension".into()), "/inspection/ext".into()),
                (Some("Other".into()), "/inspection/other".into()),
            ],
            None,
        );

        for read in [form_from_db, template_from_db] {
            let ask = |root, name| {
                read(&db, root, "Catalog", Some("Goods"), name)
                    .map(|answer| answer.structured_content.unwrap())
            };
            let listed = ask(None, None).unwrap();
            let mut rows: Vec<_> = listed["object"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| {
                    (
                        row["root_id"].as_str().unwrap().to_owned(),
                        row["name"].as_str().unwrap().to_owned(),
                    )
                })
                .collect();
            rows.sort();
            assert_eq!(
                rows,
                [
                    ("Extension".into(), "Added".into()),
                    ("Extension".into(), "Shared".into()),
                    ("Other".into(), "Shared".into()),
                ]
            );
            assert_eq!(
                ask(None, Some("Added")).unwrap(),
                ask(Some("Extension"), Some("Added")).unwrap()
            );
            let several = ask(None, Some("Shared")).unwrap_err();
            assert!(several.message.contains("\"Extension\", \"Other\""), "{several:?}");
            assert!(ask(None, Some("Absent")).is_err());
        }
    }

    #[test]
    fn no_root_lookup_uses_nfc_point_presence_and_preserves_edt_incomplete_status() {
        // NFD filename in Extension collides with NFC filename in Other.
        let a = descriptor(
            "Template",
            "Отчёт",
            "10000000-0000-0000-0000-000000000031",
            "<TemplateType>TextDocument</TemplateType>",
        );
        let b = a.replace("000000000031", "000000000032");
        let db_nfc = database(&[
            ("ext/Catalogs/Goods/Templates/Отче\u{308}т.xml", &a),
            ("other/Catalogs/Goods/Templates/Отчёт.xml", &b),
        ]);
        assert!(template_from_db(
            &db_nfc,
            Some("Extension"),
            "Catalog",
            Some("Goods"),
            Some("Отчёт")
        )
        .is_ok());
        assert!(template_from_db(&db_nfc, Some("Other"), "Catalog", Some("Goods"), Some("Отчёт"))
            .is_ok());
        let collision =
            template_from_db(&db_nfc, None, "Catalog", Some("Goods"), Some("Отчёт")).unwrap_err();
        assert!(collision.message.contains("\"Extension\", \"Other\""), "{collision:?}");

        // EDT extension with unread owner `.mdo`: 0 other declaring extensions yields partial
        // (`owner_descriptor_unread`), not `not found`; 1 other declaring extension yields that
        // card marked `partial` with `owner_descriptor_unread`.
        let base_cfg = "<m:Configuration xmlns:m='http://g5.1c.ru/v8/dt/metadata/mdclass'><name>Base</name></m:Configuration>";
        let ext_cfg = "<m:Configuration xmlns:m='http://g5.1c.ru/v8/dt/metadata/mdclass'><name>Ext</name></m:Configuration>";
        let other_cfg = "<m:Configuration xmlns:m='http://g5.1c.ru/v8/dt/metadata/mdclass'><name>Other</name></m:Configuration>";
        let base_owner = "<mdclass:Catalog xmlns:mdclass='http://g5.1c.ru/v8/dt/metadata/mdclass' uuid='10000000-0000-0000-0000-000000000040'><name>Goods</name></mdclass:Catalog>";
        let ext_owner = "<mdclass:Catalog xmlns:mdclass='http://g5.1c.ru/v8/dt/metadata/mdclass' uuid='10000000-0000-0000-0000-000000000090'><name>Goods</name><forms uuid='10000000-0000-0000-0000-000000000091'><name>Dialog</name></forms></mdclass:Catalog>";
        let other_owner = "<mdclass:Catalog xmlns:mdclass='http://g5.1c.ru/v8/dt/metadata/mdclass' uuid='10000000-0000-0000-0000-000000000092'><name>Goods</name><forms uuid='10000000-0000-0000-0000-000000000093'><name>OtherForm</name></forms><templates uuid='10000000-0000-0000-0000-000000000094'><name>OtherTpl</name><templateType>TextDocument</templateType></templates></mdclass:Catalog>";
        let other_form_xml = "<Form xmlns='http://v8.1c.ru/8.3/xcf/logform'><ChildItems/><Parameters/><Attributes/></Form>";
        let mut db_edt = database(&[
            ("base/Configuration/Configuration.mdo", base_cfg),
            ("base/Catalogs/Goods/Goods.mdo", base_owner),
            ("ext/Configuration/Configuration.mdo", ext_cfg),
            ("ext/Catalogs/Goods/Goods.mdo", ext_owner),
            ("other/Configuration/Configuration.mdo", other_cfg),
            ("other/Catalogs/Goods/Goods.mdo", other_owner),
            ("other/Catalogs/Goods/Forms/OtherForm/Form.form", other_form_xml),
        ]);
        db_edt.set_file_unreadable(FileId::from_raw(103));

        type Reader = fn(
            &ide::RootDatabaseImpl,
            Option<&str>,
            &str,
            Option<&str>,
            Option<&str>,
        ) -> Result<CallToolResult, McpError>;
        for (read, item, is_form) in [
            (form_from_db as Reader, "Dialog", true),
            (template_from_db as Reader, "Dialog", false),
        ] {
            let body = read(&db_edt, None, "Catalog", Some("Goods"), Some(item))
                .expect("unreadable extension owner must return partial, not not-found")
                .structured_content
                .unwrap();
            assert_eq!(body["completeness"]["status"], "partial", "{body}");
            if is_form {
                assert!(body["object"]["form"].is_null(), "{body}");
            } else {
                assert!(body["object"]["content"].is_null(), "{body}");
            }
            let reasons = body["completeness"]["reasons"].as_array().unwrap();
            assert!(
                reasons.iter().any(|r| r["code"] == "owner_descriptor_unread"
                    && r["origin"].as_str().is_some_and(|o| o.starts_with("Extension:"))),
                "{reasons:?}"
            );
        }

        for (read, item, expected_uuid, is_form) in [
            (form_from_db as Reader, "OtherForm", "10000000-0000-0000-0000-000000000093", true),
            (template_from_db as Reader, "OtherTpl", "10000000-0000-0000-0000-000000000094", false),
        ] {
            let body = read(&db_edt, None, "Catalog", Some("Goods"), Some(item))
                .unwrap()
                .structured_content
                .unwrap();
            assert_eq!(body["completeness"]["status"], "partial", "{body}");
            assert_eq!(body["object"]["identity"]["uuid"], expected_uuid, "{body}");
            if is_form {
                assert!(body["object"]["form"].is_object(), "{body}");
                assert_eq!(body["object"]["root_id"], "Other", "{body}");
            } else {
                assert!(
                    body["object"]["origin"].as_str().is_some_and(|o| o.starts_with("Other:")),
                    "{body}"
                );
            }
            let reasons = body["completeness"]["reasons"].as_array().unwrap();
            assert!(
                reasons.iter().any(|r| r["code"] == "owner_descriptor_unread"
                    && r["origin"].as_str().is_some_and(|o| o.starts_with("Extension:"))),
                "{reasons:?}"
            );
        }

        // Malformed `.mdo` in a dependency closure of the declaring extension must still produce
        // the declaring extension's card with `partial` completeness (not internal error).
        let mut db_dep = database(&[
            ("ext/Configuration/Configuration.mdo", ext_cfg),
            ("ext/Catalogs/Goods/Goods.mdo", "<broken>"),
            ("other/Configuration/Configuration.mdo", other_cfg),
            ("other/Catalogs/Goods/Goods.mdo", other_owner),
            ("other/Catalogs/Goods/Forms/OtherForm/Form.form", other_form_xml),
        ]);
        let mut dep_snap = ide::WorkspaceConfigsSnapshot::from_paths(vec![
            (Some("Extension".into()), "/inspection/ext".into()),
            (Some("Other".into()), "/inspection/other".into()),
        ]);
        dep_snap.closures[1] = vec![0];
        db_dep.set_workspace_configs_snapshot(dep_snap);
        for (read, item, expected_uuid) in [
            (form_from_db as Reader, "OtherForm", "10000000-0000-0000-0000-000000000093"),
            (template_from_db as Reader, "OtherTpl", "10000000-0000-0000-0000-000000000094"),
        ] {
            let body = read(&db_dep, None, "Catalog", Some("Goods"), Some(item))
                .expect("malformed dependency .mdo must degrade to partial, not internal error")
                .structured_content
                .unwrap();
            assert_eq!(body["completeness"]["status"], "partial", "{body}");
            assert_eq!(body["object"]["identity"]["uuid"], expected_uuid, "{body}");
            let reasons = body["completeness"]["reasons"].as_array().unwrap();
            assert!(
                reasons.iter().any(|r| r["code"] == "owner_descriptor_unread"
                    && r["origin"].as_str().is_some_and(|o| o.starts_with("Extension:"))),
                "{reasons:?}"
            );
        }

        // EDT extension owner `.mdo` with an unnamed sibling `<forms/>`: point lookup still finds
        // the valid named form even though `names_checked` fails on the malformed sibling.
        let sibling_bad_owner = "<mdclass:Catalog xmlns:mdclass='http://g5.1c.ru/v8/dt/metadata/mdclass' uuid='10000000-0000-0000-0000-000000000090'><name>Goods</name><forms uuid='10000000-0000-0000-0000-000000000095'/><forms uuid='10000000-0000-0000-0000-000000000091'><name>Dialog</name></forms></mdclass:Catalog>";
        let db_sibling = database(&[
            ("base/Configuration/Configuration.mdo", base_cfg),
            ("base/Catalogs/Goods/Goods.mdo", base_owner),
            ("ext/Configuration/Configuration.mdo", ext_cfg),
            ("ext/Catalogs/Goods/Goods.mdo", sibling_bad_owner),
            ("ext/Catalogs/Goods/Forms/Dialog/Form.form", other_form_xml),
        ]);
        let found = form_from_db(&db_sibling, None, "Catalog", Some("Goods"), Some("Dialog"))
            .expect("point lookup must succeed despite unnamed sibling form")
            .structured_content
            .unwrap();
        assert_eq!(found["object"]["root_id"], "Extension", "{found}");
        assert_eq!(
            found["object"]["identity"]["uuid"], "10000000-0000-0000-0000-000000000091",
            "{found}"
        );
        assert!(found["object"]["form"].is_object(), "{found}");

        // Single extension without base preserves partial descriptor-less form cards.
        let mut db_single_ext = database(&[(
            "ext/CommonForms/Dialog/Ext/Form.xml",
            "<Form xmlns='http://v8.1c.ru/8.3/xcf/logform'><ChildItems/><Parameters/><Attributes/></Form>",
        )]);
        db_single_ext
            .set_all_config_paths(vec![(Some("Extension".into()), "/inspection/ext".into())], None);
        let explicit =
            form_from_db(&db_single_ext, Some("Extension"), "CommonForm", None, Some("Dialog"))
                .unwrap()
                .structured_content
                .unwrap();
        assert_eq!(explicit["completeness"]["status"], "partial", "{explicit}");
        assert_eq!(
            form_from_db(&db_single_ext, None, "CommonForm", None, Some("Dialog"))
                .unwrap()
                .structured_content
                .unwrap(),
            explicit
        );
    }

    #[test]
    fn no_root_handles_common_items_and_isolates_external_owners() {
        let uuid = "10000000-0000-0000-0000-000000000031";
        let common_form =
            descriptor("CommonForm", "ExtCommon", uuid, "<FormType>Managed</FormType>");
        let common_tpl = descriptor(
            "CommonTemplate",
            "ExtCommonTpl",
            uuid,
            "<TemplateType>TextDocument</TemplateType>",
        );
        let form_xml = "<Form xmlns='http://v8.1c.ru/8.3/xcf/logform'><ChildItems/><Parameters/><Attributes/></Form>";
        let db = database(&[
            ("ext/CommonForms/ExtCommon.xml", &common_form),
            ("ext/CommonForms/ExtCommon/Ext/Form.xml", form_xml),
            ("ext/CommonTemplates/ExtCommonTpl.xml", &common_tpl),
        ]);

        let forms =
            form_from_db(&db, None, "CommonForm", None, None).unwrap().structured_content.unwrap();
        assert_eq!(forms["object"]["items"][0]["root_id"], "Extension");
        assert_eq!(forms["object"]["items"][0]["name"], "ExtCommon");
        let form_card = form_from_db(&db, None, "CommonForm", None, Some("ExtCommon"))
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(form_card["object"]["root_id"], "Extension");

        let tpls = template_from_db(&db, None, "CommonTemplate", None, None)
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(tpls["object"]["items"][0]["root_id"], "Extension");
        assert_eq!(tpls["object"]["items"][0]["name"], "ExtCommonTpl");
        assert!(template_from_db(&db, None, "CommonTemplate", None, Some("ExtCommonTpl")).is_ok());

        // ExternalDataProcessor must stay isolated from extension roots.
        let epf_form = descriptor("Form", "EpfForm", uuid, "<FormType>Managed</FormType>");
        let ext_form = descriptor("Form", "LeakForm", uuid, "<FormType>Managed</FormType>");
        let mut db_ext = database(&[
            ("epf/ExternalDataProcessors/Tool/Forms/EpfForm.xml", &epf_form),
            ("epf/ExternalDataProcessors/Tool/Forms/EpfForm/Ext/Form.xml", form_xml),
            ("ext/ExternalDataProcessors/Tool/Forms/LeakForm.xml", &ext_form),
        ]);
        let mut snapshot = ide::WorkspaceConfigsSnapshot::from_paths(vec![
            (None, "/inspection/base".into()),
            (Some("Extension".into()), "/inspection/ext".into()),
            (Some("ToolEpf".into()), "/inspection/epf".into()),
        ]);
        snapshot.kinds[2] =
            ide::WorkspaceRootKind::External(bsl_metadata::ExternalObjectKind::DataProcessor);
        db_ext.set_workspace_configs_snapshot(snapshot);
        let epf_list = form_from_db(&db_ext, None, "ExternalDataProcessor", Some("Tool"), None)
            .unwrap()
            .structured_content
            .unwrap();
        let names: Vec<_> = epf_list["object"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["EpfForm"]);
        assert!(form_from_db(
            &db_ext,
            None,
            "ExternalDataProcessor",
            Some("Tool"),
            Some("LeakForm")
        )
        .is_err());

        // A single extension without base or externals must not answer for ExternalDataProcessor.
        db_ext
            .set_all_config_paths(vec![(Some("Extension".into()), "/inspection/ext".into())], None);
        assert!(form_from_db(&db_ext, None, "ExternalDataProcessor", Some("Tool"), None).is_err());
        assert!(form_from_db(
            &db_ext,
            None,
            "ExternalDataProcessor",
            Some("Tool"),
            Some("LeakForm")
        )
        .is_err());
    }

    #[test]
    fn source_template_positive_composition_sheet_and_unsupported_binary() {
        let composition = descriptor(
            "Template",
            "Schema",
            "10000000-0000-0000-0000-000000000011",
            "<TemplateType>DataCompositionSchema</TemplateType>",
        );
        let spreadsheet = descriptor(
            "Template",
            "Print",
            "10000000-0000-0000-0000-000000000012",
            "<TemplateType>SpreadsheetDocument</TemplateType>",
        );
        let db = database(&[
            ("base/Reports/Report/Templates/Schema.xml", &composition),
            (
                "base/Reports/Report/Templates/Schema/Ext/Template.xml",
                include_str!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../bsl-metadata/fixtures/inspection/composition.xml"
                )),
            ),
            ("base/Reports/Report/Templates/Print.xml", &spreadsheet),
            (
                "base/Reports/Report/Templates/Print/Ext/Template.xml",
                include_str!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../bsl-metadata/fixtures/inspection/spreadsheet.xml"
                )),
            ),
            ("ext/Reports/Report/Templates/Print.xml", &spreadsheet),
            ("other/Reports/Report/Templates/Schema.xml", &composition),
            ("other/Reports/Report/Templates/Schema/Ext/Template.xml", "<foreign/>"),
        ]);
        let composition_result =
            template_from_db(&db, Some(""), "Report", Some("Report"), Some("Schema")).unwrap();
        let body = composition_result.structured_content.as_ref().unwrap();
        assert_eq!(body["source"], "source");
        assert_eq!(body["completeness"]["status"], "complete");
        assert_eq!(body["object"]["identity"]["uuid"], "10000000-0000-0000-0000-000000000011");
        let composition = &body["object"]["content"]["composition"];
        assert_eq!(composition["origin"], ":Reports/Report/Templates/Schema");
        assert_eq!(body["object"]["origin"], composition["origin"]);
        assert_eq!(composition["data_sources"][0]["children"][0]["text"], "LocalSource");
        let union = &composition["data_sets"][0];
        assert_eq!(
            union["kind"],
            "{http://v8.1c.ru/8.1/data-composition-system/schema}DataSetUnion"
        );
        let dataset = &union["data_sets"][0];
        assert_eq!(dataset["name"], "Partners");
        assert_eq!(dataset["data_source"], "LocalSource");
        assert_eq!(dataset["query"], "SELECT Ref\nFROM Catalog.Partners WHERE Code = &Code");
        assert_eq!(dataset["fields"][0]["children"][0]["text"], "Ref");
        assert_eq!(dataset["parameter_bindings"][0]["children"][1]["text"], "&Code");
        assert_eq!(composition["parameters"][0]["children"][0]["text"], "Code");
        assert_eq!(
            composition["parameters"][0]["children"][1]["children"][0]["namespace"],
            "http://v8.1c.ru/8.1/data/core"
        );
        assert_eq!(
            composition["parameters"][0]["children"][2]["attributes"]
                ["{http://www.w3.org/2001/XMLSchema-instance}type"],
            "{http://www.w3.org/2001/XMLSchema}string"
        );
        assert_eq!(composition["calculated_fields"][0]["children"][1]["text"], "Ref");
        assert_eq!(composition["settings_variants"][0]["children"][0]["text"], "Main");
        assert_eq!(
            composition["settings_variants"][0]["children"][0]["namespace"],
            "http://v8.1c.ru/8.1/data-composition-system/settings"
        );
        let sheet_result =
            template_from_db(&db, Some(""), "Report", Some("Report"), Some("Print")).unwrap();
        let body = sheet_result.structured_content.as_ref().unwrap();
        assert_eq!(body["completeness"]["status"], "complete");
        let sheet = &body["object"]["content"]["spreadsheet"];
        assert_eq!(sheet["origin"], ":Reports/Report/Templates/Print");
        assert_eq!(
            sheet["areas"][0],
            json!({"name":"Header","kind":"Rows","begin_row":0,"end_row":1,"begin_column":-1,"end_column":-1,"columns_id":null})
        );
        assert_eq!(
            sheet["parameters"][0],
            json!({"row":0,"column":3,"columns_id":null,"name":"Title","template":null,"template_parameters":[],"detail_parameter":null})
        );
        assert_eq!(sheet["parameters"][1]["row"], 0);
        assert_eq!(sheet["parameters"][1]["column"], 4);
        assert_eq!(sheet["parameters"][1]["template_parameters"], json!(["Partner", "Amount"]));
        for result in [composition_result, sheet_result] {
            let bounded = bound_source_response(result, 128).unwrap();
            let body = bounded.structured_content.as_ref().unwrap();
            assert!(body["object"].is_null());
            assert_eq!(body["truncated"], true);
            assert_eq!(body["completeness"]["reasons"][0]["code"], "output_budget");
            assert!(live_result_payload_bytes(&bounded) <= 512);
        }
        let body =
            template_from_db(&db, Some("Extension"), "Report", Some("Report"), Some("Print"))
                .unwrap()
                .structured_content
                .unwrap();
        assert!(body["object"]["content"].is_null());
        assert_eq!(body["completeness"]["status"], "partial");
        assert_eq!(
            body["completeness"]["reasons"][0]["code"],
            "template_representation_unavailable"
        );
        let malformed =
            template_from_db(&db, Some("Other"), "Report", Some("Report"), Some("Schema"))
                .unwrap()
                .structured_content
                .unwrap();
        assert!(malformed["object"]["content"].is_null());
        assert_eq!(malformed["completeness"]["status"], "partial");
        assert_eq!(malformed["completeness"]["reasons"][0]["code"], "template_content_unread");
        assert_eq!(malformed["object"]["origin"], "Other:Reports/Report/Templates/Schema");
    }

    #[test]
    fn source_spreadsheet_native_xml_keeps_coordinates_and_descriptor_identity() {
        let identity = descriptor(
            "CommonTemplate",
            "Print",
            "10000000-0000-0000-0000-000000000012",
            "<TemplateType>SpreadsheetDocument</TemplateType>",
        );
        let db = database(&[
            ("base/CommonTemplates/Print.xml", &identity),
            (
                "base/CommonTemplates/Print/Ext/Template.xml",
                include_str!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../bsl-metadata/fixtures/inspection/spreadsheet-native.xml"
                )),
            ),
        ]);
        let body = template_from_db(&db, Some(""), "CommonTemplate", None, Some("Print"))
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(body["object"]["identity"]["uuid"], "10000000-0000-0000-0000-000000000012");
        assert_eq!(body["object"]["identity"]["template_type"], "SpreadsheetDocument");
        assert_eq!(body["object"]["origin"], ":CommonTemplates/Print");
        assert_eq!(body["completeness"]["status"], "complete");
        let sheet = &body["object"]["content"]["spreadsheet"];
        assert_eq!(sheet["origin"], ":CommonTemplates/Print");
        assert_eq!(
            sheet["areas"][0],
            json!({"name":"Header","kind":"Rows","begin_row":0,"end_row":1,"begin_column":-1,"end_column":-1,"columns_id":null})
        );
        assert_eq!(sheet["parameters"].as_array().unwrap().len(), 2);
        assert_eq!(sheet["parameters"][0]["name"], "Title");
        assert_eq!(sheet["parameters"][0]["row"], 0);
        assert_eq!(sheet["parameters"][0]["column"], 3);
        assert_eq!(sheet["parameters"][1]["row"], 0);
        assert_eq!(sheet["parameters"][1]["column"], 4);
        assert_eq!(sheet["parameters"][1]["template_parameters"], json!(["Partner", "Amount"]));
        assert!(body["object"]["content"].get("form").is_none());
    }

    #[test]
    fn source_composition_retains_known_content_but_marks_unprojected_source_paths() {
        let descriptor = descriptor(
            "Template",
            "Schema",
            "10000000-0000-0000-0000-000000000011",
            "<TemplateType>DataCompositionSchema</TemplateType>",
        );
        let source = "<DataCompositionSchema xmlns='http://v8.1c.ru/8.1/data-composition-system/schema' xmlns:xsi='http://www.w3.org/2001/XMLSchema-instance'><dataSet xsi:type='DataSetQuery'><name>Known</name><query>SELECT Ref FROM Catalog.Partners</query><link><expression>UnsupportedLink</expression></link></dataSet><totalField><dataPath>Ref</dataPath></totalField></DataCompositionSchema>";
        let db = database(&[
            ("base/Reports/Report/Templates/Schema.xml", &descriptor),
            ("base/Reports/Report/Templates/Schema/Ext/Template.xml", source),
        ]);
        let body = template_from_db(&db, Some(""), "Report", Some("Report"), Some("Schema"))
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(
            body["object"]["content"]["composition"]["data_sets"][0]["query"],
            "SELECT Ref FROM Catalog.Partners"
        );
        assert_eq!(body["completeness"]["status"], "partial");
        assert_eq!(body["completeness"]["reasons"][0]["code"], "composition_content_unsupported");
        assert_eq!(body["completeness"]["reasons"][0]["paths"], json!(["/DataCompositionSchema/dataSet/{http://v8.1c.ru/8.1/data-composition-system/schema}link", "/DataCompositionSchema/{http://v8.1c.ru/8.1/data-composition-system/schema}totalField"]));
    }

    #[test]
    fn source_role_retains_rights_but_marks_unprojected_source_paths() {
        let identity = descriptor("Role", "Reader", "10000000-0000-0000-0000-000000000021", "");
        let db = database(&[("base/Roles/Reader.xml", &identity), ("base/Roles/Reader/Ext/Rights.xml", "<Rights xmlns='http://v8.1c.ru/8.2/roles'><object><name>Catalog.Partners</name><right><name>Read</name><value>true</value><unknownCondition>Ref = &amp;Other</unknownCondition></right></object><unknownSection>Unprojected</unknownSection></Rights>")]);
        let body = role_from_db(&db, Some(""), "Reader").unwrap().structured_content.unwrap();
        assert_eq!(body["object"]["rights"]["objects"][0]["rights"][0]["value"], true);
        assert_eq!(body["completeness"]["status"], "partial");
        assert_eq!(body["completeness"]["reasons"][0]["code"], "rights_content_unsupported");
        assert_eq!(
            body["completeness"]["reasons"][0]["paths"],
            json!([
                "/Rights/object/right/{http://v8.1c.ru/8.2/roles}unknownCondition",
                "/Rights/{http://v8.1c.ru/8.2/roles}unknownSection"
            ])
        );
    }

    #[test]
    fn source_roles_keep_exact_scope_rights_and_rls_with_budget() {
        let identity = descriptor("Role", "Reader", "10000000-0000-0000-0000-000000000021", "");
        let unread = descriptor("Role", "Unread", "10000000-0000-0000-0000-000000000022", "");
        let db = database(&[
            ("base/Roles/Reader.xml", &identity),
            (
                "base/Roles/Reader/Ext/Rights.xml",
                include_str!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../bsl-metadata/fixtures/inspection/rights.xml"
                )),
            ),
            ("ext/Roles/Reader.xml", &identity),
            ("ext/Roles/Reader/Ext/Rights.xml", "<Rights xmlns='http://v8.1c.ru/8.2/roles'/>"),
            ("base/Roles/Unread.xml", &unread),
            ("ext/Roles/Unread.xml", &unread),
            ("ext/Roles/Unread/Ext/Rights.xml", "<Rights/>"),
        ]);
        let result = role_from_db(&db, Some(""), "Reader").unwrap();
        let body = result.structured_content.as_ref().unwrap();
        assert_eq!(body["completeness"]["status"], "complete");
        assert_eq!(body["object"]["origin"], ":Roles/Reader");
        let rights = &body["object"]["rights"];
        assert_eq!(rights["origin"], ":Roles/Reader");
        assert_eq!(rights["set_for_new_objects"], false);
        assert!(rights["set_for_attributes_by_default"].is_null());
        assert_eq!(rights["independent_rights_of_child_objects"], true);
        assert_eq!(rights["objects"][0]["object"], "Catalog.Partners.Attribute.Secret");
        assert_eq!(rights["objects"][0]["rights"][0]["name"], "Read");
        assert_eq!(rights["objects"][0]["rights"][1]["name"], "View");
        assert_eq!(rights["objects"][0]["rights"][1]["value"], true);
        assert_eq!(
            rights["objects"][0]["rights"][1]["restrictions"][0]["children"][0]["text"],
            "Partner = &AllowedPartner"
        );
        assert_eq!(
            rights["objects"][0]["rights"][1]["restrictions"][0]["children"][1]["text"],
            "true"
        );
        assert_eq!(rights["objects"][1]["object"], "Configuration.Demo");
        assert!(rights["objects"][1]["rights"][0]["value"].is_null());
        assert_eq!(rights["restriction_templates"][0]["children"][1]["text"], "Ref IN (&Allowed)");
        assert_eq!(
            result.structured_content.as_ref().unwrap()["object"]["rights"]["objects"][0]["rights"]
                [0]["value"],
            false
        );
        assert!(result.structured_content.as_ref().unwrap()["object"]["rights"]
            .to_string()
            .contains("AllowedPartner"));
        let other =
            role_from_db(&db, Some("Extension"), "Reader").unwrap().structured_content.unwrap();
        assert!(other["object"]["rights"]["objects"].as_array().unwrap().is_empty());
        assert_eq!(other["object"]["rights"]["origin"], "Extension:Roles/Reader");
        assert!(role_from_db(&db, Some("Other"), "Reader").is_err());
        for (root, code) in [("", "rights_unavailable"), ("Extension", "rights_unread")] {
            let unread =
                role_from_db(&db, Some(root), "Unread").unwrap().structured_content.unwrap();
            assert!(unread["object"]["rights"].is_null());
            assert_eq!(unread["completeness"]["status"], "partial");
            assert_eq!(unread["completeness"]["reasons"][0]["code"], code);
        }
        let bounded = bound_source_response(result, 128).unwrap().structured_content.unwrap();
        assert!(bounded["object"].is_null());
        assert_eq!(bounded["completeness"]["reasons"][0]["code"], "output_budget");
    }

    #[test]
    fn source_role_is_named_as_the_configuration_spells_it() {
        let identity = descriptor("Role", "Товары", "10000000-0000-0000-0000-000000000021", "");
        let edt_role = r#"<mdclass:Role xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="10000000-0000-0000-0000-000000000021"><name>Товары</name></mdclass:Role>"#;
        let rights = "<Rights xmlns='http://v8.1c.ru/8.2/roles'><unknownSection/></Rights>";
        let designer = database(&[
            ("base/Roles/Товары.xml", &identity),
            ("base/Roles/Товары/Ext/Rights.xml", rights),
            ("ext/Roles/Товары.xml", &identity),
            ("ext/Roles/Товары/Ext/Rights.xml", rights),
        ]);
        let edt = database(&[
            ("base/Roles/Товары/Товары.mdo", edt_role),
            ("base/Roles/Товары/Rights.rights", rights),
        ]);
        for (db, root, origin) in [
            (&designer, "", ":Roles/Товары"),
            (&designer, "Extension", "Extension:Roles/Товары"),
            (&edt, "", ":Roles/Товары"),
        ] {
            for requested in ["Товары", "товары", "ТОВАРЫ"] {
                let result = role_from_db(db, Some(root), requested).unwrap();
                let text = &result.content[0].as_text().unwrap().text;
                assert!(text.starts_with("# Роль: Товары\n"), "{requested}: {text}");
                assert!(text.contains(&format!("Источник: {origin}\n")), "{requested}: {text}");
                let body = result.structured_content.as_ref().unwrap();
                assert_eq!(body["object"]["name"], "Товары", "{requested}");
                assert_eq!(body["object"]["origin"], origin, "{requested}");
                assert_eq!(body["object"]["rights"]["origin"], origin, "{requested}");
                assert_eq!(body["completeness"]["reasons"][0]["origin"], origin, "{requested}");
            }
            assert!(role_from_db(db, Some(root), "Товар").is_err());
        }
    }

    #[test]
    fn own_ordinary_form_without_representation_does_not_return_managed_base() {
        let base = descriptor(
            "Form",
            "Dialog",
            "10000000-0000-0000-0000-000000000031",
            "<FormType>Managed</FormType>",
        );
        let own = descriptor(
            "Form",
            "Dialog",
            "10000000-0000-0000-0000-000000000032",
            "<FormType>Ordinary</FormType><ObjectBelonging>Own</ObjectBelonging>",
        );
        let db = database(&[
            ("base/Documents/Order/Forms/Dialog.xml", &base),
            (
                "base/Documents/Order/Forms/Dialog/Ext/Form.xml",
                "<Form xmlns='http://v8.1c.ru/8.3/xcf/logform'><Parameters/><Attributes/></Form>",
            ),
            ("ext/Documents/Order/Forms/Dialog.xml", &own),
        ]);
        let body = form_from_db(&db, Some("Extension"), "Document", Some("Order"), Some("Dialog"))
            .unwrap()
            .structured_content
            .unwrap();
        assert!(body["object"]["form"].is_null());
        assert_eq!(body["completeness"]["status"], "partial");
        assert!(body["completeness"]["reasons"]
            .to_string()
            .contains("ordinary_representation_unavailable"));
    }

    #[test]
    fn edt_form_template_and_role_inspection_cards_match_designer_contracts() {
        let catalog_mdo = r#"<mdclass:Catalog xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="10000000-0000-0000-0000-000000000040">
            <name>Orders</name>
            <forms uuid="10000000-0000-0000-0000-000000000041"><name>Dialog</name></forms>
            <templates uuid="10000000-0000-0000-0000-000000000042"><name>Schema</name><templateType>DataCompositionSchema</templateType></templates>
            <templates uuid="10000000-0000-0000-0000-000000000043"><name>Print</name></templates>
        </mdclass:Catalog>"#;
        let form_form = r#"<form:Form xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:form="http://g5.1c.ru/v8/dt/form">
            <items xsi:type="form:FormField"><name>Title</name><id>1</id><type>InputField</type><dataPath><segments>Object.Title</segments></dataPath></items>
            <attributes><name>Object</name><valueType><types>CatalogObject.Orders</types></valueType></attributes>
            <parameters><name>Key</name><valueType><types>String</types></valueType><keyParameter>true</keyParameter></parameters>
        </form:Form>"#;
        let common_form_mdo = r#"<mdclass:CommonForm xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="10000000-0000-0000-0000-000000000044"><name>Shared</name></mdclass:CommonForm>"#;
        let role_mdo = r#"<mdclass:Role xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="10000000-0000-0000-0000-000000000045"><name>Reader</name></mdclass:Role>"#;
        let dcs = include_str!("../../../../bsl-metadata/fixtures/inspection/composition.xml");
        let mxlx = include_str!("../../../../bsl-metadata/fixtures/inspection/spreadsheet.xml");
        let rights = include_str!("../../../../bsl-metadata/fixtures/inspection/rights.xml");

        let db = database(&[
            ("base/Catalogs/Orders/Orders.mdo", catalog_mdo),
            ("base/Catalogs/Orders/Forms/Dialog/Form.form", form_form),
            ("base/Catalogs/Orders/Templates/Schema/Template.dcs", dcs),
            ("base/Catalogs/Orders/Templates/Print/Template.mxlx", mxlx),
            ("base/CommonForms/Shared/Shared.mdo", common_form_mdo),
            ("base/CommonForms/Shared/Form.form", form_form),
            ("base/Roles/Reader/Reader.mdo", role_mdo),
            ("base/Roles/Reader/Rights.rights", rights),
        ]);

        // Listing object forms/templates and common forms from EDT
        let form_list = form_from_db(&db, None, "Catalog", Some("Orders"), None)
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(form_list["object"]["items"][0]["name"], "Dialog");
        let common_list =
            form_from_db(&db, None, "CommonForm", None, None).unwrap().structured_content.unwrap();
        assert_eq!(common_list["object"]["items"][0]["name"], "Shared");
        let tmpl_list = template_from_db(&db, None, "Catalog", Some("Orders"), None)
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(
            tmpl_list["object"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| i["name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["Print", "Schema"]
        );

        // Form card
        let form_card = form_from_db(&db, None, "Catalog", Some("Orders"), Some("Dialog"))
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(form_card["completeness"]["status"], "complete");
        assert_eq!(form_card["object"]["identity"]["form_type"], "Managed");
        assert_form_elements(&form_card, &["Title"]);

        // DCS & Spreadsheet template cards
        let dcs_card = template_from_db(&db, None, "Catalog", Some("Orders"), Some("Schema"))
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(dcs_card["completeness"]["status"], "complete");
        assert_eq!(dcs_card["object"]["identity"]["template_type"], "DataCompositionSchema");
        assert!(!dcs_card["object"]["content"]["composition"]["data_sets"]
            .as_array()
            .unwrap()
            .is_empty());

        let mxl_card = template_from_db(&db, None, "Catalog", Some("Orders"), Some("Print"))
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(mxl_card["completeness"]["status"], "complete");
        assert_eq!(mxl_card["object"]["identity"]["template_type"], "SpreadsheetDocument");
        assert_eq!(mxl_card["object"]["content"]["spreadsheet"]["areas"][0]["name"], "Header");

        // Role card
        let role_card = role_from_db(&db, None, "Reader").unwrap().structured_content.unwrap();
        assert_eq!(role_card["completeness"]["status"], "complete");
        assert_eq!(
            role_card["object"]["rights"]["objects"][0]["object"],
            "Catalog.Partners.Attribute.Secret"
        );

        // Leftover Designer Dialog.xml + Ext/Form.xml does not hijack an EDT root with Configuration.mdo.
        let cfg_mdo = "<m:Configuration xmlns:m='http://g5.1c.ru/v8/dt/metadata/mdclass'><name>Demo</name></m:Configuration>";
        let stale_designer_desc = descriptor(
            "Form",
            "Dialog",
            "10000000-0000-0000-0000-000000000099",
            "<FormType>Managed</FormType>",
        );
        let mixed = database(&[
            ("base/Configuration/Configuration.mdo", cfg_mdo),
            ("base/Catalogs/Orders/Orders.mdo", catalog_mdo),
            ("base/Catalogs/Orders/Forms/Dialog/Form.form", form_form),
            ("base/Catalogs/Orders/Forms/Dialog.xml", &stale_designer_desc),
            (
                "base/Catalogs/Orders/Forms/Dialog/Ext/Form.xml",
                "<Form xmlns='http://v8.1c.ru/8.3/xcf/logform'><ChildItems><InputField name='Old' id='1'/></ChildItems><Parameters/><Attributes/></Form>",
            ),
            ("base/Catalogs/Orders/Templates/Print/Template.mxlx", mxlx),
            ("base/Catalogs/Orders/Templates/Print/Template.dcs", dcs),
        ]);
        let mixed_card = form_from_db(&mixed, None, "Catalog", Some("Orders"), Some("Dialog"))
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(mixed_card["completeness"]["status"], "complete");
        assert_form_elements(&mixed_card, &["Title"]);

        // Spreadsheet template selects Template.mxlx even when Template.dcs sits beside it.
        let mixed_mxl = template_from_db(&mixed, None, "Catalog", Some("Orders"), Some("Print"))
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(mixed_mxl["completeness"]["status"], "complete");
        assert_eq!(mixed_mxl["object"]["content"]["spreadsheet"]["areas"][0]["name"], "Header");

        // Unreadable extension owner .mdo keeps template completeness partial instead of complete.
        let mut unread_ext = database(&[
            ("base/Catalogs/Orders/Orders.mdo", catalog_mdo),
            ("base/Catalogs/Orders/Templates/Print/Template.mxlx", mxlx),
            ("ext/Catalogs/Orders/Orders.mdo", catalog_mdo),
        ]);
        unread_ext.set_file_unreadable(FileId::from_raw(102));
        let ext_card = template_from_db(
            &unread_ext,
            Some("Extension"),
            "Catalog",
            Some("Orders"),
            Some("Print"),
        )
        .unwrap()
        .structured_content
        .unwrap();
        assert_eq!(ext_card["completeness"]["status"], "partial");

        // Mismatched owner .mdo (Document.Other under Catalogs/Orders) is rejected.
        let wrong_owner = catalog_mdo
            .replace("mdclass:Catalog", "mdclass:Document")
            .replace("<name>Orders</name>", "<name>Other</name>");
        let mismatched = database(&[
            ("base/Catalogs/Orders/Orders.mdo", &wrong_owner),
            ("base/Catalogs/Orders/Forms/Dialog/Form.form", form_form),
        ]);
        assert!(form_from_db(&mismatched, None, "Catalog", Some("Orders"), Some("Dialog")).is_err());

        // Malformed EDT owner .mdo reports partial completeness when listing forms.
        let broken = database(&[(
            "base/Catalogs/Orders/Orders.mdo",
            "<m:Catalog xmlns:m='http://g5.1c.ru/v8/dt/metadata/mdclass'><forms><name>Dialog</name></forms>",
        )]);
        let broken_list = form_from_db(&broken, None, "Catalog", Some("Orders"), None)
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(broken_list["completeness"]["status"], "partial");
        assert_eq!(broken_list["completeness"]["reasons"][0]["code"], "owner_descriptor_unread");

        // Localized Russian common containers work end-to-end through MCP form/template calls.
        let ru_db = database(&[
            ("base/ОбщиеФормы/Shared/Shared.mdo", common_form_mdo),
            ("base/ОбщиеФормы/Shared/Form.form", form_form),
            (
                "base/ОбщиеМакеты/Print/Print.mdo",
                r#"<mdclass:CommonTemplate xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="10000000-0000-0000-0000-000000000046"><name>Print</name></mdclass:CommonTemplate>"#,
            ),
            ("base/ОбщиеМакеты/Print/Template.mxlx", mxlx),
        ]);
        let ru_form_list = form_from_db(&ru_db, None, "ОбщаяФорма", None, None)
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(ru_form_list["object"]["items"][0]["name"], "Shared");
        let ru_form_card = form_from_db(&ru_db, None, "ОбщаяФорма", None, Some("Shared"))
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(ru_form_card["completeness"]["status"], "complete");
        assert_form_elements(&ru_form_card, &["Title"]);
        let ru_tmpl_card = template_from_db(&ru_db, None, "ОбщийМакет", None, Some("Print"))
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(ru_tmpl_card["completeness"]["status"], "complete");
        assert_eq!(ru_tmpl_card["object"]["content"]["spreadsheet"]["areas"][0]["name"], "Header");

        // EDT inline descriptor in Orders.mdo still finds content under localized Формы/Макеты.
        let ru_leaf_db = database(&[
            ("base/Catalogs/Orders/Orders.mdo", catalog_mdo),
            ("base/Catalogs/Orders/Формы/Dialog/Form.form", form_form),
            ("base/Catalogs/Orders/Макеты/Print/Template.mxlx", mxlx),
        ]);
        let ru_leaf_form =
            form_from_db(&ru_leaf_db, None, "Catalog", Some("Orders"), Some("Dialog"))
                .unwrap()
                .structured_content
                .unwrap();
        assert_form_elements(&ru_leaf_form, &["Title"]);
        let ru_leaf_tmpl =
            template_from_db(&ru_leaf_db, None, "Catalog", Some("Orders"), Some("Print"))
                .unwrap()
                .structured_content
                .unwrap();
        assert_eq!(ru_leaf_tmpl["object"]["content"]["spreadsheet"]["areas"][0]["name"], "Header");

        // Standalone descriptor name mismatch is rejected.
        let wrong_role = role_mdo.replace(">Reader<", ">Admin<");
        let wrong_role_db = database(&[
            ("base/Roles/Reader/Reader.mdo", &wrong_role),
            ("base/Roles/Reader/Rights.rights", rights),
        ]);
        assert!(role_from_db(&wrong_role_db, None, "Reader").is_err());

        // Case-variant sibling directories do not hide a unique CI inspection path.
        let ci_db = database(&[
            ("base/CommonForms/Other.xml", "other"),
            ("base/commonforms/Dialog.xml", "dialog"),
        ]);
        assert_eq!(
            ci_db
                .inspection_file(std::path::Path::new("/inspection/base"), "CommonForms/Dialog.xml")
                .as_deref(),
            Some("dialog")
        );

        // Case-variant role sibling dirs do not cross-pollinate descriptor and rights.
        let other_role =
            role_mdo.replace("Reader", "reader").replace("000000000045", "000000000046");
        let twin_roles = database(&[
            ("base/Roles/Reader/Reader.mdo", role_mdo),
            ("base/Roles/reader/reader.mdo", &other_role),
            ("base/Roles/reader/Rights.rights", rights),
        ]);
        let twin_card =
            role_from_db(&twin_roles, None, "Reader").unwrap().structured_content.unwrap();
        assert!(twin_card["object"]["rights"].is_null());

        // Malformed EDT form parameter marks completeness as partial rather than empty-complete.
        let malformed_form_db = database(&[
            ("base/CommonForms/Shared/Shared.mdo", common_form_mdo),
            (
                "base/CommonForms/Shared/Form.form",
                "<f:Form xmlns:f='http://g5.1c.ru/v8/dt/form'><parameters><valueType><types>String</types></valueType></parameters></f:Form>",
            ),
        ]);
        let malformed_card =
            form_from_db(&malformed_form_db, None, "CommonForm", None, Some("Shared"))
                .unwrap()
                .structured_content
                .unwrap();
        assert_eq!(malformed_card["completeness"]["status"], "partial");

        // Yo-spelling Russian collection (Отчёты) and NFD-decomposed (Отче\u{0308}ты) resolve
        // both listing and form card.
        let report_mdo =
            catalog_mdo.replace("mdclass:Catalog", "mdclass:Report").replace("Orders", "Sales");
        for dir in ["Отчёты", "Отче\u{0308}ты"] {
            let yo_db = database(&[
                (&format!("base/{dir}/Sales/Sales.mdo"), &report_mdo),
                (&format!("base/{dir}/Sales/Формы/Dialog/Form.form"), form_form),
            ]);
            let yo_list = form_from_db(&yo_db, None, "Отчёт", Some("Sales"), None)
                .unwrap()
                .structured_content
                .unwrap();
            assert_eq!(yo_list["object"]["items"][0]["name"], "Dialog", "{dir}");
            let yo_card = form_from_db(&yo_db, None, "Отчёт", Some("Sales"), Some("Dialog"))
                .unwrap()
                .structured_content
                .unwrap();
            assert_form_elements(&yo_card, &["Title"]);
        }

        // Designer objects named Ext or Form do not get truncated by structural segment names.
        let ext_form_desc = descriptor(
            "CommonForm",
            "Ext",
            "10000000-0000-0000-0000-000000000001",
            "<FormType>Managed</FormType>",
        );
        let ext_tpl_desc = descriptor(
            "Template",
            "Ext",
            "10000000-0000-0000-0000-000000000002",
            "<TemplateType>DataCompositionSchema</TemplateType>",
        );
        let ext_role_desc = descriptor("Role", "Ext", "10000000-0000-0000-0000-000000000003", "");
        let form_ord_desc = descriptor(
            "Form",
            "Form",
            "10000000-0000-0000-0000-000000000004",
            "<FormType>Ordinary</FormType>",
        );
        let ext_named_db = database(&[
            ("base/Configuration.xml", "<MetaDataObject/>"),
            ("base/CommonForms/Ext.xml", &ext_form_desc),
            (
                "base/CommonForms/Ext/Ext/Form.xml",
                "<Form xmlns='http://v8.1c.ru/8.3/xcf/logform'><Parameters/><Attributes/></Form>",
            ),
            ("base/Catalogs/Orders/Templates/Ext.xml", &ext_tpl_desc),
            (
                "base/Catalogs/Orders/Templates/Ext/Ext/Template.xml",
                include_str!("../../../../bsl-metadata/fixtures/inspection/composition.xml"),
            ),
            ("base/Roles/Ext.xml", &ext_role_desc),
            ("base/Roles/Ext/Ext/Rights.xml", rights),
            ("base/Catalogs/Orders/Forms/Form.xml", &form_ord_desc),
            (
                "base/Catalogs/Orders/Forms/Form/Ext/Form/Form.json",
                r#"{"schema_version":1,"form_type":"Ordinary","title":"Ord"}"#,
            ),
        ]);
        let ext_form_card = form_from_db(&ext_named_db, None, "CommonForm", None, Some("Ext"))
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(ext_form_card["object"]["form"]["form_type"], "Managed");
        let ext_tpl_card =
            template_from_db(&ext_named_db, None, "Catalog", Some("Orders"), Some("Ext"))
                .unwrap()
                .structured_content
                .unwrap();
        assert_eq!(ext_tpl_card["completeness"]["status"], "complete");
        assert!(ext_tpl_card["object"]["content"]["composition"].is_object());
        let ext_role_card =
            role_from_db(&ext_named_db, None, "Ext").unwrap().structured_content.unwrap();
        assert_eq!(ext_role_card["completeness"]["status"], "complete");
        assert!(ext_role_card["object"]["rights"].is_object());
        let form_ord_card =
            form_from_db(&ext_named_db, None, "Catalog", Some("Orders"), Some("Form"))
                .unwrap()
                .structured_content
                .unwrap();
        assert_eq!(form_ord_card["object"]["form"]["form_type"], "Ordinary");

        // EDT inline owner descriptor does not borrow content from case-variant sibling owner dir.
        let sibling_owner_db = database(&[
            ("base/Configuration/Configuration.mdo", cfg_mdo),
            ("base/Catalogs/Orders/Orders.mdo", catalog_mdo),
            ("base/Catalogs/orders/Forms/Dialog/Form.form", form_form),
            ("base/Catalogs/orders/Templates/Schema/Template.dcs", dcs),
        ]);
        let sibling_form =
            form_from_db(&sibling_owner_db, None, "Catalog", Some("Orders"), Some("Dialog"))
                .unwrap()
                .structured_content
                .unwrap();
        assert!(sibling_form["object"]["form"].is_null());
        let sibling_tpl =
            template_from_db(&sibling_owner_db, None, "Catalog", Some("Orders"), Some("Schema"))
                .unwrap()
                .structured_content
                .unwrap();
        assert!(sibling_tpl["object"]["content"].is_null());

        // Leftover Form.json in Forms/ does not shadow active Form.form in Формы/ for Managed form.
        let localized_managed_db = database(&[
            ("base/Configuration/Configuration.mdo", cfg_mdo),
            ("base/Catalogs/Orders/Orders.mdo", catalog_mdo),
            ("base/Catalogs/Orders/Forms/Dialog/Form.json", "{}"),
            ("base/Catalogs/Orders/Формы/Dialog/Form.form", form_form),
        ]);
        let localized_card =
            form_from_db(&localized_managed_db, None, "Catalog", Some("Orders"), Some("Dialog"))
                .unwrap()
                .structured_content
                .unwrap();
        assert_form_elements(&localized_card, &["Title"]);

        // Unnamed or duplicate inline declarations report partial completeness instead of complete.
        let unnamed_inline_db = database(&[(
            "base/Catalogs/Orders/Orders.mdo",
            "<m:Catalog xmlns:m='http://g5.1c.ru/v8/dt/metadata/mdclass'><name>Orders</name><forms uuid='10000000-0000-0000-0000-000000000001'/></m:Catalog>",
        )]);
        let unnamed_list = form_from_db(&unnamed_inline_db, None, "Catalog", Some("Orders"), None)
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(unnamed_list["completeness"]["status"], "partial");

        let dup_inline_db = database(&[(
            "base/Catalogs/Orders/Orders.mdo",
            "<m:Catalog xmlns:m='http://g5.1c.ru/v8/dt/metadata/mdclass'><name>Orders</name><forms uuid='10000000-0000-0000-0000-000000000001'><name>Dialog</name></forms><forms uuid='10000000-0000-0000-0000-000000000002'><name>Dialog</name></forms></m:Catalog>",
        )]);
        let dup_list = form_from_db(&dup_inline_db, None, "Catalog", Some("Orders"), None)
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(dup_list["completeness"]["status"], "partial");
        assert!(
            form_from_db(&dup_inline_db, None, "Catalog", Some("Orders"), Some("Dialog")).is_err()
        );

        // Case-variant Designer marker still takes priority over canonical EDT marker.
        let mixed_case_markers = database(&[
            ("base/configuration.XML", ""),
            ("base/Configuration/Configuration.mdo", ""),
        ]);
        assert_eq!(
            mixed_case_markers.inspection_root_format(std::path::Path::new("/inspection/base")),
            Some(bsl_metadata::SourceFormat::Designer)
        );

        // Adopted EDT form without <formType> inherits Managed from base and ignores leftover Form.json.
        let adopted_no_type = catalog_mdo
            .replace("000000000041", "000000000051")
            .replace(
                "<name>Dialog</name>",
                "<name>Dialog</name><objectBelonging>Adopted</objectBelonging><extendedConfigurationObject>10000000-0000-0000-0000-000000000041</extendedConfigurationObject>",
            );
        let current_form = form_form.replace("Title", "Current");
        let adopted_managed_db = database(&[
            ("base/Catalogs/Orders/Orders.mdo", catalog_mdo),
            ("base/Catalogs/Orders/Forms/Dialog/Form.form", form_form),
            ("ext/Catalogs/Orders/Orders.mdo", &adopted_no_type),
            (
                "ext/Catalogs/Orders/Forms/Dialog/Form.json",
                r#"{"schema":2,"controls":[{"id":1,"name":"Old"}]}"#,
            ),
            ("ext/Catalogs/Orders/Формы/Dialog/Form.form", &current_form),
        ]);
        let adopted_managed_card = form_from_db(
            &adopted_managed_db,
            Some("Extension"),
            "Catalog",
            Some("Orders"),
            Some("Dialog"),
        )
        .unwrap()
        .structured_content
        .unwrap();
        assert_form_elements(&adopted_managed_card, &["Current"]);

        // Adopted EDT template without local content preserves base template content.
        let adopted_tpl_mdo = r#"<mdclass:Catalog xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="10000000-0000-0000-0000-000000000090">
            <name>Orders</name>
            <objectBelonging>Adopted</objectBelonging>
            <extendedConfigurationObject>10000000-0000-0000-0000-000000000040</extendedConfigurationObject>
            <templates uuid="10000000-0000-0000-0000-000000000093">
                <name>Print</name>
                <objectBelonging>Adopted</objectBelonging>
                <extendedConfigurationObject>10000000-0000-0000-0000-000000000043</extendedConfigurationObject>
            </templates>
        </mdclass:Catalog>"#;
        let adopted_tpl_db = database(&[
            ("base/Configuration/Configuration.mdo", cfg_mdo),
            ("base/Catalogs/Orders/Orders.mdo", catalog_mdo),
            ("base/Catalogs/Orders/Templates/Print/Template.mxlx", mxlx),
            ("ext/Configuration/Configuration.mdo", cfg_mdo),
            ("ext/Catalogs/Orders/Orders.mdo", adopted_tpl_mdo),
        ]);
        let adopted_tpl_card = template_from_db(
            &adopted_tpl_db,
            Some("Extension"),
            "Catalog",
            Some("Orders"),
            Some("Print"),
        )
        .unwrap()
        .structured_content
        .unwrap();
        assert!(adopted_tpl_card["object"]["content"]["spreadsheet"].is_object());
        assert_eq!(
            adopted_tpl_card["object"]["identity"]["uuid"],
            "10000000-0000-0000-0000-000000000093"
        );
        assert_eq!(adopted_tpl_card["completeness"]["status"], "complete");

        // Listing CommonForms on /inspection/base does not include /inspection/Base.
        let mut twin_root_db = database(&[
            ("base/Configuration/Configuration.mdo", ""),
            (
                "Base/CommonForms/Shared/Shared.mdo",
                "<m:CommonForm xmlns:m='http://g5.1c.ru/v8/dt/metadata/mdclass'><name>Shared</name></m:CommonForm>",
            ),
        ]);
        twin_root_db.set_all_config_paths(
            vec![
                (None, "/inspection/base".into()),
                (Some("Other".into()), "/inspection/Base".into()),
            ],
            None,
        );
        assert!(twin_root_db
            .inspection_names(std::path::Path::new("/inspection/base"), "CommonForms")
            .is_empty());

        // Unread adopted template content in extension reports partial rather than base complete.
        let mut unread_ext_tpl_db = database(&[
            ("base/Catalogs/Orders/Orders.mdo", catalog_mdo),
            ("base/Catalogs/Orders/Templates/Print/Template.mxlx", mxlx),
            ("ext/Catalogs/Orders/Orders.mdo", adopted_tpl_mdo),
            ("ext/Catalogs/Orders/Templates/Print/Template.mxlx", mxlx),
        ]);
        unread_ext_tpl_db.set_file_unreadable(FileId::from_raw(103));
        let unread_ext_tpl_card = template_from_db(
            &unread_ext_tpl_db,
            Some("Extension"),
            "Catalog",
            Some("Orders"),
            Some("Print"),
        )
        .unwrap()
        .structured_content
        .unwrap();
        assert_eq!(unread_ext_tpl_card["completeness"]["status"], "partial");

        // Inherited template type filters out contradictory leftover Template.dcs in extension,
        // even when the extension uses localized Russian collection directory Справочники or
        // when the base root is canonicalized differently from its configured path.
        for ext_col in ["Catalogs", "Справочники"] {
            let mut inherited_type_db = database(&[
                ("base/Configuration/Configuration.mdo", cfg_mdo),
                ("base/Catalogs/Orders/Orders.mdo", catalog_mdo),
                ("base/Catalogs/Orders/Templates/Print/Template.mxlx", mxlx),
                ("ext/Configuration/Configuration.mdo", cfg_mdo),
                (&format!("ext/{ext_col}/Orders/Orders.mdo"), adopted_tpl_mdo),
                (&format!("ext/{ext_col}/Orders/Templates/Print/Template.dcs"), dcs),
            ]);
            assert!(
                !inherited_type_db.is_active_metadata_xml_file(FileId::from_raw(105)),
                "{ext_col}"
            );
            let mut snap = inherited_type_db.workspace_configs_snapshot().as_ref().clone();
            snap.paths[0].1 = "/virtual/base".into();
            snap.canonical_paths[0] = "/inspection/base".into();
            inherited_type_db.set_workspace_configs_snapshot(snap);
            assert!(
                !inherited_type_db.is_active_metadata_xml_file(FileId::from_raw(105)),
                "{ext_col} canonicalized ancestor"
            );
        }

        // Sole case-variant inline form file remains active (not treated as its own competitor).
        let sole_case_db = database(&[
            ("base/Catalogs/Orders/Orders.mdo", catalog_mdo),
            ("base/Catalogs/Orders/Forms/dialog/Form.form", form_form),
        ]);
        assert!(sole_case_db.is_active_metadata_xml_file(FileId::from_raw(101)));

        // Localized duplicate under shared inline descriptor keeps only canonical Forms/ active.
        let old_form = form_form.replace("Title", "Old");
        let localized_dup_db = database(&[
            ("base/Catalogs/Orders/Orders.mdo", catalog_mdo),
            ("base/Catalogs/Orders/Forms/Dialog/Form.form", form_form),
            ("base/Catalogs/Orders/Формы/Dialog/Form.form", &old_form),
        ]);
        assert!(localized_dup_db.is_active_metadata_xml_file(FileId::from_raw(101)));
        assert!(!localized_dup_db.is_active_metadata_xml_file(FileId::from_raw(102)));

        // Unproved extension adoption chain must not inherit content from an unproved ancestor.
        let first_unproved = adopted_tpl_mdo.replace(
            "<name>Print</name>",
            "<name>Print</name><templateType>SpreadsheetDocument</templateType>",
        );
        let second_unproved = adopted_tpl_mdo.replace("000000000093", "000000000094");
        let mut unproved_chain_db = database(&[
            ("ext/Catalogs/Orders/Orders.mdo", &first_unproved),
            ("ext/Catalogs/Orders/Templates/Print/Template.mxlx", mxlx),
            ("other/Catalogs/Orders/Orders.mdo", &second_unproved),
        ]);
        let mut unproved_snap = unproved_chain_db.workspace_configs_snapshot().as_ref().clone();
        unproved_snap.closures[2] = vec![1];
        unproved_chain_db.set_workspace_configs_snapshot(unproved_snap);
        let unproved_card = template_from_db(
            &unproved_chain_db,
            Some("Other"),
            "Catalog",
            Some("Orders"),
            Some("Print"),
        )
        .unwrap()
        .structured_content
        .unwrap();
        assert_eq!(unproved_card["completeness"]["status"], "partial");

        // Unknown effective form_type still prefers managed Form.form in Формы/ over stale Form.json in Forms/.
        let adopted_no_type = "<mdclass:Catalog xmlns:mdclass='http://g5.1c.ru/v8/dt/metadata/mdclass' uuid='10000000-0000-0000-0000-000000000010'><name>Orders</name><forms uuid='10000000-0000-0000-0000-000000000011'><name>Dialog</name><objectBelonging>Adopted</objectBelonging><extendedConfigurationObject>10000000-0000-0000-0000-000000000099</extendedConfigurationObject></forms></mdclass:Catalog>";
        let stale_sidecar = r#"{"schema_version":1,"form_type":"Ordinary","title":"Old"}"#;
        let prefer_managed_db = database(&[
            ("ext/Catalogs/Orders/Orders.mdo", adopted_no_type),
            ("ext/Catalogs/Orders/Forms/Dialog/Form.json", stale_sidecar),
            ("ext/Catalogs/Orders/Формы/Dialog/Form.form", form_form),
        ]);
        let prefer_managed_card = form_from_db(
            &prefer_managed_db,
            Some("Extension"),
            "Catalog",
            Some("Orders"),
            Some("Dialog"),
        )
        .unwrap()
        .structured_content
        .unwrap();
        assert_eq!(prefer_managed_card["object"]["form"]["form_type"], "Managed");
        assert_form_elements(&prefer_managed_card, &["Title"]);

        // Querying an inline form with different case still selects the declared-case directory.
        let case_inline_db = database(&[
            ("base/Catalogs/Orders/Orders.mdo", catalog_mdo),
            ("base/Catalogs/Orders/Forms/Dialog/Form.form", form_form),
            ("base/Catalogs/Orders/Forms/dialog/Form.form", &old_form),
        ]);
        let case_inline_card =
            form_from_db(&case_inline_db, None, "Catalog", Some("Orders"), Some("dialog"))
                .unwrap()
                .structured_content
                .unwrap();
        assert_form_elements(&case_inline_card, &["Title"]);
        assert!(!case_inline_db.is_active_metadata_xml_file(FileId::from_raw(102)));

        // Unread priority Roles/ descriptor does not fall through to Роли/.
        let ru_role = role_mdo.replace("000000000045", "000000000046");
        let mut unread_role_db = database(&[
            ("base/Roles/Reader/Reader.mdo", role_mdo),
            ("base/Роли/Reader/Reader.mdo", &ru_role),
            ("base/Роли/Reader/Rights.rights", rights),
        ]);
        unread_role_db.set_file_unreadable(FileId::from_raw(100));
        assert!(role_from_db(&unread_role_db, None, "Reader").is_err());

        // Malformed EDT form binding (missing procedure name) marks completeness as partial.
        let bad_binding_db = database(&[
            ("base/CommonForms/Shared/Shared.mdo", common_form_mdo),
            (
                "base/CommonForms/Shared/Form.form",
                "<f:Form xmlns:f='http://g5.1c.ru/v8/dt/form'><handlers><event>OnOpen</event></handlers></f:Form>",
            ),
        ]);
        let bad_binding_card =
            form_from_db(&bad_binding_db, None, "CommonForm", None, Some("Shared"))
                .unwrap()
                .structured_content
                .unwrap();
        assert_eq!(bad_binding_card["completeness"]["status"], "partial");

        // Deleted inline form in readable owner .mdo does not return stale Form.form content.
        let owner_without_forms: String =
            catalog_mdo.lines().filter(|s| !s.contains("<forms ")).collect();
        let deleted_inline_db = database(&[
            ("base/Configuration/Configuration.mdo", cfg_mdo),
            ("base/Catalogs/Orders/Orders.mdo", &owner_without_forms),
            ("base/Catalogs/Orders/Forms/Dialog/Form.form", form_form),
        ]);
        assert!(!deleted_inline_db.is_active_metadata_xml_file(FileId::from_raw(102)));
        assert!(form_from_db(&deleted_inline_db, None, "Catalog", Some("Orders"), Some("Dialog"))
            .is_err());

        // Mixed Designer ↔ EDT extension chains compose forms accurately in all 4 combinations,
        // accept EDT `extendedConfigurationObject` XML attribute, and ignore `BaseForm/Form.form`.
        let des_cfg = "<MetaDataObject><Configuration uuid='10000000-0000-0000-0000-000000000001'><Properties><Name>Base</Name></Properties></Configuration></MetaDataObject>";
        let des_ext_cfg = "<MetaDataObject><Configuration uuid='10000000-0000-0000-0000-000000000002'><Properties><Name>Ext</Name><ConfigurationExtensionPurpose>Customization</ConfigurationExtensionPurpose></Properties></Configuration></MetaDataObject>";
        let des_base_cat = "<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'><Catalog uuid='10000000-0000-0000-0000-000000000040'><Properties><Name>Orders</Name></Properties></Catalog></MetaDataObject>";
        let des_ext_cat = "<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'><Catalog uuid='10000000-0000-0000-0000-000000000090'><Properties><Name>Orders</Name><ObjectBelonging>Adopted</ObjectBelonging><ExtendedConfigurationObject>10000000-0000-0000-0000-000000000040</ExtendedConfigurationObject></Properties></Catalog></MetaDataObject>";
        let des_base_form_desc = "<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'><Form uuid='10000000-0000-0000-0000-000000000041'><Properties><Name>Dialog</Name><FormType>Managed</FormType></Properties></Form></MetaDataObject>";
        let des_base_form_xml = "<Form xmlns='http://v8.1c.ru/8.3/xcf/logform'><Attributes/><Parameters/><ChildItems><InputField name='BaseField' id='1'/></ChildItems><Events><Event name='OnOpen'>БазоваяОткрытие</Event></Events></Form>";
        let des_ext_form_desc = "<MetaDataObject xmlns='http://v8.1c.ru/8.3/MDClasses'><Form uuid='10000000-0000-0000-0000-000000000091'><Properties><Name>Dialog</Name><ObjectBelonging>Adopted</ObjectBelonging><ExtendedConfigurationObject>10000000-0000-0000-0000-000000000041</ExtendedConfigurationObject></Properties></Form></MetaDataObject>";
        let des_ext_form_xml = "<Form xmlns='http://v8.1c.ru/8.3/xcf/logform'><BaseForm/><Attributes/><Parameters/><ChildItems><InputField name='ExtField' id='2'/></ChildItems><Events><Event name='OnOpen' callType='After'>РасшОткрытие</Event></Events></Form>";
        let edt_base_form_form = "<f:Form xmlns:f='http://g5.1c.ru/v8/dt/form' xmlns:xsi='http://www.w3.org/2001/XMLSchema-instance'><items xsi:type='f:FormField'><name>BaseField</name><id>1</id></items><handlers><event>OnOpen</event><name>БазоваяОткрытие</name></handlers></f:Form>";
        let edt_ext_mdo_attr = "<mdclass:Catalog xmlns:mdclass='http://g5.1c.ru/v8/dt/metadata/mdclass' uuid='10000000-0000-0000-0000-000000000090' extendedConfigurationObject='10000000-0000-0000-0000-000000000040'><name>Orders</name><objectBelonging>Adopted</objectBelonging><forms uuid='10000000-0000-0000-0000-000000000091' extendedConfigurationObject='10000000-0000-0000-0000-000000000041'><name>Dialog</name><objectBelonging>Adopted</objectBelonging></forms></mdclass:Catalog>";
        let edt_ext_form_form = "<f:Form xmlns:f='http://g5.1c.ru/v8/dt/form' xmlns:xsi='http://www.w3.org/2001/XMLSchema-instance'><baseForm/><items xsi:type='f:FormField'><name>ExtField</name><id>2</id></items><handlers><event>OnOpen</event><name>РасшОткрытие</name><callType>After</callType></handlers></f:Form>";
        let edt_historical_base_form = "<f:Form xmlns:f='http://g5.1c.ru/v8/dt/form' xmlns:xsi='http://www.w3.org/2001/XMLSchema-instance'><items xsi:type='f:FormField'><name>GhostHistorical</name><id>99</id></items></f:Form>";

        for (label, files) in [
            (
                "Designer+Designer",
                vec![
                    ("base/Configuration.xml", des_cfg),
                    ("base/Catalogs/Orders.xml", des_base_cat),
                    ("base/Catalogs/Orders/Forms/Dialog.xml", des_base_form_desc),
                    ("base/Catalogs/Orders/Forms/Dialog/Ext/Form.xml", des_base_form_xml),
                    ("ext/Configuration.xml", des_ext_cfg),
                    ("ext/Catalogs/Orders.xml", des_ext_cat),
                    ("ext/Catalogs/Orders/Forms/Dialog.xml", des_ext_form_desc),
                    ("ext/Catalogs/Orders/Forms/Dialog/Ext/Form.xml", des_ext_form_xml),
                ],
            ),
            (
                "EDT+EDT",
                vec![
                    ("base/Configuration/Configuration.mdo", cfg_mdo),
                    ("base/Catalogs/Orders/Orders.mdo", catalog_mdo),
                    ("base/Catalogs/Orders/Forms/Dialog/Form.form", edt_base_form_form),
                    ("ext/Configuration/Configuration.mdo", cfg_mdo),
                    ("ext/Catalogs/Orders/Orders.mdo", edt_ext_mdo_attr),
                    ("ext/Catalogs/Orders/Forms/Dialog/Form.form", edt_ext_form_form),
                    (
                        "ext/Catalogs/Orders/Forms/Dialog/BaseForm/Form.form",
                        edt_historical_base_form,
                    ),
                ],
            ),
            (
                "Designer+EDT",
                vec![
                    ("base/Configuration.xml", des_cfg),
                    ("base/Catalogs/Orders.xml", des_base_cat),
                    ("base/Catalogs/Orders/Forms/Dialog.xml", des_base_form_desc),
                    ("base/Catalogs/Orders/Forms/Dialog/Ext/Form.xml", des_base_form_xml),
                    ("ext/Configuration/Configuration.mdo", cfg_mdo),
                    ("ext/Catalogs/Orders/Orders.mdo", edt_ext_mdo_attr),
                    ("ext/Catalogs/Orders/Forms/Dialog/Form.form", edt_ext_form_form),
                    (
                        "ext/Catalogs/Orders/Forms/Dialog/BaseForm/Form.form",
                        edt_historical_base_form,
                    ),
                ],
            ),
            (
                "EDT+Designer",
                vec![
                    ("base/Configuration/Configuration.mdo", cfg_mdo),
                    ("base/Catalogs/Orders/Orders.mdo", catalog_mdo),
                    ("base/Catalogs/Orders/Forms/Dialog/Form.form", edt_base_form_form),
                    ("ext/Configuration.xml", des_ext_cfg),
                    ("ext/Catalogs/Orders.xml", des_ext_cat),
                    ("ext/Catalogs/Orders/Forms/Dialog.xml", des_ext_form_desc),
                    ("ext/Catalogs/Orders/Forms/Dialog/Ext/Form.xml", des_ext_form_xml),
                ],
            ),
        ] {
            let mixed_db = database(&files);
            let card = form_from_db(
                &mixed_db,
                Some("Extension"),
                "Catalog",
                Some("Orders"),
                Some("Dialog"),
            )
            .unwrap()
            .structured_content
            .unwrap();
            assert_eq!(card["completeness"]["status"], "complete", "{label}");
            assert_form_elements(&card, &["BaseField", "ExtField"]);
            let procs: Vec<&str> = card["object"]["form"]["bindings"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|b| b["procedure"].as_str())
                .collect();
            assert_eq!(procs, ["БазоваяОткрытие", "РасшОткрытие"], "{label}");
            if let Some(hist_idx) =
                files.iter().position(|(p, _)| p.ends_with("BaseForm/Form.form"))
            {
                assert!(
                    !mixed_db.is_active_metadata_xml_file(FileId::from_raw(100 + hist_idx as u32)),
                    "{label}: historical BaseForm/Form.form must be inactive"
                );
            }
        }
    }
}
