use bsl_metadata::metadata_object::MdoType;
use bsl_metadata::traits::MdObject;
use bsl_metadata::{Configuration, ObjectBelonging};
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::ErrorData as McpError;
use std::fmt::Write;

mod budget;
mod disk_probe;
mod inspection_cards;
mod source_cards;
mod tree;
pub use budget::bound_source_response;
pub(crate) use disk_probe::{object_may_exist_on_disk, resolve_metadata_root};
pub(crate) use inspection_cards::{form_from_db_in, role_from_db_in, template_from_db_in};
pub use source_cards::select_predefined_account;
use source_cards::{
    append_read_properties, is_scheduled_job, source_metadata_object_response,
    source_register_response,
};
use tree::{format_common_module_flags, format_service_listing, normalize_filter_category};

pub async fn get_live_metadata_tree(
    state: &crate::SharedState,
    connection: Option<&str>,
    meta_type: &str,
    name_mask: Option<String>,
    limit: u32,
    max_output_tokens: usize,
) -> Result<CallToolResult, McpError> {
    let selected =
        state.onec_connection(connection).map_err(|e| McpError::invalid_params(e, None))?;
    let client = selected
        .http_client()
        .ok_or_else(|| McpError::invalid_params("This 1C connection has no HTTP backend", None))?;
    let result = client
        .list_metadata(&onec_client::MetadataListRequest {
            meta_type: meta_type.to_string(),
            name_mask,
            limit: limit.clamp(1, 1000),
        })
        .await
        .map_err(live_metadata_error)?;
    live_metadata_tree_response(connection, result, max_output_tokens)
}

pub async fn get_live_metadata_object(
    state: &crate::SharedState,
    connection: Option<&str>,
    meta_type: &str,
    name: &str,
    predefined_code: Option<&str>,
    max_output_tokens: usize,
) -> Result<CallToolResult, McpError> {
    let selected =
        state.onec_connection(connection).map_err(|e| McpError::invalid_params(e, None))?;
    let client = selected
        .http_client()
        .ok_or_else(|| McpError::invalid_params("This 1C connection has no HTTP backend", None))?;
    let value = client
        .metadata_structure(&onec_client::MetadataStructureRequest {
            meta_type: meta_type.to_string(),
            name: name.to_string(),
        })
        .await
        .map_err(live_metadata_error)?;
    if let Some(code) = predefined_code {
        let result = live_metadata_object_response(connection, value, usize::MAX)?;
        bound_source_response(select_predefined_account(result, code)?, max_output_tokens)
    } else {
        live_metadata_object_response(connection, value, max_output_tokens)
    }
}

fn live_metadata_error(error: onec_client::Error) -> McpError {
    McpError::internal_error(format!("Ошибка чтения метаданных 1С: {error}"), None)
}

// ponytail: each rejected candidate costs one full serialization, up to one pass per returned
// metadata item (O(n²) bytes in the largest case). Keep the simple exact check while a single
// metadata object stays comfortably small; if real producer objects make this slow, account for
// removed array suffixes incrementally and serialize only the final envelope.
fn live_metadata_object_response(
    connection: Option<&str>,
    object: onec_client::MetadataStructureResult,
    max_output_tokens: usize,
) -> Result<CallToolResult, McpError> {
    let mut object = serde_json::to_value(object).map_err(|error| {
        McpError::internal_error(format!("Ошибка сериализации метаданных 1С: {error}"), None)
    })?;
    if let Some(properties) = object.get("read_properties").filter(|value| !value.is_null()) {
        if let Ok(properties) = serde_json::from_value::<
            bsl_metadata::read_properties::ObjectReadProperties,
        >(properties.clone())
        {
            object["read_properties"] = serde_json::json!(properties);
        }
    }
    let mut truncated = false;
    let ceiling = max_output_tokens.saturating_mul(4);

    loop {
        let completeness = live_object_completeness(&object, truncated);
        let result = crate::tools::response::structured(serde_json::json!({
            "schema_version": "2",
            "source": "infobase",
            "query_schema_readiness": "not_checked",
            "connection": connection,
            "object": object.clone(),
            "completeness": completeness,
            "truncated": truncated,
        }));
        if live_result_payload_bytes(&result) <= ceiling {
            return Ok(result);
        }

        let mut removed = false;
        for field in [
            "Ресурсы",
            "Измерения",
            "ТабличныеЧасти",
            "Реквизиты",
            "СтандартныеРеквизиты",
            "enum_values",
        ] {
            if object
                .get_mut(field)
                .and_then(serde_json::Value::as_array_mut)
                .is_some_and(|items| items.pop().is_some())
            {
                removed = true;
                truncated = true;
                break;
            }
        }
        if !removed {
            for path in [
                "/predefined_accounts",
                "/read_properties/members",
                "/read_properties/predefined_accounts",
                "/read_properties/exchange_plan_content",
            ] {
                if object
                    .pointer_mut(path)
                    .and_then(serde_json::Value::as_array_mut)
                    .is_some_and(|items| items.pop().is_some())
                {
                    removed = true;
                    truncated = true;
                    break;
                }
            }
        }
        if !removed {
            return Err(metadata_budget_error(live_result_payload_bytes(&result)));
        }
    }
}

fn live_metadata_tree_response(
    connection: Option<&str>,
    result: onec_client::MetadataListResult,
    max_output_tokens: usize,
) -> Result<CallToolResult, McpError> {
    let mut items: Vec<_> = result
        .items
        .into_iter()
        .map(|item| {
            serde_json::json!({ "name": item.name, "full_name": item.full_name, "synonym": item.synonym })
        })
        .collect();
    let mut truncated = result.truncated;
    let ceiling = max_output_tokens.saturating_mul(4);

    loop {
        let response = crate::tools::response::structured(serde_json::json!({
            "schema_version": "2",
            "source": "infobase",
            "query_schema_readiness": "not_checked",
            "connection": connection,
            "items": items.clone(),
            "returned": items.len(),
            "truncated": truncated,
        }));
        if live_result_payload_bytes(&response) <= ceiling {
            return Ok(response);
        }
        if items.pop().is_none() {
            return Err(metadata_budget_error(live_result_payload_bytes(&response)));
        }
        truncated = true;
    }
}

fn live_result_payload_bytes(result: &CallToolResult) -> usize {
    crate::tools::response::serialized_bytes(&result.content)
        + result
            .structured_content
            .as_ref()
            .map(crate::tools::response::serialized_bytes)
            .unwrap_or_default()
}

fn metadata_budget_error(minimum_bytes: usize) -> McpError {
    McpError::invalid_params(
        "max_output_tokens is too small for the metadata response",
        Some(serde_json::json!({
            "reason": "budget_too_small",
            "minimum_output_tokens": minimum_bytes.saturating_add(3) / 4,
        })),
    )
}

fn live_object_completeness(object: &serde_json::Value, truncated: bool) -> serde_json::Value {
    let mut reasons = Vec::new();
    if object.get("read_properties").is_none_or(serde_json::Value::is_null) {
        reasons
            .push(serde_json::json!({"code":"legacy_read_properties","path":"/read_properties"}));
    }
    let kind = object
        .get("full_name")
        .and_then(serde_json::Value::as_str)
        .and_then(|full| full.split('.').next())
        .and_then(|kind| kind.parse::<MdoType>().ok().or_else(|| MdoType::from_plural(kind)));
    if let Some(properties) = object.get("read_properties").filter(|value| !value.is_null()) {
        match serde_json::from_value::<bsl_metadata::read_properties::ObjectReadProperties>(
            properties.clone(),
        ) {
            Ok(properties) => {
                for (index, member) in properties.members.iter().enumerate() {
                    if let Some(value) = &member.fill_value {
                        let path = format!("/read_properties/members/{index}/fill_value");
                        if value.runtime_predefined_identity.is_some()
                            && !value.runtime_predefined_identity_matches_xml()
                        {
                            reasons.push(serde_json::json!({"code":"invalid_runtime_predefined_identity","path":format!("{path}/runtime_predefined_identity")}));
                        } else if value.runtime_predefined_identity.is_none()
                            && value.is_nonempty_runtime_catalog_reference()
                        {
                            reasons.push(serde_json::json!({"code":"runtime_predefined_identity_unavailable","path":path}));
                        }
                    }
                }
                if let Some(kind) = kind {
                    for mut reason in source_cards::properties_reasons(&properties, kind) {
                        // Configured Item IDs and runtime reference IDs have separate cards.
                        if kind == MdoType::ChartOfAccounts
                            && reason.get("path").and_then(serde_json::Value::as_str).is_some_and(
                                |path| {
                                    path.starts_with("/object/read_properties/predefined_accounts")
                                },
                            )
                        {
                            continue;
                        }
                        if let Some(path) = reason.get("path").and_then(serde_json::Value::as_str) {
                            reason["path"] =
                                serde_json::json!(path.strip_prefix("/object").unwrap_or(path));
                        }
                        reasons.push(reason);
                    }
                }
            }
            Err(_) => reasons.push(
                serde_json::json!({"code":"invalid_read_properties","path":"/read_properties"}),
            ),
        }
    }
    if kind == Some(MdoType::ChartOfAccounts) {
        match object.get("predefined_accounts").and_then(serde_json::Value::as_array) {
            None => reasons.push(
                serde_json::json!({"code":"property_unavailable","path":"/predefined_accounts"}),
            ),
            Some(accounts) => {
                for (index, account) in accounts.iter().enumerate() {
                    reasons.extend(source_cards::predefined_account_reasons(
                        account,
                        &format!("/predefined_accounts/{index}"),
                        true,
                    ));
                }
            }
        }
        if object.get("predefined_unread") == Some(&serde_json::Value::Bool(true)) {
            reasons.push(serde_json::json!({"code":"predefined_set_incomplete","path":"/predefined_accounts"}));
        }
    }
    if kind == Some(MdoType::Enum)
        && object.get("enum_values").is_none_or(serde_json::Value::is_null)
    {
        reasons.push(serde_json::json!({"code":"legacy_enum_values","path":"/enum_values"}));
    }
    for field in ["СтандартныеРеквизиты", "Реквизиты", "Измерения", "Ресурсы"]
    {
        if let Some(items) = object.get(field).and_then(serde_json::Value::as_array) {
            for (index, item) in items.iter().enumerate() {
                let path = pointer_child(&pointer_child("", field), &index.to_string());
                push_unresolved_type_reasons(item, &path, &mut reasons);
            }
        }
    }
    if let Some(sections) = object.get("ТабличныеЧасти").and_then(serde_json::Value::as_array)
    {
        for (section_index, section) in sections.iter().enumerate() {
            let section_path =
                pointer_child(&pointer_child("", "ТабличныеЧасти"), &section_index.to_string());
            match section.get("attributes") {
                Some(serde_json::Value::Null) | None => reasons.push(serde_json::json!({
                    "code": "legacy_tabular_attributes",
                    "path": pointer_child(&section_path, "attributes"),
                })),
                Some(serde_json::Value::Array(attributes)) => {
                    for (attribute_index, attribute) in attributes.iter().enumerate() {
                        push_unresolved_type_reasons(
                            attribute,
                            &pointer_child(
                                &pointer_child(&section_path, "attributes"),
                                &attribute_index.to_string(),
                            ),
                            &mut reasons,
                        );
                    }
                }
                _ => unreachable!("tabular attributes are normalized to an array or null"),
            }
        }
    }
    if truncated {
        reasons.push(serde_json::json!({ "code": "output_budget", "path": "" }));
    }
    serde_json::json!({
        "status": if reasons.is_empty() { "complete" } else { "partial" },
        "reasons": reasons,
    })
}

fn pointer_child(parent: &str, segment: &str) -> String {
    let escaped = segment.replace('~', "~0").replace('/', "~1");
    format!("{parent}/{escaped}")
}

fn push_unresolved_type_reasons(
    item: &serde_json::Value,
    path: &str,
    reasons: &mut Vec<serde_json::Value>,
) {
    if let Some(variants) = item.get("type_variants").and_then(serde_json::Value::as_array) {
        for (index, variant) in variants.iter().enumerate() {
            if variant.get("resolution").and_then(serde_json::Value::as_str) == Some("unresolved") {
                reasons.push(serde_json::json!({
                    "code": "unresolved_type",
                    "path": pointer_child(
                        &pointer_child(&pointer_child(path, "type_variants"), &index.to_string()),
                        "technical_name",
                    ),
                }));
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServiceKind {
    Http,
    Web,
    Integration,
}

fn is_defined_type(raw: &str) -> bool {
    matches!(raw.to_lowercase().as_str(), "определяемыйтип" | "definedtype" | "definedtypes")
}

/// The canonical name of a kind `tree` lists while `object` has no card for it.
/// Answering "not found" for such a kind would deny an object the tree has just shown.
fn kind_without_card(object_type: &str) -> Option<&'static str> {
    if is_defined_type(object_type) {
        return Some("ОпределяемыйТип");
    }
    if let Some(extra) = bsl_metadata::xml_parser::extra_child_kind_alias(object_type) {
        return Some(extra);
    }
    if object_type.eq_ignore_ascii_case("externaldatasources") {
        return Some(MdoType::ExternalDataSource.russian_name());
    }
    parse_source_mdo_type(object_type)
        .ok()
        .filter(|kind| *kind == MdoType::ExternalDataSource)
        .map(|kind| kind.russian_name())
}

fn kinds_with_card() -> Vec<&'static str> {
    MdoType::all()
        .iter()
        .copied()
        .chain([
            MdoType::ExternalDataProcessor,
            MdoType::ExternalReport,
            MdoType::EventSubscription,
            MdoType::Subsystem,
            MdoType::Role,
        ])
        .map(|kind| kind.russian_name())
        .chain(bsl_metadata::read_object::ReadObjectKind::ALL.map(|kind| kind.russian_name()))
        .chain(["РегламентноеЗадание", "HTTPСервис", "WebСервис", "СервисИнтеграции"])
        .filter(|kind| kind_without_card(kind).is_none())
        .collect()
}

/// [`parse_source_mdo_type`] for the `object` action, which also has to refuse a kind it
/// recognises but cannot show.
fn parse_card_mdo_type(object_type: &str) -> Result<MdoType, McpError> {
    if let Some(kind) = kind_without_card(object_type) {
        return Err(McpError::invalid_params(
            format!(
                "Карточка вида {kind} не поддерживается. Имена объектов вида выдаёт действие `tree` с `filter={kind}`. Виды с карточкой: {}.",
                kinds_with_card().join(", ")
            ),
            None,
        ));
    }
    parse_source_mdo_type(object_type).map_err(|e| McpError::invalid_params(e, None))
}

pub(crate) fn parse_source_mdo_type(raw: &str) -> Result<MdoType, String> {
    match raw.to_lowercase().as_str() {
        "subsystems" | "подсистемы" => Ok(MdoType::Subsystem),
        _ => raw.parse(),
    }
}

fn parse_service_kind(raw: &str) -> Option<ServiceKind> {
    match raw.to_lowercase().as_str() {
        "httpservice" | "httpservices" | "httpсервис" | "httpсервисы" => {
            Some(ServiceKind::Http)
        }
        "webservice" | "webservices" | "webсервис" | "webсервисы" => {
            Some(ServiceKind::Web)
        }
        "integrationservice" | "integrationservices" | "сервисинтеграции" | "сервисыинтеграции" => {
            Some(ServiceKind::Integration)
        }
        _ => None,
    }
}

fn dash(s: &str) -> &str {
    if s.is_empty() {
        "—"
    } else {
        s
    }
}

/// Walk a whole-configuration collection with a cancellation checkpoint per item.
///
/// These renderers only format what the substrate already holds: they run no salsa
/// query, so a cancelled request has no query boundary to unwind at and would list
/// every object in the configuration before anyone noticed. Every walk that scales with
/// configuration size goes through this iterator — the SELECTION of a category as much
/// as the listing of what it selected, because a category with no objects still costs a
/// full pass and never reaches the listing loop.
///
/// Where it deliberately does not go: rendering ONE entity — an object's attributes, a
/// register's dimensions, a service's operations. That work is bounded by the entity,
/// and the salsa query that resolved it is itself a checkpoint, so the only window left
/// is one object's worth of `writeln!`.
fn checkpointed<'a, I>(
    db: &'a ide::RootDatabaseImpl,
    items: I,
) -> impl Iterator<Item = I::Item> + 'a
where
    I: IntoIterator + 'a,
{
    items.into_iter().inspect(|_| salsa::Database::unwind_if_revision_cancelled(db))
}

/// A filtered listing must also enumerate the extension configurations: a base-only
/// answer looks complete, so an extension's own object reads as nonexistent.
pub(crate) fn get_metadata_tree(
    db: &ide::RootDatabaseImpl,
    config: &Configuration,
    extensions: &[(String, Configuration)],
    filter: Option<String>,
    max_output_tokens: usize,
) -> Result<CallToolResult, McpError> {
    let Some(ref raw_filter) = filter else {
        return Ok(tree::build_summary_tree_response(db, config, extensions, max_output_tokens));
    };

    let has_card = kind_without_card(&normalize_filter_category(raw_filter)).is_none();
    let note_for = |card_ok: bool| {
        if card_ok {
            "\n-- список усечён под max_output_tokens; повысьте бюджет или запросите объект действием `object` --\n"
        } else {
            "\n-- список усечён под max_output_tokens; повысьте бюджет для полного списка --\n"
        }
    };

    // 1. Try exact/plural category match across base + extensions.
    if !extensions.is_empty() {
        let mut out = String::new();
        let mut sections = Vec::new();
        let mut all_items = Vec::new();
        for (label, source) in std::iter::once((None, config))
            .chain(extensions.iter().map(|(name, config)| (Some(name.as_str()), config)))
        {
            if let Ok((listing, mut items)) = format_filtered_tree(db, source, raw_filter, label) {
                let scope = label.map_or_else(
                    || format!("Базовая конфигурация {}", source.name()),
                    |name| format!("Расширение {name}"),
                );
                let start = out.len();
                let _ = writeln!(out, "## {scope}\n");
                out.push_str(&listing);
                sections.push((start, scope));
                all_items.append(&mut items);
            }
        }
        if !out.is_empty() {
            let before = out.len();
            truncate_sections_to_budget(&mut out, &sections, max_output_tokens, has_card);
            let truncated = out.len() != before;
            if truncated {
                let kept_rows = out.lines().filter(|line| line.starts_with("- ")).count();
                all_items.truncate(kept_rows);
            }
            return Ok(tree::finalize_filtered_tree_response(
                out,
                raw_filter,
                "category",
                all_items,
                truncated,
                max_output_tokens,
            ));
        }
    } else if let Ok((mut out, mut items)) = format_filtered_tree(db, config, raw_filter, None) {
        let before = out.len();
        truncate_tree_to_wire_budget(&mut out, max_output_tokens, note_for(has_card));
        let truncated = out.len() != before;
        if truncated {
            let kept_rows = out.lines().filter(|line| line.starts_with("- ")).count();
            items.truncate(kept_rows);
        }
        return Ok(tree::finalize_filtered_tree_response(
            out,
            raw_filter,
            "category",
            items,
            truncated,
            max_output_tokens,
        ));
    }

    // 2. Fallback: case-insensitive substring match over object names across base + extensions.
    let mut sub_out = String::new();
    let mut sub_sections = Vec::new();
    let mut sub_items = Vec::new();
    for (label, source) in std::iter::once((None, config))
        .chain(extensions.iter().map(|(name, config)| (Some(name.as_str()), config)))
    {
        if let Some((listing, mut items)) =
            tree::format_substring_matches(db, source, raw_filter, label)
        {
            if !extensions.is_empty() {
                let scope = label.map_or_else(
                    || format!("Базовая конфигурация {}", source.name()),
                    |name| format!("Расширение {name}"),
                );
                let start = sub_out.len();
                let _ = writeln!(sub_out, "## {scope}\n");
                sub_out.push_str(&listing);
                sub_sections.push((start, scope));
            } else {
                sub_out.push_str(&listing);
            }
            sub_items.append(&mut items);
        }
    }
    if !sub_out.is_empty() {
        let sub_has_card = sub_items.iter().any(|item| {
            item.get("category")
                .and_then(serde_json::Value::as_str)
                .is_none_or(|cat| kind_without_card(cat).is_none())
        });
        let before = sub_out.len();
        if sub_sections.is_empty() {
            truncate_tree_to_wire_budget(&mut sub_out, max_output_tokens, note_for(sub_has_card));
        } else {
            truncate_sections_to_budget(
                &mut sub_out,
                &sub_sections,
                max_output_tokens,
                sub_has_card,
            );
        }
        let truncated = sub_out.len() != before;
        if truncated {
            let kept_rows = sub_out.lines().filter(|line| line.starts_with("- ")).count();
            sub_items.truncate(kept_rows);
        }
        return Ok(tree::finalize_filtered_tree_response(
            sub_out,
            raw_filter,
            "substring",
            sub_items,
            truncated,
            max_output_tokens,
        ));
    }

    let mut available: Vec<String> =
        tree::configuration_category_counts(Some(db), config).into_keys().collect();
    for (_, ext) in extensions {
        for key in tree::configuration_category_counts(Some(db), ext).into_keys() {
            if !available.contains(&key) {
                available.push(key);
            }
        }
    }
    available.sort();
    Err(McpError::invalid_params(
        format!(
            "По фильтру '{raw_filter}' не найдены ни категория, ни объекты. Доступные категории: {}. Вызовите metadata с action=\"tree\" без фильтра для списка категорий.",
            if available.is_empty() { "нет".to_owned() } else { available.join(", ") }
        ),
        None,
    ))
}

fn json_byte_len(byte: u8) -> usize {
    match byte {
        b'"' | b'\\' | b'\x08' | b'\x0c' | b'\n' | b'\r' | b'\t' => 2,
        0..0x20 => 6,
        _ => 1,
    }
}

/// Serialized byte length of `text` inside a JSON string literal (matching `serde_json`),
/// additive across slices so wire-budget cuts stay below `bound_source_response`'s ceiling.
fn json_string_body_bytes(text: &str) -> usize {
    text.bytes().map(json_byte_len).sum()
}

fn text_wire_budget(max_output_tokens: usize) -> usize {
    let ceiling = max_output_tokens.saturating_mul(4);
    let frame = crate::tools::response::serialized_bytes(&[ContentBlock::text("")]);
    ceiling.saturating_sub(frame)
}

/// Largest prefix of `out` whose JSON-escaped size fits `max_wire_bytes` without splitting a
/// line or detaching a two-line record's indented `ObjectBelonging=...` metadata line.
fn cut_within_wire_budget(out: &str, max_wire_bytes: usize) -> usize {
    let mut wire = 0usize;
    let mut cut = 0usize;
    for (offset, byte) in out.bytes().enumerate() {
        wire += json_byte_len(byte);
        if wire > max_wire_bytes {
            break;
        }
        if byte == b'\n' {
            let next = offset + 1;
            if !out[next..].starts_with("  ") {
                cut = next;
            }
        }
    }
    cut
}

/// Cut a single-section listing to the wire budget enforced by `bound_source_response`, keeping
/// two-line records intact and using `note` as the minimum floor.
fn truncate_tree_to_wire_budget(out: &mut String, max_output_tokens: usize, note: &str) {
    let wire_budget = text_wire_budget(max_output_tokens);
    if json_string_body_bytes(out) <= wire_budget {
        return;
    }
    let cut = cut_within_wire_budget(out, wire_budget.saturating_sub(json_string_body_bytes(note)));
    out.truncate(cut);
    out.push_str(note);
}

/// Cut a listing of `(start offset, name)` sections to the wire budget enforced by
/// `bound_source_response`, naming in the note every section that lost rows: a section dropped
/// whole otherwise reads as nonexistent. Like `truncate_text_to_budget`, the bare note is the
/// floor when the budget is smaller than the note itself.
fn truncate_sections_to_budget(
    out: &mut String,
    sections: &[(usize, String)],
    max_output_tokens: usize,
    has_card: bool,
) {
    let wire_budget = text_wire_budget(max_output_tokens);
    if json_string_body_bytes(out) <= wire_budget {
        return;
    }
    let bare_wire = json_string_body_bytes(&cut_sections_note(sections, 0, has_card));
    // Half of what the bare note leaves, so that the names do not displace all the rows.
    let every_name = " ()".len()
        + sections.iter().map(|(_, name)| json_string_body_bytes(name) + 2).sum::<usize>();
    let room = (wire_budget.saturating_sub(bare_wire) / 2).min(every_name);
    let mut cut = cut_within_wire_budget(out, wire_budget.saturating_sub(bare_wire + room));
    let mut whole = sections.iter().skip(1).filter(|(start, _)| *start <= cut).count();
    let mut note = cut_sections_note(&sections[whole..], room, has_card);
    // Give unused name-list bytes back to rows (when a long name did not fit or dropped out of
    // the note after advancing past another section).
    loop {
        let note_wire = json_string_body_bytes(&note);
        let expanded = cut_within_wire_budget(out, wire_budget.saturating_sub(note_wire));
        if expanded <= cut {
            break;
        }
        cut = expanded;
        let expanded_whole = sections.iter().skip(1).filter(|(start, _)| *start <= cut).count();
        if expanded_whole == whole {
            break;
        }
        whole = expanded_whole;
        let expanded_bare =
            json_string_body_bytes(&cut_sections_note(&sections[whole..], 0, has_card));
        let remaining =
            wire_budget.saturating_sub(json_string_body_bytes(&out[..cut]) + expanded_bare);
        note = cut_sections_note(&sections[whole..], remaining.min(room), has_card);
    }
    out.truncate(cut);
    out.push_str(&note);
}

/// The names take at most `room` JSON-encoded bytes; those that do not fit are counted.
fn cut_sections_note(sections: &[(usize, String)], room: usize, has_card: bool) -> String {
    let count = sections.len();
    let mut listed = String::new();
    let mut names = String::new();
    for (i, (_, name)) in sections.iter().enumerate() {
        if i > 0 {
            listed.push_str(", ");
        }
        listed.push_str(name);
        let candidate = match count - i - 1 {
            0 => format!(" ({listed})"),
            rest => format!(" ({listed} и ещё {rest})"),
        };
        if json_string_body_bytes(&candidate) > room {
            break;
        }
        names = candidate;
    }
    let tail = if has_card {
        "полный список даст больший `max_output_tokens`, отдельный объект — действие `object`"
    } else {
        "полный список даст больший `max_output_tokens`"
    };
    format!(
        "\n-- список усечён под max_output_tokens; разделов показано не полностью или не показано совсем: {count}{names}; {tail} --\n"
    )
}

/// Marks a row of an extension section that is not known to be the extension's own object.
/// The mark stays on the row itself, so truncation cannot separate it from the name.
fn belonging_mark(extension: bool, belonging: ObjectBelonging) -> String {
    if extension && belonging != ObjectBelonging::Own {
        format!(" [ObjectBelonging={belonging:?}]")
    } else {
        String::new()
    }
}

fn format_filtered_tree(
    db: &ide::RootDatabaseImpl,
    config: &Configuration,
    raw_category: &str,
    scope: Option<&str>,
) -> Result<(String, Vec<serde_json::Value>), McpError> {
    let extension = scope.is_some();
    let category = normalize_filter_category(raw_category);
    let category = category.as_str();
    let mut out = String::new();
    let mut items = Vec::new();
    let mut found = false;
    // The model does not keep the belonging of services, scheduled jobs, event
    // subscriptions, defined types and roles.
    let unknown = belonging_mark(extension, ObjectBelonging::Unknown);
    let unknown_belonging = extension.then_some(ObjectBelonging::Unknown);

    if let Ok(mdo_type) = category.parse::<MdoType>() {
        // The SELECTION walks the whole configuration too, and for a category with no
        // objects the listing loop below never runs — so the checkpoint has to be here,
        // not only on what survives the filter.
        let objects: Vec<_> = checkpointed(db, config.metadata_objects())
            .filter(|o| o.mdo_type == mdo_type)
            .collect();

        if !objects.is_empty() {
            found = true;
            let kind = mdo_type.russian_name();
            let _ = writeln!(out, "# {kind} ({})\n", objects.len());
            for obj in checkpointed(db, &objects) {
                let belonging = obj.object_belonging();
                let mark = belonging_mark(extension, belonging);
                if let Some(ref name_en) = obj.name_en {
                    let _ = writeln!(out, "- {} ({name_en}){mark}", obj.name);
                } else {
                    let _ = writeln!(out, "- {}{mark}", obj.name);
                }
                items.push(tree::tree_item_json(
                    kind,
                    &obj.name,
                    scope,
                    extension.then_some(belonging),
                ));
            }
        }

        let registers: Vec<_> =
            checkpointed(db, config.registers()).filter(|r| r.mdo_type() == mdo_type).collect();

        if !registers.is_empty() {
            found = true;
            let kind = mdo_type.russian_name();
            let _ = writeln!(out, "# {kind} ({})\n", registers.len());
            for reg in checkpointed(db, &registers) {
                let belonging = reg.object_belonging();
                let mark = belonging_mark(extension, belonging);
                let _ = writeln!(out, "- {}{mark}", reg.name());
                items.push(tree::tree_item_json(
                    kind,
                    reg.name(),
                    scope,
                    extension.then_some(belonging),
                ));
            }
        }
    }

    if !found {
        if let Some(kind) = parse_service_kind(category) {
            found = format_service_listing(db, config, kind, scope, &unknown, &mut out, &mut items);
        }
    }
    if !found {
        if let Some(kind) = bsl_metadata::read_object::ReadObjectKind::parse(category) {
            for object in
                checkpointed(db, config.read_objects()).filter(|object| object.kind == kind)
            {
                found = true;
                // Commands and pictures state their belonging on a line of their own.
                let detailed = matches!(
                    kind,
                    bsl_metadata::read_object::ReadObjectKind::CommonCommand
                        | bsl_metadata::read_object::ReadObjectKind::CommonPicture
                );
                let mark = belonging_mark(extension && !detailed, object.object_belonging);
                let _ = writeln!(
                    out,
                    "- {}.{}{mark}",
                    kind.russian_name(),
                    escape_markdown(&object.name)
                );
                if detailed {
                    let _ = writeln!(
                        out,
                        "  ObjectBelonging={:?}; UUID={}; ExtendedConfigurationObject={}",
                        object.object_belonging,
                        object.uuid,
                        object
                            .extended_configuration_object
                            .map(|id| id.to_string())
                            .as_deref()
                            .unwrap_or("unknown")
                    );
                }
                items.push(tree::tree_item_json(
                    kind.russian_name(),
                    &object.name,
                    scope,
                    extension.then_some(object.object_belonging),
                ));
            }
        }
    }

    if !found {
        match category.to_lowercase().as_str() {
            "scheduledjob" | "scheduledjobs" | "регламентноезадание" | "регламентныезадания" => {
                for job in checkpointed(db, config.scheduled_jobs()) {
                    found = true;
                    let _ = writeln!(out, "- {}{unknown}", escape_markdown(job.name()));
                    items.push(tree::tree_item_json(
                        "РегламентноеЗадание",
                        job.name(),
                        scope,
                        unknown_belonging,
                    ));
                }
            }
            "subsystem" | "subsystems" | "подсистема" | "подсистемы" => {
                for subsystem in checkpointed(db, config.subsystems()) {
                    found = true;
                    let _ = writeln!(out, "- {}", escape_markdown(subsystem.address()));
                    let _ = writeln!(
                        out,
                        "  ObjectBelonging={:?}; UUID={}; ExtendedConfigurationObject={}",
                        subsystem.object_belonging,
                        subsystem.uuid.map(|id| id.to_string()).as_deref().unwrap_or("unknown"),
                        subsystem
                            .extended_configuration_object
                            .map(|id| id.to_string())
                            .as_deref()
                            .unwrap_or("unknown")
                    );
                    items.push(tree::tree_item_json(
                        "Подсистема",
                        subsystem.address(),
                        scope,
                        extension.then_some(subsystem.object_belonging),
                    ));
                }
            }
            "общиемодули" | "общиймодуль" | "commonmodule" | "commonmodules" =>
            {
                let modules = config.common_modules();
                if !modules.is_empty() {
                    found = true;
                    let _ = writeln!(out, "# ОбщиеМодули ({})\n", modules.len());
                    for m in checkpointed(db, modules) {
                        let flags = format_common_module_flags(m);
                        let belonging = m.object_belonging();
                        let mark = belonging_mark(extension, belonging);
                        let _ = writeln!(out, "- {} {flags}{mark}", m.name());
                        items.push(tree::tree_item_json(
                            "ОбщийМодуль",
                            m.name(),
                            scope,
                            extension.then_some(belonging),
                        ));
                    }
                }
            }
            "подписканасобытие" | "eventsubscription" | "eventsubscriptions" => {
                let subs = config.event_subscriptions();
                if !subs.is_empty() {
                    found = true;
                    let _ = writeln!(out, "# ПодпискиНаСобытия ({})\n", subs.len());
                    for s in checkpointed(db, subs) {
                        let _ = writeln!(out, "- {}{unknown}", s.name());
                        items.push(tree::tree_item_json(
                            "ПодпискаНаСобытие",
                            s.name(),
                            scope,
                            unknown_belonging,
                        ));
                    }
                }
            }
            _ if is_defined_type(category) => {
                let types = config.defined_types();
                if !types.is_empty() {
                    found = true;
                    let _ = writeln!(out, "# ОпределяемыеТипы ({})\n", types.len());
                    for t in checkpointed(db, types) {
                        let _ = writeln!(out, "- {}{unknown}", t.name());
                        items.push(tree::tree_item_json(
                            "ОпределяемыйТип",
                            t.name(),
                            scope,
                            unknown_belonging,
                        ));
                    }
                }
            }
            "роль" | "role" | "roles" => {
                let roles = config.roles();
                if !roles.is_empty() {
                    found = true;
                    let _ = writeln!(out, "# Роли ({})\n", roles.len());
                    for r in checkpointed(db, roles) {
                        let _ = writeln!(out, "- {}{unknown}", r.name());
                        items.push(tree::tree_item_json(
                            "Роль",
                            r.name(),
                            scope,
                            unknown_belonging,
                        ));
                    }
                }
            }
            _ => {
                if let Some(canonical_kind) =
                    bsl_metadata::xml_parser::extra_child_kind_alias(category)
                {
                    found = tree::format_extra_child_category(
                        db,
                        config,
                        canonical_kind,
                        scope,
                        &unknown,
                        &mut out,
                        &mut items,
                    );
                }
            }
        }
    }

    if !found {
        return Err(McpError::invalid_params(
            format!("Категория '{raw_category}' не найдена. Вызовите metadata с action=\"tree\" без фильтра для списка категорий."),
            None,
        ));
    }

    Ok((out, items))
}

/// The whole-`Configuration` object formatter. Production resolves objects from the
/// resident substrate via [`object_from_db`] (sharing the `format_*` renderers below);
/// this variant is retained as the fixture-driven contract test for that formatting, so
/// it is test-only.
#[cfg(test)]
pub fn get_object_structure(
    config: &Configuration,
    object_type: &str,
    object_name: &str,
) -> Result<CallToolResult, McpError> {
    if source_cards::is_scheduled_job(object_type) {
        return config
            .find_scheduled_job(object_name)
            .map(source_cards::scheduled_job_response)
            .ok_or_else(|| {
                McpError::invalid_params(
                    format!("РегламентноеЗадание.{object_name} не найдено"),
                    None,
                )
            });
    }
    if let Some(kind) = bsl_metadata::read_object::ReadObjectKind::parse(object_type) {
        return config
            .find_read_object(kind, object_name)
            .map(|object| source_cards::read_object_response(object, &[]))
            .ok_or_else(|| {
                McpError::invalid_params(
                    format!("{}.{object_name} не найден", kind.russian_name()),
                    None,
                )
            });
    }
    if let Some(kind) = parse_service_kind(object_type) {
        return get_service_structure(config, kind, object_name);
    }

    let mdo_type: MdoType = parse_source_mdo_type(object_type)
        .map_err(|e: String| McpError::invalid_params(e, None))?;
    if mdo_type == MdoType::Subsystem {
        return config
            .subsystems()
            .iter()
            .find(|object| object.address().to_lowercase() == object_name.to_lowercase())
            .map(source_cards::subsystem_response)
            .ok_or_else(|| {
                McpError::invalid_params(format!("Подсистема.{object_name} не найдена"), None)
            });
    }

    // An event subscription is not a data-bearing object: it lives in its own catalog,
    // so it is looked up by name rather than via `find_metadata_object`/`find_register`.
    if mdo_type == MdoType::EventSubscription {
        return match config.find_event_subscription(object_name) {
            Some(sub) => Ok(CallToolResult::success(vec![ContentBlock::text(
                format_event_subscription_structure(sub),
            )])),
            None => Err(McpError::invalid_params(
                format!("ПодпискаНаСобытие.{} не найдена в конфигурации", object_name),
                None,
            )),
        };
    }

    if let Some(obj) = config.find_metadata_object(mdo_type, object_name) {
        if mdo_type == MdoType::ChartOfCharacteristicTypes {
            return source_cards::characteristic_type_response(obj, config, None);
        }
        return source_metadata_object_response(obj);
    }

    if let Some(reg) = config.find_register_by_type_and_name(mdo_type, object_name) {
        let mut register = reg.clone();
        register
            .resolve_recorder_type(|| config.recorders_for_register(mdo_type, reg.name()).to_vec());
        return source_register_response(&register);
    }

    Err(McpError::invalid_params(
        format!("Объект {}.{} не найден в конфигурации", mdo_type.russian_name(), object_name),
        None,
    ))
}

#[cfg(test)]
fn get_service_structure(
    config: &Configuration,
    kind: ServiceKind,
    object_name: &str,
) -> Result<CallToolResult, McpError> {
    match kind {
        ServiceKind::Http => match config.find_http_service(object_name) {
            Some(service) => Ok(CallToolResult::success(vec![ContentBlock::text(
                format_http_service_structure(service),
            )])),
            None => Err(McpError::invalid_params(
                format!("HTTPService.{object_name} не найден в конфигурации"),
                None,
            )),
        },
        ServiceKind::Web => match config.find_web_service(object_name) {
            Some(service) => Ok(CallToolResult::success(vec![ContentBlock::text(
                format_web_service_structure(service),
            )])),
            None => Err(McpError::invalid_params(
                format!("WebService.{object_name} не найден в конфигурации"),
                None,
            )),
        },
        ServiceKind::Integration => match config.find_integration_service(object_name) {
            Some(service) => Ok(CallToolResult::success(vec![ContentBlock::text(
                format_integration_service_structure(service),
            )])),
            None => Err(McpError::invalid_params(
                format!("IntegrationService.{object_name} не найден в конфигурации"),
                None,
            )),
        },
    }
}

fn format_event_subscription_structure(sub: &bsl_metadata::EventSubscription) -> String {
    let mut out = format!("# ПодпискаНаСобытие.{}\n\n", sub.name());
    writeln!(out, "- Источник: {}", dash(sub.source())).ok();
    writeln!(out, "- Событие: {}", dash(sub.event())).ok();
    writeln!(out, "- Обработчик: {}", dash(sub.handler_string())).ok();
    if let Some(handler) = sub.parse_handler() {
        writeln!(out, "  - Модуль: {}", handler.module_name).ok();
        writeln!(out, "  - Метод: {}", handler.method_name).ok();
    }
    out
}

fn format_http_service_structure(service: &bsl_metadata::HTTPService) -> String {
    let mut out = format!("# HTTPService.{}\n\n", service.name());
    let _ = writeln!(out, "- RootURL: {}", dash(service.root_url()));
    if let Some(uri) = service.uri() {
        let _ = writeln!(out, "- Модуль: {uri}");
    }

    let templates = service.url_templates();
    if !templates.is_empty() {
        let _ = writeln!(out, "\n## URLTemplates ({})\n", templates.len());
        for template in templates {
            let _ = writeln!(out, "### {}", template.name());
            let _ = writeln!(out, "- URLTemplate: {}", dash(template.template()));
            let methods = template.methods();
            if !methods.is_empty() {
                let _ = writeln!(out, "\n| Метод | HTTPMethod | Обработчик |");
                let _ = writeln!(out, "|-------|------------|------------|");
                for method in methods {
                    let _ = writeln!(
                        out,
                        "| {} | {} | {} |",
                        method.name(),
                        dash(method.http_method()),
                        dash(method.handler())
                    );
                }
            }
            out.push('\n');
        }
    }

    out
}

fn format_web_service_structure(service: &bsl_metadata::WebService) -> String {
    let mut out = format!("# WebService.{}\n\n", service.name());
    let _ = writeln!(out, "- Namespace: {}", dash(service.namespace()));
    if let Some(uri) = service.uri() {
        let _ = writeln!(out, "- Модуль: {uri}");
    }

    let operations = service.operations();
    if !operations.is_empty() {
        let _ = writeln!(out, "\n## Операции ({})\n", operations.len());
        let _ = writeln!(out, "| Операция | Обработчик | Параметры |");
        let _ = writeln!(out, "|----------|------------|-----------|");
        for operation in operations {
            let parameters = operation
                .parameters()
                .iter()
                .map(bsl_metadata::WebServiceParameter::name)
                .collect::<Vec<_>>()
                .join(", ");
            let _ = writeln!(
                out,
                "| {} | {} | {} |",
                operation.name(),
                dash(operation.procedure_name()),
                dash(&parameters)
            );
        }
    }

    out
}

fn format_integration_service_structure(service: &bsl_metadata::IntegrationService) -> String {
    let mut out = format!("# IntegrationService.{}\n\n", service.name());
    let channels = service.channels();
    if !channels.is_empty() {
        let _ = writeln!(out, "## Каналы ({})\n", channels.len());
        let _ = writeln!(out, "| Канал | ReceiveMessageProcessing |");
        let _ = writeln!(out, "|-------|--------------------------|");
        for channel in channels {
            let _ = writeln!(
                out,
                "| {} | {} |",
                channel.name(),
                dash(channel.receive_message_processing())
            );
        }
    }

    out
}

fn format_metadata_object_structure(
    obj: &bsl_metadata::MetadataObject,
    mdo_type: MdoType,
) -> String {
    let mut out = format!("# {}.{}\n\n", mdo_type.russian_name(), escape_markdown(&obj.name));
    let unresolved = metadata_object_type_reasons(obj);
    append_read_properties(&mut out, &obj.read_properties, mdo_type);

    if let Some(ref name_en) = obj.name_en {
        let _ = writeln!(out, "Английское имя: {}\n", escape_markdown(name_en));
    }

    if mdo_type == MdoType::Constant {
        let _ = writeln!(
            out,
            "Тип: {}\n",
            obj.constant_type.as_ref().map(format_source_type).as_deref().unwrap_or("unknown")
        );
    }

    append_type_completeness(&mut out, &unresolved);

    if !obj.attributes.is_empty() {
        let _ = writeln!(out, "## Реквизиты ({})\n", obj.attributes.len());
        let _ = writeln!(out, "| Имя | Тип |");
        let _ = writeln!(out, "|-----|-----|");
        for attr in &obj.attributes {
            let _ = writeln!(
                out,
                "| {} | {} |",
                escape_markdown(&attr.name),
                format_source_type(&attr.attr_type)
            );
        }
        out.push('\n');
    }

    if !obj.tabular_sections.is_empty() {
        let _ = writeln!(out, "## Табличные части ({})\n", obj.tabular_sections.len());
        for ts in &obj.tabular_sections {
            let _ = writeln!(out, "### {}\n", escape_markdown(ts.name()));
            if !ts.attributes().is_empty() {
                let _ = writeln!(out, "| Имя | Тип |");
                let _ = writeln!(out, "|-----|-----|");
                for attr in ts.attributes() {
                    let _ = writeln!(
                        out,
                        "| {} | {} |",
                        escape_markdown(attr.name()),
                        format_source_type(attr.attr_type())
                    );
                }
                out.push('\n');
            }
        }
    }

    if !obj.enum_values.is_empty() {
        let _ = writeln!(out, "## Значения перечисления ({})\n", obj.enum_values.len());
        for val in &obj.enum_values {
            if let Some(ref name_en) = val.name_en {
                let _ = writeln!(
                    out,
                    "- {} ({})",
                    escape_markdown(&val.name),
                    escape_markdown(name_en)
                );
            } else {
                let _ = writeln!(out, "- {}", escape_markdown(&val.name));
            }
        }
        out.push('\n');
    }

    if !obj.predefined_items.is_empty() {
        let _ = writeln!(out, "## Предопределённые элементы ({})\n", obj.predefined_items.len());
        for item in &obj.predefined_items {
            let _ = writeln!(out, "- {}", escape_markdown(&item.name));
        }
    }

    out
}

fn metadata_object_type_reasons(obj: &bsl_metadata::MetadataObject) -> Vec<(String, &'static str)> {
    let mut reasons = Vec::new();
    if obj.mdo_type == MdoType::Constant {
        match &obj.constant_type {
            Some(ty) => collect_type_reasons(ty, "Тип", &mut reasons),
            None => reasons.push(("Тип".to_owned(), "property_unavailable")),
        }
    }
    for attr in &obj.attributes {
        collect_type_reasons(&attr.attr_type, &format!("Реквизиты.{}", attr.name), &mut reasons);
    }
    for section in &obj.tabular_sections {
        for attr in section.attributes() {
            collect_type_reasons(
                attr.attr_type(),
                &format!("ТабличныеЧасти.{}.Реквизиты.{}", section.name(), attr.name()),
                &mut reasons,
            );
        }
    }
    reasons
}

fn collect_type_reasons(
    ty: &bsl_metadata::AttributeType,
    path: &str,
    reasons: &mut Vec<(String, &'static str)>,
) {
    use bsl_metadata::AttributeType;
    match ty {
        AttributeType::Unknown => reasons.push((path.to_string(), "technical_name_unavailable")),
        AttributeType::UnknownNamed(_) => {
            reasons.push((path.to_string(), "unknown_technical_name"))
        }
        AttributeType::Composite { types } => {
            for ty in types {
                collect_type_reasons(ty, path, reasons);
            }
        }
        _ => {}
    }
}

fn append_type_completeness(out: &mut String, reasons: &[(String, &'static str)]) {
    if reasons.is_empty() {
        out.push_str("Полнота типов: complete\n\n");
    } else {
        out.push_str("Полнота типов: partial\n");
        for (path, reason) in reasons {
            let _ = writeln!(out, "- {}: {reason}", escape_markdown(path));
        }
        out.push('\n');
    }
}

/// Markdown-safe by structure, not by presentation: object names are identifiers the
/// caller matches against the source configuration, so they travel verbatim — `_` and
/// `*` used to be escaped and made the names unmatchable (github#171). Only what would
/// corrupt the emitted structure is handled: the table cell separator (and the
/// backslash that could otherwise unescape it) and line breaks.
fn escape_markdown(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '|' => escaped.push_str("\\|"),
            '\n' | '\r' => escaped.push(' '),
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn format_source_type(ty: &bsl_metadata::AttributeType) -> String {
    use bsl_metadata::AttributeType;

    match ty {
        AttributeType::Composite { types } => {
            types.iter().map(format_source_type).collect::<Vec<_>>().join("; ")
        }
        AttributeType::UnknownNamed(presentation) => {
            format!("Не разрешён: {} (technical_name_unavailable)", escape_markdown(presentation))
        }
        AttributeType::Unknown => {
            "Не разрешён: неизвестный вариант (technical_name_unavailable)".to_string()
        }
        other => escape_markdown(&other.to_string()),
    }
}

fn format_register_structure(reg: &bsl_metadata::Register) -> String {
    let mut out =
        format!("# {}.{}\n\n", reg.mdo_type().russian_name(), escape_markdown(reg.name()));
    append_read_properties(&mut out, reg.read_properties(), reg.mdo_type());
    let mut reasons = Vec::new();
    for dim in reg.dimensions() {
        collect_type_reasons(
            &register_type(dim.attr_type(), dim.type_str()),
            &format!("Измерения.{}", dim.name()),
            &mut reasons,
        );
    }
    for res in reg.resources() {
        collect_type_reasons(
            &register_type(res.attr_type(), res.type_str()),
            &format!("Ресурсы.{}", res.name()),
            &mut reasons,
        );
    }
    for attr in reg.attributes() {
        collect_type_reasons(
            &register_type(attr.attr_type(), attr.type_str()),
            &format!("Реквизиты.{}", attr.name()),
            &mut reasons,
        );
    }
    append_type_completeness(&mut out, &reasons);

    if !reg.dimensions().is_empty() {
        let _ = writeln!(out, "## Измерения ({})\n", reg.dimensions().len());
        let _ = writeln!(out, "| Имя | Тип |");
        let _ = writeln!(out, "|-----|-----|");
        for dim in reg.dimensions() {
            let type_str = format_source_type(&register_type(dim.attr_type(), dim.type_str()));
            let _ = writeln!(out, "| {} | {} |", escape_markdown(dim.name()), type_str);
        }
        out.push('\n');
    }

    if !reg.resources().is_empty() {
        let _ = writeln!(out, "## Ресурсы ({})\n", reg.resources().len());
        let _ = writeln!(out, "| Имя | Тип |");
        let _ = writeln!(out, "|-----|-----|");
        for res in reg.resources() {
            let type_str = format_source_type(&register_type(res.attr_type(), res.type_str()));
            let _ = writeln!(out, "| {} | {} |", escape_markdown(res.name()), type_str);
        }
        out.push('\n');
    }

    if !reg.attributes().is_empty() {
        let _ = writeln!(out, "## Реквизиты ({})\n", reg.attributes().len());
        let _ = writeln!(out, "| Имя | Тип |");
        let _ = writeln!(out, "|-----|-----|");
        for attr in reg.attributes() {
            let type_str = format_source_type(&register_type(attr.attr_type(), attr.type_str()));
            let _ = writeln!(out, "| {} | {} |", escape_markdown(attr.name()), type_str);
        }
        out.push('\n');
    }

    if let Some(periodicity) = reg.periodicity() {
        let _ = writeln!(out, "Периодичность: {periodicity:?}");
    }
    if let Some(register_type) = reg.register_type() {
        let _ = writeln!(out, "Вид регистра: {register_type:?}");
    }

    out
}

fn register_type(
    parsed: Option<&bsl_metadata::AttributeType>,
    source: &str,
) -> bsl_metadata::AttributeType {
    parsed.cloned().unwrap_or_else(|| {
        if source.is_empty() {
            bsl_metadata::AttributeType::Unknown
        } else {
            bsl_metadata::AttributeType::UnknownNamed(source.to_string())
        }
    })
}

pub fn get_configuration_info(
    config: &Configuration,
    extensions: &[(String, Configuration)],
) -> Result<CallToolResult, McpError> {
    let base_categories = tree::configuration_category_counts(None, config);
    let total_objects: usize = base_categories.values().sum();

    let mut out = format!("# Конфигурация: {}\n\n", config.name());
    let _ = writeln!(out, "- UUID: {}", config.uuid());
    if let Some(version) = config.version() {
        let _ = writeln!(out, "- Версия: {}", escape_markdown(version));
    }
    if let Some(vendor) = config.vendor() {
        let _ = writeln!(out, "- Поставщик: {}", escape_markdown(vendor));
    }
    if let Some(script_variant) = config.script_variant() {
        let _ = writeln!(out, "- Вариант встроенного языка: {}", escape_markdown(script_variant));
    }
    let _ = writeln!(out, "- Всего объектов метаданных: {total_objects}");
    let _ = writeln!(out, "- Общие модули: {}", config.common_modules().len());
    let _ = writeln!(out, "- Объекты метаданных: {}", config.metadata_objects().len());
    let _ = writeln!(out, "- Регистры: {}", config.registers().len());
    let _ = writeln!(out, "- Подписки на события: {}", config.event_subscriptions().len());
    let _ = writeln!(out, "- Определяемые типы: {}", config.defined_types().len());
    let _ = writeln!(out, "- Регламентные задания: {}", config.scheduled_jobs().len());
    let _ = writeln!(out, "- Роли: {}", config.roles().len());
    let _ = writeln!(out, "- Подсистемы: {}", config.subsystems().len());
    for kind in bsl_metadata::read_object::ReadObjectKind::ALL {
        let _ = writeln!(
            out,
            "- {}: {}",
            kind.russian_name(),
            config.read_objects().iter().filter(|object| object.kind == kind).count()
        );
    }
    let _ = writeln!(out, "- HTTP-сервисы: {}", config.http_services().len());
    let _ = writeln!(out, "- Web-сервисы: {}", config.web_services().len());
    let _ = writeln!(out, "- Сервисы интеграции: {}", config.integration_services().len());
    for (category, count) in &base_categories {
        if bsl_metadata::xml_parser::extra_child_kind_alias(category).is_some() {
            let _ = writeln!(out, "- {category}: {count}");
        }
    }

    let mut ext_json = Vec::new();
    if !extensions.is_empty() {
        let _ = writeln!(out, "\n## Расширения ({})\n", extensions.len());
        for (name, ext_config) in extensions {
            let ext_objects: usize =
                tree::configuration_category_counts(None, ext_config).values().sum();
            match ext_config.version() {
                Some(ver) => {
                    let _ = writeln!(
                        out,
                        "- **{name}** (v{}): {ext_objects} объектов",
                        escape_markdown(ver)
                    );
                }
                None => {
                    let _ = writeln!(out, "- **{name}**: {ext_objects} объектов");
                }
            }
            ext_json.push(serde_json::json!({
                "name": name,
                "version": ext_config.version(),
                "total_objects": ext_objects,
            }));
        }
    }

    let compatibility = config.compatibility_mode();
    let modality = config.modality_use_mode();
    let _ = writeln!(
        out,
        "\nCompatibilityMode: {}\nModalityUseMode: {}\nИсточник: source",
        compatibility.unwrap_or("unknown"),
        modality.unwrap_or("unknown")
    );
    let mut reasons = Vec::new();
    if compatibility.is_none() {
        reasons.push(serde_json::json!({"code":"property_unavailable","path":"/configuration/compatibility_mode"}));
    }
    if modality.is_none() {
        reasons.push(serde_json::json!({"code":"property_unavailable","path":"/configuration/modality_use_mode"}));
    }
    Ok(crate::tools::response::structured_with_text(
        out,
        serde_json::json!({
            "schema_version":"2", "source":"source", "configuration": {
                "name":config.name(),
                "version":config.version(),
                "vendor":config.vendor(),
                "script_variant":config.script_variant(),
                "total_objects":total_objects,
                "compatibility_mode":compatibility,
                "modality_use_mode":modality,
                "extensions":ext_json,
            }, "completeness":{"status":if reasons.is_empty() {"complete"} else {"partial"},"reasons":reasons},"truncated":false
        }),
    ))
}

/// Read forms from disk. `source_root` MUST be the configuration root (the
/// `Configuration.xml`-bearing directory, e.g. `src/cf`) — passing the repo root when the
/// configuration is nested under `src/cf` makes every form look missing.
///
/// `object_name` is required for an object's forms (`<TypeDir>/<object>/Forms/…`) but ignored
/// for `CommonForm`, which is a top-level form with no parent object (`CommonForms/<Form>/…`).
#[cfg(test)]
pub(crate) fn get_form_structure(
    source_root: Option<&std::path::Path>,
    object_type: &str,
    object_name: Option<&str>,
    form_name: Option<&str>,
) -> Result<CallToolResult, McpError> {
    let root = source_root.ok_or_else(|| {
        McpError::invalid_params("Configuration root не задан, формы недоступны", None)
    })?;

    // CommonForm has no parent object: its forms live directly under `CommonForms/<Form>`,
    // not `<TypeDir>/<object>/Forms/<Form>`, so it takes a distinct path and no `object_name`.
    // `to_lowercase` (not `eq_ignore_ascii_case`) so the Cyrillic alias folds case too.
    if matches!(object_type.to_lowercase().as_str(), "commonform" | "общаяформа") {
        let common_forms = bsl_conventions::find_child_ci(root, "CommonForms")
            .unwrap_or_else(|| root.join("CommonForms"));
        return forms_in_container(&common_forms, form_name, "ОбщаяФорма");
    }

    let object_name = object_name.ok_or_else(|| {
        McpError::invalid_params(
            "'object_name' обязателен для форм объекта (кроме CommonForm)",
            None,
        )
    })?;
    let type_dir = mdo_type_to_dir(object_type).ok_or_else(|| {
        McpError::invalid_params(format!("Неизвестный тип объекта: {object_type}"), None)
    })?;

    let type_root =
        bsl_conventions::find_child_ci(root, type_dir).unwrap_or_else(|| root.join(type_dir));
    let object_dir = type_root.join(object_name);
    let forms_dir = bsl_conventions::find_child_ci(
        &object_dir,
        bsl_conventions::ConventionalName::Forms.canonical(),
    )
    .unwrap_or_else(|| object_dir.join(bsl_conventions::ConventionalName::Forms.canonical()));
    forms_in_container(&forms_dir, form_name, &format!("{object_type}.{object_name}"))
}

/// Read a single form (when `form_name` is given) or list every form directory inside
/// `container` (`.../Forms` for an object, `CommonForms` for a common form). `title` labels
/// the listing header and the empty-set error.
#[cfg(test)]
fn forms_in_container(
    container: &std::path::Path,
    form_name: Option<&str>,
    title: &str,
) -> Result<CallToolResult, McpError> {
    if !container.exists() {
        return Err(McpError::invalid_params(
            format!("Каталог форм не найден: {}", container.display()),
            None,
        ));
    }

    if let Some(fname) = form_name {
        let form_dir = container.join(fname);
        let form_xml_path = bsl_conventions::resolve_chain_ci(
            &form_dir,
            &[
                bsl_conventions::ConventionalName::Ext.canonical(),
                bsl_conventions::ConventionalName::FormXml.canonical(),
            ],
        )
        .unwrap_or_else(|| {
            form_dir
                .join(bsl_conventions::ConventionalName::Ext.canonical())
                .join(bsl_conventions::ConventionalName::FormXml.canonical())
        });
        if !form_xml_path.exists() {
            return Err(McpError::invalid_params(
                format!("Форма не найдена: {}", form_xml_path.display()),
                None,
            ));
        }
        let xml = stdx::read_gate::read_to_string(&form_xml_path)
            .map_err(|e| McpError::internal_error(format!("Ошибка чтения формы: {e}"), None))?;
        let form = bsl_metadata::xml_parser::parse_form_xml(&xml)
            .map_err(|e| McpError::internal_error(format!("Ошибка разбора формы: {e}"), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(format_form(&form, Some(fname)))]))
    } else {
        let mut form_names = Vec::new();
        if let Ok(entries) = std::fs::read_dir(container) {
            for entry in entries.flatten() {
                if entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                    if let Some(name) = entry.file_name().to_str() {
                        form_names.push(name.to_string());
                    }
                }
            }
        }
        form_names.sort();

        if form_names.is_empty() {
            return Err(McpError::invalid_params(format!("Формы не найдены для {title}"), None));
        }

        let mut out = format!("# Формы {title}\n\n");
        for name in &form_names {
            let _ = writeln!(out, "- {name}");
        }
        let _ =
            writeln!(out, "\nИспользуйте `form_name` для получения структуры конкретной формы.");
        Ok(CallToolResult::success(vec![ContentBlock::text(out)]))
    }
}

/// Render a parsed form. `requested_name` is the form name the caller asked for: `Ext/Form.xml`
/// holds the managed-form *content* (items, attributes, handlers) but not the form's own name or
/// UUID — those live in the parent object's metadata — so the parsed name is usually empty and
/// the UUID nil. Fall back to the requested name for the heading, and label a nil UUID as
/// unavailable instead of printing a misleading all-zero one.
#[cfg(test)]
fn format_form(form: &bsl_metadata::Form, requested_name: Option<&str>) -> String {
    let title = match (form.name(), requested_name) {
        (name, _) if !name.is_empty() => name,
        (_, Some(requested)) => requested,
        (_, None) => "<имя недоступно>",
    };
    let mut out = format!("# Форма: {title}\n\n");
    let _ = writeln!(out, "- Тип: {:?}", form.form_type());
    let uuid = form.uuid();
    if uuid.is_nil() {
        let _ = writeln!(out, "- UUID: недоступен (хранится в метаданных объекта, не в Form.xml)");
    } else {
        let _ = writeln!(out, "- UUID: {uuid}");
    }

    if !form.attributes.is_empty() {
        let _ = writeln!(out, "\n## Реквизиты формы ({})\n", form.attributes.len());
        for attr in &form.attributes {
            let main_marker = if attr.is_main { " (основной)" } else { "" };
            let _ = writeln!(out, "- {}{}: {}", attr.name, main_marker, attr.attr_type);
            for col in &attr.columns {
                let _ = writeln!(out, "    - {}: {}", col.name, col.attr_type);
            }
        }
    }

    let elements = form.elements();
    if !elements.is_empty() {
        let _ = writeln!(out, "\n## Элементы ({})\n", elements.len());
        let _ = writeln!(out, "| Имя | DataPath |");
        let _ = writeln!(out, "|-----|----------|");
        for el in elements {
            let dp = el.data_path.as_deref().unwrap_or("—");
            let _ = writeln!(out, "| {} | {dp} |", el.name);
        }
    }

    if !form.event_handlers.is_empty() {
        let _ = writeln!(out, "\n## Обработчики событий ({})\n", form.event_handlers.len());
        for h in &form.event_handlers {
            let _ = writeln!(out, "- {}", h.handler_name);
        }
    }

    if !form.command_handlers.is_empty() {
        let _ = writeln!(out, "\n## Обработчики команд ({})\n", form.command_handlers.len());
        for h in &form.command_handlers {
            let _ = writeln!(out, "- {h}");
        }
    }

    out
}

/// Whether the `object` action can resolve `object_type`, mirroring [`object_from_db`]'s
/// dispatch order: a service kind (`parse_service_kind`) FIRST, then an [`MdoType`]. The
/// force-rescan miss-retry gate uses this so it cannot drift from what the resolver
/// actually accepts — `MdoType::from_str` has NO service variants, so gating on it alone
/// would never retry a just-added HTTP/Web/Integration service (they'd stay "not found"
/// until the next periodic drift poll, unlike catalogs/registers/subscriptions). A kind
/// without a card is not resolvable either: no re-scan gives it one.
pub(crate) fn is_resolvable_object_type(object_type: &str) -> bool {
    parse_service_kind(object_type).is_some()
        || parse_card_mdo_type(object_type).is_ok()
        || source_cards::is_scheduled_job(object_type)
        || bsl_metadata::read_object::ReadObjectKind::parse(object_type).is_some()
}

/// The `metadata object` action reading the resident host: resolve the object across the
/// base configuration and every extension (a point-lookup on the per-MDO substrate, never
/// a whole-config load) and format it. The db counterpart of [`get_object_structure`];
/// they share the `format_*` renderers. Extension-merged visibility, so an object defined
/// only in an extension is found (wider than the retired base-only read).
pub fn object_from_db(
    db: &ide::RootDatabaseImpl,
    object_type: &str,
    object_name: &str,
) -> Result<CallToolResult, McpError> {
    if source_cards::is_scheduled_job(object_type) {
        return db
            .resolve_scheduled_job_across_roots(object_name)
            .map(|job| source_cards::scheduled_job_response(&job))
            .ok_or_else(|| {
                McpError::invalid_params(
                    format!("РегламентноеЗадание.{object_name} не найдено"),
                    None,
                )
            });
    }
    if let Some(kind) = bsl_metadata::read_object::ReadObjectKind::parse(object_type) {
        return db
            .resolve_read_object_across_roots(kind, object_name)
            .map(|(object, roots)| source_cards::read_object_response(&object, &roots))
            .ok_or_else(|| {
                McpError::invalid_params(
                    format!("{}.{object_name} не найден", kind.russian_name()),
                    None,
                )
            });
    }
    if let Some(kind) = parse_service_kind(object_type) {
        return service_from_db(db, kind, object_name);
    }

    let mdo_type = parse_card_mdo_type(object_type)?;
    if mdo_type == MdoType::Subsystem {
        return db
            .resolve_subsystem_across_roots(object_name)
            .map(|object| source_cards::subsystem_response(&object))
            .ok_or_else(|| {
                McpError::invalid_params(format!("Подсистема.{object_name} не найдена"), None)
            });
    }

    if mdo_type == MdoType::EventSubscription {
        return match db.resolve_event_subscription_across_roots(object_name) {
            Some(sub) => Ok(CallToolResult::success(vec![ContentBlock::text(
                format_event_subscription_structure(&sub),
            )])),
            None => Err(McpError::invalid_params(
                format!("ПодпискаНаСобытие.{object_name} не найдена в конфигурации"),
                None,
            )),
        };
    }

    if mdo_type == MdoType::CommonModule {
        return db
            .resolve_common_module_across_roots(object_name)
            .map(|(composed, roots)| source_cards::common_module_response(&composed, &roots))
            .ok_or_else(|| {
                McpError::invalid_params(
                    format!("Объект ОбщийМодуль.{object_name} не найден в конфигурации"),
                    None,
                )
            });
    }

    if let Some(obj) = db.resolve_metadata_object_across_roots(mdo_type, object_name) {
        if mdo_type == MdoType::ChartOfCharacteristicTypes {
            let roots = db
                .designer_config_paths()
                .into_iter()
                .map(|(_, path)| path.to_string_lossy().into_owned())
                .collect();
            return source_cards::characteristic_type_response(
                &obj,
                &ide::AcrossRootsQueryResolver::new(db),
                Some(roots),
            );
        }
        return source_metadata_object_response(&obj);
    }

    if let Some(reg) = db.resolve_register_across_roots(mdo_type, object_name) {
        return source_register_response(&reg);
    }

    Err(McpError::invalid_params(
        format!("Объект {}.{} не найден в конфигурации", mdo_type.russian_name(), object_name),
        None,
    ))
}

pub(crate) fn chart_of_accounts_from_db_in(
    db: &ide::RootDatabaseImpl,
    root_id: &str,
    exact_path: Option<&std::path::Path>,
    name: &str,
) -> Result<CallToolResult, McpError> {
    let object = db
        .resolve_metadata_object_for_inspection_root_path(
            root_id,
            exact_path,
            MdoType::ChartOfAccounts,
            name,
        )
        .map_err(|error| McpError::invalid_params(error, None))?
        .ok_or_else(|| McpError::invalid_params(format!("ПланСчетов.{name} не найден"), None))?;
    source_metadata_object_response(&object)
}

fn service_from_db(
    db: &ide::RootDatabaseImpl,
    kind: ServiceKind,
    object_name: &str,
) -> Result<CallToolResult, McpError> {
    match kind {
        ServiceKind::Http => match db.resolve_http_service_across_roots(object_name) {
            Some(service) => Ok(CallToolResult::success(vec![ContentBlock::text(
                format_http_service_structure(&service),
            )])),
            None => Err(McpError::invalid_params(
                format!("HTTPService.{object_name} не найден в конфигурации"),
                None,
            )),
        },
        ServiceKind::Web => match db.resolve_web_service_across_roots(object_name) {
            Some(service) => Ok(CallToolResult::success(vec![ContentBlock::text(
                format_web_service_structure(&service),
            )])),
            None => Err(McpError::invalid_params(
                format!("WebService.{object_name} не найден в конфигурации"),
                None,
            )),
        },
        ServiceKind::Integration => {
            match db.resolve_integration_service_across_roots(object_name) {
                Some(service) => Ok(CallToolResult::success(vec![ContentBlock::text(
                    format_integration_service_structure(&service),
                )])),
                None => Err(McpError::invalid_params(
                    format!("IntegrationService.{object_name} не найден в конфигурации"),
                    None,
                )),
            }
        }
    }
}

/// The base configuration plus each extension's, sourced from the resident db's Channel-2
/// `load_configuration` query (Salsa-cached, invalidated by metadata drift). The `tree`
/// and `info` enumeration payload — which inherently needs whole-config counts — after
/// the `MetadataCache` retirement. `object` never calls this (it stays on the substrate).
#[cfg(test)]
pub(crate) fn configs_from_db(
    db: &ide::RootDatabaseImpl,
) -> (Configuration, Vec<(String, Configuration)>) {
    configs_from_db_with_roots(db, None)
}

pub(crate) fn configs_from_db_with_roots(
    db: &ide::RootDatabaseImpl,
    workspace_roots: Option<&bsl_search::WorkspaceRoots>,
) -> (Configuration, Vec<(String, Configuration)>) {
    let paths = db.designer_config_paths();
    let snapshot = db.workspace_configs_snapshot();
    let effective_ids = disk_probe::effective_root_ids(&snapshot, workspace_roots);
    let base = paths
        .iter()
        .find(|(label, _)| label.is_none())
        .map(|(_, p)| (*db.configuration_for_root(p)).clone())
        .unwrap_or_else(|| Configuration::new("Configuration"));
    let extensions = paths
        .iter()
        .filter_map(|(label, p)| label.as_deref().map(|name| (name, p)))
        .map(|(name, p)| {
            let display = snapshot
                .paths
                .iter()
                .position(|(_, sp)| sp == p)
                .map(|idx| effective_ids[idx].clone())
                .unwrap_or_else(|| name.to_owned());
            (display, (*db.configuration_for_root(p)).clone())
        })
        .collect();
    (base, extensions)
}

/// A "still loading, retry shortly" envelope for a metadata call issued while the resident
/// db is building (or rebuilding after an idle eviction). Never a hard "not loaded" error —
/// the resident becomes ready, OR fails and is retried on its own backoff, so the answer is
/// always either "ask again in a moment" or "here is why it stopped and when the next try
/// comes". A `status` of `failed` (with `error` and `retry_after_ms`) is a build that did not
/// finish; it is not an eternal wait, and it is not terminal either.
///
/// The machine-readable body has the same shape `diagnostics` returns — only `detail`
/// differs, naming this tool's view of the one build — so "not ready" is recognized by one
/// field check across every tool reading the resident. The Russian
/// sentence stays the text block instead of the JSON mirror `graph`/`diagnostics` emit:
/// `metadata` is a text tool (its answers are listings, not JSON), and a consumer that
/// matched the sentence before the envelope existed keeps working while it migrates to
/// `structuredContent`.
pub fn loading(report: &crate::diagnostics_state::StatusReport) -> CallToolResult {
    let mut msg = String::from("Метаданные загружаются, повторите запрос через несколько секунд.");
    if let Some(ms) = report.elapsed_ms {
        let _ = write!(msg, " (идёт загрузка, {ms} мс)");
    }
    crate::tools::response::structured_with_text(
        msg,
        crate::tools::resident::loading_body(
            report,
            "resident analysis database is building; retry shortly",
        ),
    )
}

#[cfg(test)]
fn fixture_config() -> Configuration {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../bsl-metadata/fixtures/designer");
    bsl_metadata::load_from_directory(path).expect("failed to load fixture configuration")
}

fn mdo_type_to_dir(object_type: &str) -> Option<&'static str> {
    match object_type.to_lowercase().as_str() {
        "catalog" | "справочник" => Some("Catalogs"),
        "document" | "документ" => Some("Documents"),
        "documentjournal" | "журналдокументов" => Some("DocumentJournals"),
        "dataprocessor" | "обработка" => Some("DataProcessors"),
        "report" | "отчет" | "отчёт" => Some("Reports"),
        "externaldataprocessor" | "внешняяобработка" => {
            Some("ExternalDataProcessors")
        }
        "externalreport" | "внешнийотчет" | "внешнийотчёт" => {
            Some("ExternalReports")
        }
        "enum" | "перечисление" => Some("Enums"),
        "chartofcharacteristictypes" | "планвидовхарактеристик" => {
            Some("ChartsOfCharacteristicTypes")
        }
        "chartofaccounts" | "плансчетов" => Some("ChartsOfAccounts"),
        "chartofcalculationtypes" | "планвидоврасчета" | "планвидоврасчёта" => {
            Some("ChartsOfCalculationTypes")
        }
        "informationregister" | "регистрсведений" => Some("InformationRegisters"),
        "accumulationregister" | "регистрнакопления" => {
            Some("AccumulationRegisters")
        }
        "accountingregister" | "регистрбухгалтерии" => {
            Some("AccountingRegisters")
        }
        "calculationregister" | "регистррасчета" | "регистррасчёта" => {
            Some("CalculationRegisters")
        }
        "exchangeplan" | "планобмена" => Some("ExchangePlans"),
        "businessprocess" | "бизнеспроцесс" => Some("BusinessProcesses"),
        "task" | "задача" => Some("Tasks"),
        "eventsubscription" | "подписканасобытие" => Some("EventSubscriptions"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extract_text(result: &CallToolResult) -> &str {
        result.content[0].as_text().expect("expected text content").text.as_str()
    }

    #[test]
    fn source_metadata_renders_each_union_variant_and_marks_unresolved_types() {
        fn config_with_union(type_entries: &str) -> bsl_metadata::Configuration {
            let dir = stdx::test_temp::tempdir().expect("source fixture tempdir");
            std::fs::create_dir_all(dir.path().join("Catalogs")).expect("Catalogs directory");
            std::fs::write(
                dir.path().join("Configuration.xml"),
                "<Configuration><Name>ТестоваяКонфигурация</Name></Configuration>",
            )
            .expect("Configuration.xml");

            let catalog = |name: &str, uuid: &str, children: &str| {
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:cfg="http://v8.1c.ru/8.1/data/enterprise/current-config" version="2.10">
  <Catalog uuid="{uuid}">
    <Properties><Name>{name}</Name><Synonym><v8:item><v8:lang>ru</v8:lang><v8:content>Общее представление</v8:content></v8:item></Synonym></Properties>
    <ChildObjects>{children}</ChildObjects>
  </Catalog>
</MetaDataObject>"#
                )
            };
            for (name, uuid) in [
                ("А", "00000000-0000-0000-0000-000000000001"),
                ("Б", "00000000-0000-0000-0000-000000000002"),
            ] {
                let xml = catalog(name, uuid, "");
                std::fs::write(dir.path().join("Catalogs").join(format!("{name}.xml")), xml)
                    .expect("write target catalog");
            }
            let attribute = format!(
                r#"<Attribute uuid="00000000-0000-0000-0000-000000000004"><Properties><Name>Вариант</Name><Synonym/><Type>{type_entries}</Type></Properties></Attribute>"#
            );
            let xml =
                catalog("ТестовыйКаталог", "00000000-0000-0000-0000-000000000003", &attribute);
            std::fs::write(dir.path().join("Catalogs/ТестовыйКаталог.xml"), xml)
                .expect("write catalog with union");
            bsl_metadata::load_from_directory(dir.path()).expect("load source fixture")
        }

        let complete_config = config_with_union(
            "<v8:Type>cfg:CatalogRef.А</v8:Type><v8:Type>cfg:CatalogRef.Б</v8:Type>",
        );
        let complete =
            get_object_structure(&complete_config, "Справочник", "ТестовыйКаталог").unwrap();
        let complete = extract_text(&complete);
        assert!(complete.contains("| Вариант | Справочник.А; Справочник.Б |"), "{complete}");
        assert!(complete.contains("Полнота типов: complete"), "{complete}");

        let partial_config = config_with_union(
            "<v8:Type>cfg:CatalogRef.А</v8:Type><v8:Type>d5p1:FutureType</v8:Type>",
        );
        let partial =
            get_object_structure(&partial_config, "Справочник", "ТестовыйКаталог").unwrap();
        let partial = extract_text(&partial);
        assert!(
            partial.contains("| Вариант | Справочник.А; Не разрешён: d5p1:FutureType (technical_name_unavailable) |"),
            "{partial}"
        );
        assert!(
            partial.contains("Полнота типов: partial\n- Реквизиты.Вариант: unknown_technical_name"),
            "{partial}"
        );
    }

    /// Имена — идентификаторы для последующих вызовов, и `_`/`*` в них не
    /// экранируются; экранирование осталось только структурным (github#171).
    #[test]
    fn names_travel_verbatim_and_only_structure_is_escaped() {
        assert_eq!(
            escape_markdown("Номенклатура_С_Подчёркиванием"),
            "Номенклатура_С_Подчёркиванием"
        );
        assert_eq!(escape_markdown("Тип*Звёздочка"), "Тип*Звёздочка");
        assert_eq!(escape_markdown("a|b"), "a\\|b");
        // Обратный слэш перед `|` обязан удвоиться: иначе `\|` из имени
        // «разэкранировался» бы и пайп разорвал ячейку.
        assert_eq!(escape_markdown("a\\|b"), "a\\\\\\|b");
        assert_eq!(escape_markdown("a\nb"), "a b");
        assert_eq!(escape_markdown("a\\b"), "a\\\\b");
    }

    /// Подчёркивание в имени объекта и реквизита доезжает до вывода дословно:
    /// агент сопоставляет эти имена с исходной конфигурацией и не должен
    /// разбирать экранирование (github#171).
    #[test]
    fn object_and_attribute_names_with_underscores_stay_verbatim() {
        use bsl_metadata::metadata_object::MdoType;
        use bsl_metadata::{Attribute, AttributeType, Configuration, MetadataObject};

        let mut config = Configuration::new("Тест");
        let mut object = MetadataObject::new(MdoType::Catalog, "Номенклатура_С_Подчёркиванием");
        object.add_attribute(Attribute {
            name: "Характеристика_НДС".into(),
            name_en: None,
            attr_type: AttributeType::String { length: Some(20) },
        });
        config.add_metadata_object(object);

        let result =
            get_object_structure(&config, "Справочник", "Номенклатура_С_Подчёркиванием").unwrap();
        let text = extract_text(&result);

        assert!(text.contains("# Справочник.Номенклатура_С_Подчёркиванием"), "{text}");
        assert!(text.contains("Характеристика_НДС"), "{text}");
        assert!(!text.contains('\\'), "имена обязаны ехать дословно: {text}");
    }

    #[test]
    fn source_type_completeness_uses_qualified_paths_for_sections_and_registers() {
        use bsl_metadata::{
            metadata_object::MdoType,
            register::{Register, RegisterResource},
            tabular_section::{TabularSection, TabularSectionAttribute},
            AttributeType, Configuration, MetadataObject,
        };

        let mut config = Configuration::new("Тест");
        let mut object = MetadataObject::new(MdoType::Catalog, "Справочник");
        for (uuid, section_name) in [
            ("00000000-0000-0000-0000-000000000001", "Товары"),
            ("00000000-0000-0000-0000-000000000002", "Услуги"),
        ] {
            let mut section = TabularSection::new(uuid.parse().unwrap(), section_name);
            section.set_attributes(vec![TabularSectionAttribute::new(
                uuid.parse().unwrap(),
                "Сумма|Итого",
                AttributeType::Unknown,
            )]);
            object.add_tabular_section(section);
        }
        config.add_metadata_object(object);

        let mut unknown_resource = RegisterResource::new(
            "00000000-0000-0000-0000-000000000004".parse().unwrap(),
            "Будущий|Ресурс",
        );
        unknown_resource.set_attr_type(AttributeType::UnknownNamed("future|type".into()));
        let mut known_resource = RegisterResource::new(
            "00000000-0000-0000-0000-000000000005".parse().unwrap(),
            "Количество",
        );
        known_resource.set_attr_type(AttributeType::String { length: Some(20) });
        config.add_register(
            Register::builder()
                .name("Продажи")
                .mdo_type(MdoType::InformationRegister)
                .add_resource(known_resource)
                .add_resource(unknown_resource)
                .build(),
        );

        let object_text = get_object_structure(&config, "Справочник", "Справочник").unwrap();
        let object_text = extract_text(&object_text);
        assert!(object_text.contains("Полнота типов: partial\n- ТабличныеЧасти.Товары.Реквизиты.Сумма\\|Итого: technical_name_unavailable\n- ТабличныеЧасти.Услуги.Реквизиты.Сумма\\|Итого: technical_name_unavailable"), "{object_text}");
        assert!(
            object_text.find("Полнота типов").unwrap()
                < object_text.find("## Табличные части").unwrap(),
            "{object_text}"
        );
        assert!(
            object_text.contains(
                "| Сумма\\|Итого | Не разрешён: неизвестный вариант (technical_name_unavailable) |"
            ),
            "{object_text}"
        );

        let register_text = get_object_structure(&config, "РегистрСведений", "Продажи").unwrap();
        let register_text = extract_text(&register_text);
        assert!(
            register_text.contains(
                "Полнота типов: partial\n- Ресурсы.Будущий\\|Ресурс: unknown_technical_name"
            ),
            "{register_text}"
        );
        assert!(
            register_text.find("Полнота типов").unwrap()
                < register_text.find("## Ресурсы").unwrap(),
            "{register_text}"
        );
        assert!(
            register_text.contains(
                "| Будущий\\|Ресурс | Не разрешён: future\\|type (technical_name_unavailable) |"
            ),
            "{register_text}"
        );
        assert!(register_text.contains("| Количество | Строка(20) |"), "{register_text}");
    }

    #[test]
    fn source_register_recorder_reports_known_document_or_partial() {
        let mut config = Configuration::new("Base");
        let register = bsl_metadata::xml_parser::parse_information_register_xml(
            r#"<MetaDataObject><InformationRegister uuid="00000000-0000-0000-0000-000000000001"><Properties><Name>Prices</Name><WriteMode>RecorderSubordinate</WriteMode><InformationRegisterPeriodicity>Day</InformationRegisterPeriodicity></Properties></InformationRegister></MetaDataObject>"#,
        )
        .unwrap();
        config.add_register(register);
        let response = get_object_structure(&config, "InformationRegister", "Prices").unwrap();
        let body = response.structured_content.unwrap();
        let attributes = body["object"]["attributes"].as_array().unwrap();
        let index = attributes.iter().position(|field| field["name"] == "Регистратор").unwrap();
        assert!(body["completeness"]["reasons"].as_array().unwrap().iter().any(|reason| {
            reason["path"] == format!("/object/attributes/{index}/type")
                && reason["code"] == "unknown_technical_name"
        }));

        let mut writer = bsl_metadata::MetadataObject::new(MdoType::Document, "Writer");
        writer.set_register_records(vec![(MdoType::InformationRegister, "Prices".into())]);
        config.add_metadata_object(writer);
        let response = get_object_structure(&config, "InformationRegister", "Prices").unwrap();
        let body = response.structured_content.as_ref().unwrap();
        assert_eq!(
            body["object"]["attributes"][index]["type"],
            serde_json::json!({"Ref":{"mdo_type":"Document","name":"Writer"}}),
        );
        assert!(extract_text(&response).contains("Writer"));
    }

    /// Every listing a cancelled `metadata` call can enter stops at its first item
    /// instead of enumerating the configuration for a response nobody will read.
    ///
    /// One filter per branch, because the branches name different collections and a
    /// checkpoint on one says nothing about the next. What a pre-cancelled token cannot
    /// reach is a SECOND loop on the same path — the first one unwinds before it — so
    /// the summary's register pass and the extension summary are covered by entry only;
    /// they walk the same iterator, and it is the iterator that carries the checkpoint.
    #[test]
    fn a_cancelled_listing_stops_at_the_first_item() {
        let config = fixture_config();
        let db = ide::RootDatabaseImpl::new();
        salsa::Database::cancellation_token(&db).cancel();

        // Each entry names the collection the branch walks; a branch whose collection is
        // empty in the fixture would answer "category not found" and the assertion says so.
        for filter in [
            None,
            Some("Справочник"),
            Some("РегистрСведений"),
            Some("ОбщийМодуль"),
            Some("ПодпискаНаСобытие"),
            Some("Роль"),
            Some("HTTPСервис"),
            Some("WebСервис"),
            Some("СервисИнтеграции"),
        ] {
            let filter = filter.map(str::to_string);
            let got = salsa::Cancelled::catch(std::panic::AssertUnwindSafe(|| {
                get_metadata_tree(&db, &config, &[], filter.clone(), usize::MAX)
            }));
            assert!(
                matches!(got, Err(salsa::Cancelled::Local)),
                "filter {filter:?} rendered its whole listing after the request was cancelled"
            );
        }

        let got = salsa::Cancelled::catch(std::panic::AssertUnwindSafe(|| {
            get_metadata_tree(
                &db,
                &Configuration::new("Base"),
                &[("Расширение".to_owned(), config.clone())],
                None,
                usize::MAX,
            )
        }));
        assert!(
            matches!(got, Err(salsa::Cancelled::Local)),
            "the extension summary counted every object after the request was cancelled"
        );

        // The SELECTION of a category with no objects, on a configuration with no
        // registers either: every later loop is empty, so this input can only be
        // answered by the checkpoint on the selection itself. On the full fixture the
        // register selection unwinds first and hides whether this one exists at all.
        let objects_only = objects_only_config();
        let got = salsa::Cancelled::catch(std::panic::AssertUnwindSafe(|| {
            get_metadata_tree(&db, &objects_only, &[], Some("ПланОбмена".to_string()), usize::MAX)
        }));
        assert!(
            matches!(got, Err(salsa::Cancelled::Local)),
            "the category selection walked every object after the request was cancelled"
        );
    }

    /// The designer fixture with its registers left out — see the test above for why
    /// their absence is the point.
    fn objects_only_config() -> Configuration {
        let dir = stdx::test_temp::tempdir().expect("tempdir");
        let fixture = std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../bsl-metadata/fixtures/designer"
        ));
        std::fs::copy(fixture.join("Configuration.xml"), dir.path().join("Configuration.xml"))
            .expect("copy");
        copy_tree(&fixture.join("Catalogs"), &dir.path().join("Catalogs"));
        let config = bsl_metadata::load_from_directory(dir.path()).expect("load");
        assert!(
            config.registers().is_empty() && !config.metadata_objects().is_empty(),
            "the stand must have objects and no registers, or it proves nothing"
        );
        config
    }

    fn copy_tree(from: &std::path::Path, to: &std::path::Path) {
        std::fs::create_dir_all(to).expect("mkdir");
        for entry in std::fs::read_dir(from).expect("read_dir").flatten() {
            let target = to.join(entry.file_name());
            if entry.file_type().expect("file_type").is_dir() {
                copy_tree(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), target).expect("copy");
            }
        }
    }

    #[test]
    fn live_predefined_accounts_keep_runtime_identity_and_code_selection() {
        let object = serde_json::from_str(include_str!(
            "../../../onec-client/tests/fixtures/live_predefined_accounts.json"
        ))
        .unwrap();
        let card = live_metadata_object_response(Some("test"), object, 6_000).unwrap();
        let body = card.structured_content.as_ref().unwrap();
        let accounts = body["object"]["predefined_accounts"].as_array().unwrap();
        assert_eq!(accounts.len(), 2);
        assert!(accounts[0].get("uuid").is_none());
        assert_eq!(accounts[0]["runtime_reference"]["parent_known_empty"], true);
        assert_eq!(
            accounts[1]["runtime_reference"]["parent_uuid"],
            accounts[0]["runtime_reference"]["uuid"]
        );
        let selected = select_predefined_account(card.clone(), "10").unwrap();
        assert_eq!(
            selected.structured_content.as_ref().unwrap()["query_schema_readiness"],
            "not_checked"
        );
        let account = &selected.structured_content.as_ref().unwrap()["object"];
        assert_eq!(account["name"], "Assets");
        assert_eq!(account["off_balance"], false);
        assert_eq!(account["accounting_flags"][0]["enabled"], false);
        assert_eq!(
            account["ext_dimension_types"][0]["predefined_name"],
            "ChartOfCharacteristicTypes.OwnKinds.Second"
        );
        assert_eq!(account["ext_dimension_types"][1]["turnover"], true);
        assert_eq!(
            selected.structured_content.as_ref().unwrap()["completeness"]["status"],
            "complete"
        );
        assert!(selected
            .content
            .iter()
            .filter_map(|item| item.as_text())
            .any(|text| text.text.contains("runtime_reference")));
        assert!(select_predefined_account(card.clone(), "Assets").is_err());
        let mut duplicate = card;
        duplicate.structured_content.as_mut().unwrap()["object"]["predefined_accounts"][1]
            ["code"] = serde_json::json!("10");
        let error = select_predefined_account(duplicate, "10").unwrap_err();
        assert_eq!(error.data.unwrap()["reason"], "ambiguous_account_code");
    }

    #[test]
    fn live_predefined_accounts_keep_legacy_empty_and_unknown_states_distinct() {
        let mut fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../onec-client/tests/fixtures/live_predefined_accounts.json"
        ))
        .unwrap();
        let card = |value| {
            live_metadata_object_response(None, serde_json::from_value(value).unwrap(), 6_000)
                .unwrap()
        };
        let mut legacy = fixture.clone();
        legacy.as_object_mut().unwrap().remove("predefined_accounts");
        let legacy = card(legacy);
        let error = select_predefined_account(legacy, "10").unwrap_err();
        assert_eq!(error.data.unwrap()["reason"], "metadata_property_unavailable");
        let mut empty = fixture.clone();
        empty["predefined_accounts"] = serde_json::json!([]);
        let empty = card(empty);
        assert_eq!(
            empty.structured_content.as_ref().unwrap()["object"]["predefined_accounts"],
            serde_json::json!([])
        );
        let reasons = empty.structured_content.as_ref().unwrap()["completeness"]["reasons"]
            .as_array()
            .unwrap();
        assert!(!reasons.iter().any(|reason| reason["path"] == "/predefined_accounts"));
        let error = select_predefined_account(empty, "10").unwrap_err();
        assert!(error.data.is_none());

        fixture["predefined_accounts"][0]["runtime_reference"] = serde_json::json!({});
        fixture["predefined_accounts"][0]["off_balance"] = serde_json::Value::Null;
        fixture["predefined_accounts"][0]["accounting_flags"][0]["enabled"] =
            serde_json::Value::Null;
        fixture["predefined_accounts"][0]["ext_dimension_types"][0]["turnover"] =
            serde_json::Value::Null;
        fixture["predefined_accounts"][1]["code"] = serde_json::Value::Null;
        let unknown = card(fixture);
        let selected = select_predefined_account(unknown.clone(), "10").unwrap();
        let body = selected.structured_content.as_ref().unwrap();
        assert!(body["object"]["runtime_reference"]["parent_known_empty"].is_null());
        assert!(body["object"]["off_balance"].is_null());
        assert_eq!(body["completeness"]["status"], "partial");
        let reasons = body["completeness"]["reasons"].as_array().unwrap();
        for path in [
            "/object/runtime_reference/uuid",
            "/object/runtime_reference/parent_known_empty",
            "/object/off_balance",
            "/object/accounting_flags/0/enabled",
            "/object/ext_dimension_types/0/turnover",
        ] {
            assert!(reasons.iter().any(|reason| reason["path"] == path), "missing {path}");
        }
        let error = select_predefined_account(unknown, "not-known").unwrap_err();
        assert_eq!(error.data.unwrap()["reason"], "incomplete_predefined_set");
    }

    #[test]
    fn live_predefined_accounts_mark_invalid_runtime_identity_without_rewriting_it() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../onec-client/tests/fixtures/live_predefined_accounts.json"
        ))
        .unwrap();
        for (field, bad_value) in [
            ("/runtime_reference/uuid", ""),
            ("/runtime_reference/uuid", "not-a-uuid"),
            ("/runtime_reference/uuid", "00000000-0000-0000-0000-000000000000"),
            ("/runtime_reference/parent_uuid", "22222222-2222-4222-8222-222222222222"),
            ("/runtime_reference/parent_uuid", "wrong-parent-uuid"),
            ("/ext_dimension_types/0/runtime_ref_uuid", ""),
            ("/ext_dimension_types/0/runtime_ref_uuid", "wrong-dimension-uuid"),
            ("/ext_dimension_types/0/runtime_ref_uuid", "00000000-0000-0000-0000-000000000000"),
        ] {
            let mut raw = fixture.clone();
            *raw["predefined_accounts"][0].pointer_mut(field).unwrap() =
                serde_json::json!(bad_value);
            let card =
                live_metadata_object_response(None, serde_json::from_value(raw).unwrap(), 6_000)
                    .unwrap();
            let card_body = card.structured_content.as_ref().unwrap();
            let card_path = format!("/predefined_accounts/0{field}");
            assert!(
                card_body["completeness"]["reasons"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|reason| reason["code"] == "invalid_runtime_identity"
                        && reason["path"] == card_path),
                "missing card reason for {field}={bad_value:?}"
            );
            let selected = select_predefined_account(card, "10").unwrap();
            let body = selected.structured_content.as_ref().unwrap();
            assert_eq!(body["object"].pointer(field), Some(&serde_json::json!(bad_value)));
            assert_eq!(body["completeness"]["status"], "partial");
            assert!(body["completeness"]["reasons"]
                .as_array()
                .unwrap()
                .iter()
                .any(|reason| reason["code"] == "invalid_runtime_identity"
                    && reason["path"] == format!("/object{field}")));
            assert!(selected.content[0].as_text().unwrap().text.contains(bad_value));
        }
        let mut valid = fixture;
        valid["predefined_accounts"][0]["runtime_reference"]["uuid"] =
            serde_json::json!("AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAAA");
        let card =
            live_metadata_object_response(None, serde_json::from_value(valid).unwrap(), 6_000)
                .unwrap();
        let selected = select_predefined_account(card, "10").unwrap();
        assert_eq!(
            selected.structured_content.as_ref().unwrap()["completeness"]["status"],
            "complete"
        );
        assert_eq!(
            selected.structured_content.as_ref().unwrap()["object"]["runtime_reference"]["uuid"],
            "AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAAA"
        );
    }

    #[test]
    fn live_predefined_accounts_preserve_successful_empty_native_names() {
        let mut fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../onec-client/tests/fixtures/live_predefined_accounts.json"
        ))
        .unwrap();
        fixture["predefined_accounts"][0]["ext_dimension_types"][0]["predefined_name"] =
            serde_json::json!("");
        let card =
            live_metadata_object_response(None, serde_json::from_value(fixture).unwrap(), 6_000)
                .unwrap();
        let selected = select_predefined_account(card, "10").unwrap();
        let body = selected.structured_content.as_ref().unwrap();
        assert_eq!(body["object"]["ext_dimension_types"][0]["predefined_name"], "");
        assert_eq!(body["completeness"]["status"], "complete");
        assert!(selected.content[0].as_text().unwrap().text.contains("\"predefined_name\": \"\""));
    }

    #[test]
    fn live_predefined_accounts_respect_the_public_payload_budget() {
        let mut fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../onec-client/tests/fixtures/live_predefined_accounts.json"
        ))
        .unwrap();
        let account = fixture["predefined_accounts"][0].clone();
        fixture["predefined_accounts"] = serde_json::Value::Array(
            (0..40)
                .map(|index| {
                    let mut account = account.clone();
                    account["name"] = serde_json::json!(format!("Own{index}"));
                    account["code"] = serde_json::json!(index.to_string());
                    account
                })
                .collect(),
        );
        let card =
            live_metadata_object_response(None, serde_json::from_value(fixture).unwrap(), 700)
                .unwrap();
        assert!(live_result_payload_bytes(&card) <= 2_800);
        assert_eq!(card.structured_content.as_ref().unwrap()["truncated"], true);
        let error = select_predefined_account(card, "not-known").unwrap_err();
        assert_eq!(error.data.unwrap()["reason"], "incomplete_predefined_set");
    }

    fn live_fill_value_fixture() -> serde_json::Value {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../bsl-analyzer/tests/fixtures/live_metadata_read_properties.json"
        ))
        .unwrap();
        let mut raw = fixture["catalog"].clone();
        let proof = serde_json::json!({"metadata_type":"Catalog", "metadata_name":"OwnCountries",
            "predefined_name":"OwnCountry", "runtime_ref_uuid":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"});
        let value = serde_json::json!({"type_name":"{}CatalogRef.OwnCountries",
            "value":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa","nil":false,"fields":[],
            "runtime_predefined_identity":proof});
        raw["read_properties"]["members"][0]["fill_value"] = value.clone();
        raw
    }

    #[test]
    fn live_fill_value_preserves_verified_runtime_predefined_identity() {
        let raw = live_fill_value_fixture();
        let value = raw["read_properties"]["members"][0]["fill_value"].clone();
        let response =
            live_metadata_object_response(None, serde_json::from_value(raw).unwrap(), 6_000)
                .unwrap();
        let body = response.structured_content.as_ref().unwrap();
        assert_eq!(body["object"]["read_properties"]["members"][0]["fill_value"], value);
        let text_body: serde_json::Value =
            serde_json::from_str(&response.content[0].as_text().unwrap().text).unwrap();
        assert_eq!(text_body, *body);
    }

    #[test]
    fn live_fill_value_marks_inconsistent_native_identity_without_rewriting_raw_facts() {
        for (field, bad) in [
            ("/runtime_predefined_identity/metadata_type", serde_json::json!("Document")),
            ("/runtime_predefined_identity/metadata_name", serde_json::json!("OtherCountries")),
            ("/runtime_predefined_identity/predefined_name", serde_json::json!("")),
            ("/runtime_predefined_identity/predefined_name", serde_json::json!("bad.name")),
            ("/runtime_predefined_identity/runtime_ref_uuid", serde_json::json!("not-a-uuid")),
            (
                "/runtime_predefined_identity/runtime_ref_uuid",
                serde_json::json!("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"),
            ),
            ("/type_name", serde_json::json!("{urn:unsupported}CatalogRef.OwnCountries")),
            ("/value", serde_json::json!("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb")),
            ("/nil", serde_json::json!(true)),
            (
                "/fields",
                serde_json::json!([["Nested", {"type_name":null,"value":"x","nil":false,"fields":[]}]]),
            ),
        ] {
            let mut raw = live_fill_value_fixture();
            let value = &mut raw["read_properties"]["members"][0]["fill_value"];
            *value.pointer_mut(field).unwrap() = bad;
            let expected = value.clone();
            let response =
                live_metadata_object_response(None, serde_json::from_value(raw).unwrap(), 6_000)
                    .unwrap();
            let body = response.structured_content.as_ref().unwrap();
            assert_eq!(body["object"]["read_properties"]["members"][0]["fill_value"], expected);
            assert_eq!(body["completeness"]["status"], "partial");
            assert!(
                body["completeness"]["reasons"].as_array().unwrap().iter().any(|reason| reason
                    ["code"]
                    == "invalid_runtime_predefined_identity"
                    && reason["path"]
                        == "/read_properties/members/0/fill_value/runtime_predefined_identity"),
                "no native proof refusal for {field}"
            );
            let text: serde_json::Value =
                serde_json::from_str(&response.content[0].as_text().unwrap().text).unwrap();
            assert_eq!(text, *body);
        }
    }

    #[test]
    fn live_fill_value_distinguishes_unavailable_catalog_binding_from_inapplicable_proofs() {
        for (ty, value, unavailable) in [
            ("{}CatalogRef.OwnCountries", "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa", true),
            ("{}CatalogRef.OwnCountries", "00000000-0000-0000-0000-000000000000", false),
            ("{http://www.w3.org/2001/XMLSchema}string", "", false),
            ("{}EnumRef.OwnEnum", "First", false),
            (
                "{http://v8.1c.ru/8.3/xcf/readable}DesignTimeRef",
                "Catalog.OwnCountries.OwnCountry",
                false,
            ),
        ] {
            let mut raw = live_fill_value_fixture();
            let value = serde_json::json!({"type_name":ty,"value":value,"nil":false,"fields":[]});
            raw["read_properties"]["members"][0]["fill_value"] = value.clone();
            let response =
                live_metadata_object_response(None, serde_json::from_value(raw).unwrap(), 6_000)
                    .unwrap();
            let body = response.structured_content.as_ref().unwrap();
            assert_eq!(body["object"]["read_properties"]["members"][0]["fill_value"], value);
            assert_eq!(
                body["completeness"]["reasons"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|reason| reason["code"] == "runtime_predefined_identity_unavailable"
                        && reason["path"] == "/read_properties/members/0/fill_value"),
                unavailable,
                "{ty}"
            );
        }
    }

    #[test]
    fn live_object_serializes_versioned_normalized_variants() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../bsl-analyzer/tests/fixtures/live_metadata_type_variants.json"
        ))
        .unwrap();
        let object: onec_client::MetadataStructureResult =
            serde_json::from_value(fixture["ru"].clone()).unwrap();
        let result = live_metadata_object_response(Some("test"), object, 6_000).unwrap();
        let body = result.structured_content.unwrap();

        assert_eq!(body["schema_version"], "2");
        assert_eq!(body["source"], "infobase");
        assert_eq!(body["connection"], "test");
        assert!(body["object"].get("futureField").is_none());
        let attributes = body["object"]["Реквизиты"].as_array().unwrap();
        assert_eq!(attributes[0]["type_variants"][0]["resolution"], "source");
        let attribute = |name| attributes.iter().find(|item| item["name"] == name).unwrap();
        assert_eq!(
            attribute("Unsupported")["type_variants"][0]["reason"],
            "technical_name_unavailable"
        );
        assert_eq!(
            attribute("FutureUnknown")["type_variants"][0]["reason"],
            "unknown_technical_name"
        );
        let sections = body["object"]["ТабличныеЧасти"].as_array().unwrap();
        let rows = sections.iter().find(|item| item["name"] == "Rows").unwrap();
        assert_eq!(rows["attributes"][0]["type_variants"].as_array().unwrap().len(), 2);
        assert_eq!(
            sections.iter().find(|item| item["name"] == "EmptyRows").unwrap()["attributes"],
            serde_json::json!([])
        );
        assert_eq!(body["completeness"]["status"], "partial");
        let reasons = body["completeness"]["reasons"].as_array().unwrap();
        assert!(reasons.iter().any(|reason| {
            reason["code"] == "unresolved_type"
                && reason["path"] == "/ТабличныеЧасти/0/attributes/1/type_variants/0/technical_name"
        }));
        for reason in reasons {
            let path = reason["path"].as_str().expect("reason path is a JSON Pointer");
            if path.is_empty() {
                continue;
            }
            assert!(body["object"].pointer(path).is_some(), "unresolved {path} in {body}");
        }

        let legacy: onec_client::MetadataStructureResult = serde_json::from_str(include_str!(
            "../../../bsl-analyzer/tests/fixtures/live_metadata_legacy.json"
        ))
        .unwrap();
        let legacy = live_metadata_object_response(Some("test"), legacy, 6_000).unwrap();
        let legacy = legacy.structured_content.unwrap();
        assert_eq!(legacy["object"]["ТабличныеЧасти"][0]["attributes"], serde_json::Value::Null);
        assert_eq!(legacy["completeness"]["status"], "partial");
        let legacy_reason = legacy["completeness"]["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .find(|reason| reason["code"] == "legacy_tabular_attributes")
            .expect("legacy attributes reason");
        assert_eq!(legacy_reason["code"], "legacy_tabular_attributes");
        assert_eq!(legacy_reason["path"], "/ТабличныеЧасти/0/attributes");
        assert!(legacy["object"].pointer(legacy_reason["path"].as_str().unwrap()).is_some());

        let escaping = serde_json::json!({ "a~/b": true });
        let escaped_pointer = pointer_child("", "a~/b");
        assert_eq!(escaped_pointer, "/a~0~1b");
        assert_eq!(escaping.pointer(&escaped_pointer), Some(&serde_json::Value::Bool(true)));

        let mut large = object_from_fixture();
        large.attributes = (0..100)
            .map(|index| onec_client::MetadataStructureItem {
                name: format!("Attribute{index}"),
                synonym: String::new(),
                type_name: Some("Строка".to_string()),
                type_variants: vec![onec_client::MetadataTypeVariant {
                    technical_name: Some("Строка".to_string()),
                    presentation: "Строка".to_string(),
                    resolution: "source",
                    reason: None,
                }],
            })
            .collect();
        let fitted = live_metadata_object_response(Some("test"), large, 700).unwrap();
        assert!(live_result_payload_bytes(&fitted) <= 700 * 4);
        let fitted_body = fitted.structured_content.as_ref().unwrap();
        assert_eq!(fitted_body["truncated"], true);
        assert_eq!(fitted_body["completeness"]["status"], "partial");
        assert!(fitted_body["completeness"]["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| { reason["code"] == "output_budget" && reason["path"] == "" }));
        for reason in fitted_body["completeness"]["reasons"].as_array().unwrap() {
            if reason["code"] == "output_budget" {
                assert_eq!(reason["path"], "");
            } else {
                assert!(
                    fitted_body["object"].pointer(reason["path"].as_str().unwrap()).is_some(),
                    "unresolved path after budget truncation: {reason} in {fitted_body}"
                );
            }
        }

        let error =
            live_metadata_object_response(Some("test"), object_from_fixture(), 0).unwrap_err();
        assert_eq!(error.code.0, -32602);
        assert_eq!(error.data.as_ref().unwrap()["reason"], "budget_too_small");
        let minimum = error.data.unwrap()["minimum_output_tokens"].as_u64().unwrap() as usize;
        assert!(minimum > 0);
        assert!(live_metadata_object_response(Some("test"), object_from_fixture(), minimum).is_ok());
    }

    fn object_from_fixture() -> onec_client::MetadataStructureResult {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../bsl-analyzer/tests/fixtures/live_metadata_type_variants.json"
        ))
        .unwrap();
        serde_json::from_value(fixture["ru"].clone()).unwrap()
    }

    #[test]
    fn live_synonym_current_locale_stays_partial_after_typed_normalization() {
        let mut object = object_from_fixture();
        object.read_properties = Some(
            serde_json::json!({"synonym":{"ru":""},"synonym_complete":false,"members":[{"path":["Attribute","Code"],"synonym":{"ru":"Код"},"synonym_complete":false}]}),
        );
        let response = live_metadata_object_response(Some("test"), object, 6000).unwrap();
        let body = response.structured_content.unwrap();
        assert_eq!(body["object"]["read_properties"]["synonym"]["ru"], "");
        assert_eq!(body["object"]["read_properties"]["synonym_complete"], false);
        let reasons = body["completeness"]["reasons"].as_array().unwrap();
        assert!(reasons.iter().any(|reason| reason["path"] == "/read_properties/synonym_complete"));
        assert!(reasons
            .iter()
            .any(|reason| reason["path"] == "/read_properties/members/0/synonym_complete"));
        assert_eq!(body["completeness"]["status"], "partial");
    }

    #[test]
    fn live_read_properties_fixture_preserves_empty_fill_values_and_enum_values() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../bsl-analyzer/tests/fixtures/live_metadata_read_properties.json"
        ))
        .unwrap();
        let mut bodies = serde_json::Map::new();
        for kind in ["catalog", "independent_register", "enum", "legacy"] {
            let object: onec_client::MetadataStructureResult =
                serde_json::from_value(fixture[kind].clone()).unwrap();
            let result = live_metadata_object_response(Some("test"), object, 6000).unwrap();
            let body = result.structured_content.unwrap();
            assert_eq!(body["completeness"]["status"], "partial", "{kind}");
            bodies.insert(kind.into(), body);
        }
        let catalog = &bodies["catalog"]["object"]["read_properties"];
        assert_eq!(catalog["code_allowed_length"], "Fixed");
        assert_eq!(catalog["members"][0]["use_mode"], "ForFolderAndItem");
        assert_eq!(catalog["members"][0]["synonym"]["ru"], "");
        assert_eq!(catalog["members"][0]["fill_value"]["nil"], false);
        assert_eq!(catalog["members"][0]["fill_value"]["value"], "");
        let register = &bodies["independent_register"]["object"];
        assert_eq!(register["СтандартныеРеквизиты"], serde_json::json!([]));
        assert_eq!(register["read_properties"]["write_mode"], "Independent");
        assert_eq!(register["read_properties"]["periodicity"], "Nonperiodical");
        assert_eq!(register["read_properties"]["members"][1]["fill_value"]["nil"], true);
        assert_eq!(bodies["enum"]["object"]["enum_values"].as_array().unwrap().len(), 2);
        assert_eq!(bodies["enum"]["object"]["enum_values"][1]["synonym"], "");
        assert_eq!(bodies["legacy"]["object"]["read_properties"], serde_json::Value::Null);
    }

    #[test]
    fn live_metadata_does_not_attest_query_schema_readiness() {
        let object =
            live_metadata_object_response(Some("test"), object_from_fixture(), 6_000).unwrap();
        let tree = live_metadata_tree_response(
            Some("test"),
            onec_client::MetadataListResult { items: Vec::new(), returned: 0, truncated: false },
            6_000,
        )
        .unwrap();
        for response in [object, tree] {
            let body = response.structured_content.as_ref().unwrap();
            assert_eq!(body["source"], "infobase");
            assert_eq!(body["query_schema_readiness"], "not_checked");
            let text: serde_json::Value =
                serde_json::from_str(&response.content[0].as_text().unwrap().text).unwrap();
            assert_eq!(text, *body);
        }
    }

    #[test]
    fn live_tree_budget_keeps_whole_items_and_recounts_service_truncation() {
        let result = onec_client::MetadataListResult {
            items: (0..100)
                .map(|index| onec_client::MetadataListItem {
                    name: format!("Имя{index}"),
                    full_name: format!("Справочник.Имя{index}"),
                    synonym: "Значение".repeat(20),
                })
                .collect(),
            returned: 777,
            truncated: true,
        };
        let fitted = live_metadata_tree_response(Some("test"), result, 700).unwrap();
        assert!(live_result_payload_bytes(&fitted) <= 700 * 4);
        let body = fitted.structured_content.as_ref().unwrap();
        assert_eq!(body["schema_version"], "2");
        assert_eq!(body["query_schema_readiness"], "not_checked");
        assert_eq!(body["returned"], body["items"].as_array().unwrap().len());
        assert_eq!(body["truncated"], true);
        let error = live_metadata_tree_response(
            Some("test"),
            onec_client::MetadataListResult { items: Vec::new(), returned: 0, truncated: false },
            0,
        )
        .unwrap_err();
        assert_eq!(error.code.0, -32602);
        assert_eq!(error.data.as_ref().unwrap()["reason"], "budget_too_small");
        let minimum = error.data.unwrap()["minimum_output_tokens"].as_u64().unwrap() as usize;
        assert!(minimum > 0);
        let minimum_response = live_metadata_tree_response(
            Some("test"),
            onec_client::MetadataListResult { items: Vec::new(), returned: 0, truncated: false },
            minimum,
        )
        .unwrap();
        assert_eq!(minimum_response.structured_content.unwrap()["schema_version"], "2");
    }

    #[test]
    fn live_object_budget_never_splits_union_or_tabular_section() {
        let mut union = object_from_fixture();
        union.standard_attributes.clear();
        union.attributes.clear();
        union.dimensions.clear();
        union.resources.clear();
        union.tabular_sections.clear();
        union.attributes.push(onec_client::MetadataStructureItem {
            name: "БольшойСоставнойТип".into(),
            synonym: String::new(),
            type_name: Some("Составной".into()),
            type_variants: vec![
                onec_client::MetadataTypeVariant {
                    technical_name: Some("СправочникСсылка.А".into()),
                    presentation: "А".repeat(2_000),
                    resolution: "source",
                    reason: None,
                },
                onec_client::MetadataTypeVariant {
                    technical_name: Some("СправочникСсылка.Б".into()),
                    presentation: "Б".repeat(2_000),
                    resolution: "source",
                    reason: None,
                },
            ],
        });
        let fitted_union = live_metadata_object_response(Some("test"), union, 700).unwrap();
        assert!(live_result_payload_bytes(&fitted_union) <= 700 * 4);
        let union_body = fitted_union.structured_content.as_ref().unwrap();
        assert!(union_body["object"]["Реквизиты"].as_array().unwrap().is_empty());
        assert!(union_body["truncated"].as_bool().unwrap());
        assert_eq!(
            union_body["completeness"]["reasons"].as_array().unwrap().last().unwrap()["path"],
            ""
        );

        let mut section = object_from_fixture();
        section.standard_attributes.clear();
        section.attributes.clear();
        section.dimensions.clear();
        section.resources.clear();
        section.tabular_sections = vec![onec_client::MetadataTabularSection {
            name: "ОченьБольшаяТабличнаяЧасть".into(),
            synonym: String::new(),
            attributes: Some(vec![onec_client::MetadataStructureItem {
                name: "ОченьБольшойРеквизит".into(),
                synonym: String::new(),
                type_name: Some("Строка".into()),
                type_variants: vec![onec_client::MetadataTypeVariant {
                    technical_name: Some("Строка".into()),
                    presentation: "Строка".repeat(2_000),
                    resolution: "source",
                    reason: None,
                }],
            }]),
        }];
        let fitted_section = live_metadata_object_response(Some("test"), section, 700).unwrap();
        assert!(live_result_payload_bytes(&fitted_section) <= 700 * 4);
        let section_body = fitted_section.structured_content.as_ref().unwrap();
        assert!(section_body["object"]["ТабличныеЧасти"].as_array().unwrap().is_empty());
        assert!(section_body["truncated"].as_bool().unwrap());
        let reasons = section_body["completeness"]["reasons"].as_array().unwrap();
        assert!(reasons
            .iter()
            .any(|reason| reason["code"] == "output_budget" && reason["path"] == ""));
        assert!(reasons.iter().any(|reason| reason["code"] == "legacy_read_properties"
            && reason["path"] == "/read_properties"));
        assert!(reasons.iter().all(|reason| reason["code"] == "output_budget"
            || reason["code"] == "legacy_read_properties"));
    }

    #[test]
    fn live_read_properties_budget_removes_whole_members_and_keeps_locale_coverage() {
        let mut object = object_from_fixture();
        object.attributes.clear();
        object.dimensions.clear();
        object.resources.clear();
        object.standard_attributes.clear();
        object.tabular_sections.clear();
        object.read_properties = Some(
            serde_json::json!({"synonym":{"ru":"Товары"},"synonym_complete":false,"members":(0..50).map(|index|serde_json::json!({"path":["Attribute",format!("Field{index}")],"synonym":{"ru":"Длинный перевод".repeat(50)},"synonym_complete":false})).collect::<Vec<_>>()}),
        );
        let response = live_metadata_object_response(Some("test"), object, 900).unwrap();
        assert!(live_result_payload_bytes(&response) <= 3600);
        let body = response.structured_content.unwrap();
        assert_eq!(body["truncated"], true);
        assert_eq!(body["object"]["read_properties"]["synonym_complete"], false);
        assert!(body["object"]["read_properties"]["members"].as_array().unwrap().len() < 50);
        assert_eq!(body["completeness"]["status"], "partial");
    }

    #[test]
    fn live_service_failure_remains_an_mcp_error() {
        let error = live_metadata_error(onec_client::Error::Status {
            status: 500,
            body: "service failed".to_string(),
        });
        assert_eq!(error.code.0, -32603);
        assert!(error.message.contains("1C returned status 500"));
    }

    #[test]
    fn get_form_structure_lists_forms_under_the_given_root() {
        // The object form directory is `<root>/<TypeDir>/<object>/Forms`. Passing the repo root
        // when the configuration is nested under `src/cf` makes every form look missing — so the
        // caller must pass the configuration root. This locks that the function resolves forms
        // relative to whatever root it is handed (the config root in production).
        let tmp = stdx::test_temp::tempdir().unwrap();
        let forms = tmp.path().join("Catalogs").join("Пользователи").join("Forms");
        std::fs::create_dir_all(forms.join("ФормаСписка")).unwrap();
        std::fs::create_dir_all(forms.join("ФормаЭлемента")).unwrap();

        let result =
            get_form_structure(Some(tmp.path()), "Catalog", Some("Пользователи"), None).unwrap();
        let text = extract_text(&result);
        assert!(text.contains("ФормаСписка"), "should list ФормаСписка: {text}");
        assert!(text.contains("ФормаЭлемента"), "should list ФормаЭлемента: {text}");

        // A wrong root (the repo root, missing the `src/cf` config segment) finds nothing.
        let repo_root = tmp.path().join("repo_root_without_config");
        std::fs::create_dir_all(&repo_root).unwrap();
        assert!(
            get_form_structure(Some(&repo_root), "Catalog", Some("Пользователи"), None).is_err(),
            "a root without the object tree must error, not silently succeed",
        );
    }

    #[test]
    fn get_form_structure_lists_common_forms_without_object_name() {
        // CommonForm is a top-level form: it lives under `CommonForms/<Form>`, has no parent
        // object, and so must resolve with object_name = None (the protocol's failing case).
        let tmp = stdx::test_temp::tempdir().unwrap();
        let common = tmp.path().join("CommonForms");
        std::fs::create_dir_all(common.join("ОтправкаSMS")).unwrap();
        std::fs::create_dir_all(common.join("Настройки")).unwrap();

        let result = get_form_structure(Some(tmp.path()), "CommonForm", None, None).unwrap();
        let text = extract_text(&result);
        assert!(text.contains("ОтправкаSMS"), "should list ОтправкаSMS: {text}");
        assert!(text.contains("Настройки"), "should list Настройки: {text}");

        // The localized type name resolves to the same place.
        assert!(get_form_structure(Some(tmp.path()), "ОбщаяФорма", None, None).is_ok());
    }

    /// A "not ready" answer must be recognizable by a field, not by matching the sentence:
    /// an unrecognized retry envelope is read as content, and an object that exists then
    /// looks absent. The sentence stays in the text block for people and for consumers that
    /// matched it before the envelope existed.
    #[test]
    fn loading_carries_a_machine_readable_envelope_beside_the_sentence() {
        let report = crate::diagnostics_state::StatusReport {
            state: "loading",
            generation: 0,
            files: None,
            unread_files: None,
            reload: "none",
            error: None,
            elapsed_ms: Some(20),
            failed_age_ms: None,
            attempts: 0,
            retry_after_ms: None,
            watch: None,
        };

        let result = loading(&report);
        let body =
            result.structured_content.as_ref().expect("loading answers with structuredContent");

        assert_eq!(body["status"], "loading");
        assert_eq!(body["state"], "loading");
        assert_eq!(body["elapsed_ms"], 20);
        assert!(body["detail"].as_str().is_some_and(|d| !d.is_empty()));
        assert!(
            extract_text(&result).starts_with("Метаданные загружаются"),
            "the human sentence stays the text block: {}",
            extract_text(&result),
        );
    }

    #[test]
    fn get_form_structure_requires_object_name_for_object_forms() {
        let tmp = stdx::test_temp::tempdir().unwrap();
        let err = get_form_structure(Some(tmp.path()), "Catalog", None, None).unwrap_err();
        assert!(
            format!("{err:?}").contains("object_name"),
            "object forms must still require object_name: {err:?}",
        );
    }

    #[test]
    fn test_metadata_tree_summary() {
        let config = fixture_config();
        let result =
            get_metadata_tree(&ide::RootDatabaseImpl::new(), &config, &[], None, usize::MAX)
                .unwrap();
        let text = extract_text(&result);

        assert!(text.contains("дерево метаданных"), "should have header");
        assert!(text.contains("Всего объектов:"), "should have total");
        assert!(text.contains("Справочник"), "should list catalogs");
        assert!(text.contains("Документ"), "should list documents");
    }

    #[test]
    fn test_metadata_tree_filter_catalogs() {
        let config = fixture_config();
        let result = get_metadata_tree(
            &ide::RootDatabaseImpl::new(),
            &config,
            &[],
            Some("Справочник".into()),
            usize::MAX,
        )
        .unwrap();
        let text = extract_text(&result);

        assert!(text.contains("Справочник"), "should have category name");
        assert!(text.contains("Справочник1"), "should list Справочник1");
    }

    #[test]
    fn filter_category_accepts_plural_and_overqualified_aliases() {
        // English directory/plural form.
        assert_eq!(normalize_filter_category("Catalogs"), "Catalog");
        assert_eq!(normalize_filter_category("Documents"), "Document");
        // Russian plural.
        assert_eq!(normalize_filter_category("Справочники"), "Справочник");
        assert_eq!(normalize_filter_category("Отчёты"), "Отчет");
        // Over-qualified with an object name — keep the category head.
        assert_eq!(normalize_filter_category("Справочник.Пользователи"), "Справочник");
        // The canonical singular passes through untouched.
        assert_eq!(normalize_filter_category("Справочник"), "Справочник");
        // A non-plural unknown is left for the parser / special-case match to handle.
        assert_eq!(normalize_filter_category("ОбщиеМодули"), "ОбщиеМодули");
    }

    #[test]
    fn test_metadata_tree_filter_plural_and_dotted_resolve() {
        let config = fixture_config();
        for input in ["Catalogs", "Справочники", "Справочник.Справочник1"]
        {
            let result = get_metadata_tree(
                &ide::RootDatabaseImpl::new(),
                &config,
                &[],
                Some(input.into()),
                usize::MAX,
            )
            .unwrap();
            let text = extract_text(&result);
            assert!(
                text.contains("Справочник1"),
                "filter `{input}` should list Справочник1: {text}"
            );
        }
    }

    #[test]
    fn test_metadata_tree_filter_common_modules() {
        let config = fixture_config();
        let result = get_metadata_tree(
            &ide::RootDatabaseImpl::new(),
            &config,
            &[],
            Some("ОбщиеМодули".into()),
            usize::MAX,
        )
        .unwrap();
        let text = extract_text(&result);

        assert!(text.contains("ОбщиеМодули"), "should have category name");
    }

    #[test]
    fn test_metadata_tree_filter_invalid() {
        let config = fixture_config();
        let result = get_metadata_tree(
            &ide::RootDatabaseImpl::new(),
            &config,
            &[],
            Some("НесуществующаяКатегория".into()),
            usize::MAX,
        );

        let error = result.expect_err("should return error for unknown category");
        assert!(error.message.contains("metadata с action=\"tree\""), "{}", error.message);
    }

    fn catalog(name: &str, belonging: ObjectBelonging) -> bsl_metadata::MetadataObject {
        let mut object = bsl_metadata::MetadataObject::new(MdoType::Catalog, name);
        object.set_object_belonging(belonging);
        object
    }

    #[test]
    fn metadata_tree_filter_lists_extension_objects_and_marks_adopted_ones() {
        let mut base = Configuration::new("Base");
        base.add_metadata_object(catalog("Товары", ObjectBelonging::Own));
        let mut extension = Configuration::new("Extension");
        extension.add_metadata_object(catalog("Товары", ObjectBelonging::Adopted));
        extension.add_metadata_object(catalog("Расш_Бренды", ObjectBelonging::Own));
        extension.add_common_module(
            bsl_metadata::CommonModule::builder()
                .name("ОбщегоНазначения")
                .object_belonging(ObjectBelonging::Adopted)
                .server(true)
                .build(),
        );
        extension.add_register(
            bsl_metadata::Register::builder()
                .name("Цены")
                .extension_ownership(ObjectBelonging::Adopted, None)
                .build(),
        );
        let db = ide::RootDatabaseImpl::new();
        let extensions = [("Расш".to_string(), extension)];
        let tree = |filter: &str| {
            let result =
                get_metadata_tree(&db, &base, &extensions, Some(filter.into()), 6000).unwrap();
            extract_text(&result).to_string()
        };

        assert_eq!(
            tree("Catalog"),
            "## Базовая конфигурация Base\n\n# Справочник (1)\n\n- Товары\n\
             ## Расширение Расш\n\n# Справочник (2)\n\n\
             - Товары [ObjectBelonging=Adopted]\n- Расш_Бренды\n"
        );
        // Without extensions the listing carries neither sections nor marks.
        let plain = get_metadata_tree(&db, &base, &[], Some("Catalog".into()), 6000).unwrap();
        assert_eq!(extract_text(&plain), "# Справочник (1)\n\n- Товары\n");
        // Categories the base does not have at all.
        for (filter, row) in [
            ("ОбщиеМодули", "- ОбщегоНазначения [Сервер] [ObjectBelonging=Adopted]\n"),
            ("РегистрСведений", "- Цены [ObjectBelonging=Adopted]\n"),
        ] {
            let text = tree(filter);
            assert!(text.starts_with("## Расширение Расш\n") && text.contains(row), "{text}");
        }
    }

    #[test]
    fn metadata_tree_filter_does_not_present_unread_belonging_as_own() {
        let mut extension = Configuration::new("Extension");
        extension.add_http_service(bsl_metadata::HTTPService::new("Обмен"));
        let mut eds = bsl_metadata::MetadataObject::new(MdoType::ExternalDataSource, "Склад");
        eds.set_object_belonging(ObjectBelonging::Unknown);
        extension.add_metadata_object(eds);
        // A parsed XML object whose root `uuid` is absent still keeps its read `Own` belonging.
        let native_without_uuid = bsl_metadata::parse_metadata_object_from_texts(
            MdoType::Constant,
            "<MetaDataObject><Constant><Properties><Name>Flag</Name><ObjectBelonging>Native</ObjectBelonging></Properties></Constant></MetaDataObject>",
            None,
        )
        .unwrap();
        assert_eq!(native_without_uuid.uuid(), None);
        assert_eq!(native_without_uuid.object_belonging(), ObjectBelonging::Own);
        extension.add_metadata_object(native_without_uuid);

        let db = ide::RootDatabaseImpl::new();
        let base = Configuration::new("Base");
        let extensions = [("Расш".to_string(), extension)];
        for (filter, row) in [
            ("HTTPСервис", "- Обмен [ObjectBelonging=Unknown]\n"),
            ("ExternalDataSource", "- Склад [ObjectBelonging=Unknown]\n"),
            ("Constant", "- Flag\n"),
        ] {
            let result =
                get_metadata_tree(&db, &base, &extensions, Some(filter.into()), 6000).unwrap();
            let text = extract_text(&result);
            assert!(text.contains(row), "{text}");
        }
    }

    #[test]
    fn metadata_tree_filter_bounds_the_listing_across_extensions() {
        let mut base = Configuration::new("Base");
        base.add_metadata_object(catalog("Товары", ObjectBelonging::Own));
        let mut extension = Configuration::new("Extension");
        for i in 0..200 {
            let name = format!("Расш_Справочник{i}");
            extension.add_metadata_object(catalog(&name, ObjectBelonging::Adopted));
        }
        let db = ide::RootDatabaseImpl::new();
        let extensions = [("Расш".to_string(), extension)];
        let result =
            get_metadata_tree(&db, &base, &extensions, Some("Catalog".into()), 512).unwrap();
        let result = bound_source_response(result, 512).unwrap();
        let text = extract_text(&result);

        assert!(live_result_payload_bytes(&result) <= 512 * 4);
        assert!(text.contains("- Расш_Справочник0 [ObjectBelonging=Adopted]\n"), "{text}");
        assert!(text.contains("список усечён"), "{text}");
    }

    #[test]
    fn metadata_tree_filter_names_the_sections_that_did_not_fit() {
        let mut base = Configuration::new("Base");
        for i in 0..400 {
            let name = format!("Справочник{i}");
            base.add_metadata_object(catalog(&name, ObjectBelonging::Own));
            base.add_subsystem(bsl_metadata::Subsystem::new(format!("Подсистема{i}")));
        }
        let extension = || {
            let mut extension = Configuration::new("Extension");
            extension.add_metadata_object(catalog("Расш_Бренды", ObjectBelonging::Own));
            extension.add_subsystem(bsl_metadata::Subsystem::new("Расш_Продажи"));
            extension
        };
        let extensions = [
            ("Первое".to_string(), extension()),
            ("Второе".to_string(), extension()),
            ("Третье".to_string(), Configuration::new("Extension")),
        ];
        let db = ide::RootDatabaseImpl::new();
        for filter in ["Catalog", "Subsystems"] {
            let result =
                get_metadata_tree(&db, &base, &extensions, Some(filter.into()), 512).unwrap();
            // The final MCP response passes through `bound_source_response`, which must not
            // re-truncate and drop the named sections note.
            let result = bound_source_response(result, 512).unwrap();
            let text = extract_text(&result);

            assert!(live_result_payload_bytes(&result) <= 512 * 4);
            assert_eq!(text.matches("список усечён").count(), 1, "{text}");
            assert!(
                text.contains(
                    ": 3 (Базовая конфигурация Base, Расширение Первое, Расширение Второе);"
                ),
                "{text}"
            );
            assert!(!text.contains("Третье"), "{text}");
        }
    }

    #[test]
    fn metadata_tree_filter_keeps_two_line_records_intact_and_omits_object_hint_without_card() {
        let mut ext = Configuration::new("E");
        for i in 0..5 {
            let mut s = bsl_metadata::Subsystem::new(format!("S{i}"));
            s.object_belonging = ObjectBelonging::Adopted;
            s.uuid = Some(bsl_metadata::Uuid::from_u128(10 + i));
            s.extended_configuration_object = Some(bsl_metadata::Uuid::from_u128(20 + i));
            ext.add_subsystem(s);
        }
        for i in 0..6 {
            ext.add_defined_type(
                bsl_metadata::DefinedType::builder()
                    .uuid(bsl_metadata::Uuid::from_u128(i + 1))
                    .name(format!("{}{i}", "А".repeat(60)))
                    .underlying_type(bsl_metadata::AttributeType::String { length: Some(17) })
                    .build(),
            );
        }
        let db = ide::RootDatabaseImpl::new();
        let base = Configuration::new("Base");
        let extensions = [("E".to_string(), ext)];

        // Subsystem record must never be cut between `- S<n>` and `  ObjectBelonging=...`.
        for tokens in 80..220 {
            let result =
                get_metadata_tree(&db, &base, &extensions, Some("Subsystems".into()), tokens)
                    .unwrap();
            let result = bound_source_response(result, tokens).unwrap();
            let text = extract_text(&result);
            for line_pair in text.lines().collect::<Vec<_>>().windows(2) {
                if line_pair[0].starts_with("- S") {
                    assert!(
                        line_pair[1].starts_with("  ObjectBelonging="),
                        "tokens={tokens}: detached record line in:\n{text}"
                    );
                }
            }
        }

        // DefinedType has no `object` card, so the truncation note must not suggest `object`.
        let result =
            get_metadata_tree(&db, &base, &extensions, Some("DefinedType".into()), 155).unwrap();
        let result = bound_source_response(result, 155).unwrap();
        let text = extract_text(&result);
        assert!(text.contains("список усечён"), "{text}");
        assert!(!text.contains("`object`"), "{text}");

        // Without extensions, the single-section path also preserves its wire-fitted note and
        // two-line Subsystem records through `bound_source_response`.
        let plain_ext = &extensions[0].1;
        let plain_dt =
            get_metadata_tree(&db, plain_ext, &[], Some("DefinedType".into()), 100).unwrap();
        let plain_dt = bound_source_response(plain_dt, 100).unwrap();
        let plain_dt_text = extract_text(&plain_dt);
        assert!(live_result_payload_bytes(&plain_dt) <= 100 * 4);
        assert!(plain_dt_text.contains("повысьте бюджет для полного списка"), "{plain_dt_text}");
        assert!(!plain_dt_text.contains("`object`"), "{plain_dt_text}");

        for tokens in 60..200 {
            let plain_sub =
                get_metadata_tree(&db, plain_ext, &[], Some("Subsystems".into()), tokens).unwrap();
            let plain_sub = bound_source_response(plain_sub, tokens).unwrap();
            let plain_sub_text = extract_text(&plain_sub);
            assert!(live_result_payload_bytes(&plain_sub) <= tokens * 4);
            for line_pair in plain_sub_text.lines().collect::<Vec<_>>().windows(2) {
                if line_pair[0].starts_with("- S") {
                    assert!(
                        line_pair[1].starts_with("  ObjectBelonging="),
                        "plain tokens={tokens}: detached record line in:\n{plain_sub_text}"
                    );
                }
            }
        }
    }

    #[test]
    fn metadata_tree_filter_reclaims_unused_name_room_for_rows() {
        let mut base = Configuration::new("Base");
        for i in 0..20 {
            base.add_metadata_object(catalog(&format!("Справочник{i}"), ObjectBelonging::Own));
        }
        let mut ext = Configuration::new("Extension");
        ext.add_metadata_object(catalog("Расш_Товары", ObjectBelonging::Own));
        let db = ide::RootDatabaseImpl::new();
        let extensions = [("Расш".to_string(), ext)];
        let result =
            get_metadata_tree(&db, &base, &extensions, Some("Catalog".into()), 108).unwrap();
        let result = bound_source_response(result, 108).unwrap();
        let text = extract_text(&result);
        assert!(live_result_payload_bytes(&result) <= 108 * 4);
        assert!(text.contains("- Справочник0\n"), "{text}");

        // When advancing past another section shortens the note, freed bytes return to rows too.
        let single = |name: &str| {
            let mut c = Configuration::new("Base");
            c.add_metadata_object(catalog(name, ObjectBelonging::Own));
            c
        };
        let mut middle = Configuration::new("B");
        for i in 0..60 {
            middle.add_metadata_object(catalog(&format!("X{i}"), ObjectBelonging::Own));
        }
        let multi = [
            ("A".repeat(41), single("A")),
            ("B".to_string(), middle),
            ("В".repeat(45), single("C")),
        ];
        let result =
            get_metadata_tree(&db, &single("Z"), &multi, Some("Catalog".into()), 168).unwrap();
        let result = bound_source_response(result, 168).unwrap();
        let text = extract_text(&result);
        assert!(live_result_payload_bytes(&result) <= 168 * 4);
        assert!(text.contains("- X0\n"), "{text}");
    }

    #[test]
    fn metadata_tree_filter_adds_no_note_when_every_section_fits() {
        let mut base = Configuration::new("Base");
        base.add_metadata_object(catalog("Товары", ObjectBelonging::Own));
        let mut extension = Configuration::new("Extension");
        extension.add_metadata_object(catalog("Расш_Бренды", ObjectBelonging::Own));
        let db = ide::RootDatabaseImpl::new();
        let extensions = [("Расш".to_string(), extension)];
        let result =
            get_metadata_tree(&db, &base, &extensions, Some("Catalog".into()), 512).unwrap();
        let text = extract_text(&result);

        assert!(text.contains("- Расш_Бренды\n"), "{text}");
        assert!(!text.contains("усечён"), "{text}");
    }

    #[test]
    fn cut_sections_are_exactly_the_named_ones_at_any_budget() {
        let mut full = String::new();
        let mut sections = Vec::new();
        for (section, rows) in [3, 40, 1, 20, 2].into_iter().enumerate() {
            let scope = format!("Расширение {}{section}", "Р".repeat(section * 7));
            let start = full.len();
            let _ = writeln!(full, "## {scope}\n");
            for row in 0..rows {
                let _ = writeln!(full, "- Справочник{row}");
            }
            sections.push((start, scope));
        }
        let frame = crate::tools::response::serialized_bytes(&[ContentBlock::text("")]);
        let bare = cut_sections_note(&sections, 0, true);
        let bare_wire = frame + json_string_body_bytes(&bare);
        let full_wire = frame + json_string_body_bytes(&full);
        for tokens in 0..full_wire / 4 {
            let mut text = full.clone();
            truncate_sections_to_budget(&mut text, &sections, tokens, true);
            let (rows, note) = text.split_once("\n-- ").expect("note");
            assert!(full.starts_with(rows), "{tokens}: {text}");
            let wire =
                live_result_payload_bytes(&CallToolResult::success(vec![ContentBlock::text(
                    text.clone(),
                )]));
            assert!(wire <= (tokens * 4).max(bare_wire), "{tokens}: {wire} bytes:\n{text}");
            let whole = sections.iter().skip(1).filter(|(start, _)| *start <= rows.len()).count();
            assert!(
                note.contains(&format!("совсем: {}", sections.len() - whole)),
                "{tokens}: {text}"
            );
        }

        // Names beyond their share of the budget are counted, not listed.
        let sections: Vec<_> = (0..300).map(|i| (i, format!("Расширение Расш{i}"))).collect();
        let note = cut_sections_note(&sections, 1024, true);
        assert!(note.len() <= bare.len() + 1024 + 2, "{} bytes", note.len());
        assert!(note.contains("300 (Расширение Расш0, "), "{note}");
        assert!(note.contains(" и ещё "), "{note}");
    }

    #[test]
    fn test_object_structure_catalog() {
        let config = fixture_config();
        let result = get_object_structure(&config, "Catalog", "Справочник1").unwrap();
        let text = extract_text(&result);

        assert!(text.contains("Справочник.Справочник1"), "should have object header");
    }

    #[test]
    fn test_object_structure_event_subscription() {
        // Regression: `ПодпискаНаСобытие` used to fail to parse as an MDO type ("Unknown
        // MDO type"); it now resolves and reports its source/event/handler.
        let config = fixture_config();
        let result =
            get_object_structure(&config, "ПодпискаНаСобытие", "ПриЗаписиСправочника").unwrap();
        let text = extract_text(&result);
        assert!(text.contains("ПодпискаНаСобытие.ПриЗаписиСправочника"), "header");
        assert!(text.contains("Событие: OnWrite"), "event");
        assert!(
            text.contains("Обработчик: CommonModule.ОбщийПодпискиНаСобытия.ПриЗаписиСправочника"),
            "handler string"
        );
        assert!(text.contains("Метод: ПриЗаписиСправочника"), "parsed handler method");
    }

    #[test]
    fn source_read_categories_roundtrip_tree_filter_and_object_in_both_languages() {
        let mut config = Configuration::new("ReadSurface");
        let job = bsl_metadata::xml_parser::parse_scheduled_job_xml(r#"<MetaDataObject><ScheduledJob uuid="00000000-0000-0000-0000-000000000001"><Properties><Name>Job</Name><MethodName>CommonModule.Jobs.Run</MethodName><Use>false</Use><Schedule><RepeatPeriod>60</RepeatPeriod></Schedule></Properties></ScheduledJob></MetaDataObject>"#).unwrap();
        config.add_scheduled_job(job);
        let subsystem = bsl_metadata::xml_parser::parse_subsystem_xml(r#"<MetaDataObject><Subsystem><Properties><Name>Group</Name><Content/><Picture>CommonPicture.Icon</Picture></Properties></Subsystem></MetaDataObject>"#).unwrap();
        config.add_subsystem(subsystem);
        for kind in bsl_metadata::read_object::ReadObjectKind::ALL {
            let element = kind.english_name();
            config.add_read_object(bsl_metadata::read_object::ReadObject::from_xml(&format!("<MetaDataObject><{element}><Properties><Name>Sample</Name><Synonym/><Location/><PrivilegedGetMode>false</PrivilegedGetMode><Content/></Properties></{element}></MetaDataObject>"),kind).unwrap());
        }
        let db = ide::RootDatabaseImpl::new();
        for (types, name) in [
            (["ScheduledJobs", "РегламентныеЗадания"], "Job"),
            (["Subsystems", "Подсистемы"], "Group"),
            (["FunctionalOptions", "ФункциональныеОпции"], "Sample"),
            (["CommonCommands", "ОбщиеКоманды"], "Sample"),
            (["CommonPictures", "ОбщиеКартинки"], "Sample"),
        ] {
            for kind in types {
                let listing =
                    get_metadata_tree(&db, &config, &[], Some(kind.into()), 6000).unwrap();
                assert!(extract_text(&listing).contains(name), "{kind}");
                let card = get_object_structure(&config, kind, name).unwrap();
                assert_eq!(
                    card.structured_content.as_ref().unwrap()["object"]["name"],
                    name,
                    "{kind}"
                );
                assert!(is_resolvable_object_type(kind), "{kind}");
            }
        }
    }

    #[test]
    fn source_nested_subsystems_keep_qualified_addresses_and_parent() {
        let directory = stdx::test_temp::tempdir().unwrap();
        for parent in ["Operations", "Other"] {
            let children = directory.path().join("Subsystems").join(parent).join("Subsystems");
            std::fs::create_dir_all(&children).unwrap();
            std::fs::write(directory.path().join("Subsystems").join(format!("{parent}.xml")),format!("<MetaDataObject><Subsystem><Properties><Name>{parent}</Name><Content/><Picture/></Properties><ChildObjects><Subsystem>Rules</Subsystem></ChildObjects></Subsystem></MetaDataObject>")).unwrap();
            std::fs::write(children.join("Rules.xml"),format!("<MetaDataObject><Subsystem><Properties><Name>Rules</Name><Content/><Picture>CommonPicture.{parent}</Picture></Properties></Subsystem></MetaDataObject>")).unwrap();
        }
        let config = bsl_metadata::load_from_directory(directory.path()).unwrap();
        let db = ide::RootDatabaseImpl::new();
        let tree = get_metadata_tree(&db, &config, &[], Some("Subsystems".into()), 6000).unwrap();
        assert!(extract_text(&tree).contains("Operations.Subsystem.Rules"));
        for parent in ["Operations", "Other"] {
            let name = format!("{parent}.Subsystem.Rules");
            let response = get_object_structure(&config, "Subsystem", &name).unwrap();
            let body = response.structured_content.unwrap();
            assert_eq!(body["object"]["parent"], parent);
            assert_eq!(body["object"]["picture"], format!("CommonPicture.{parent}"));
        }
        assert!(get_object_structure(&config, "Subsystem", "Rules").is_err());
    }

    #[test]
    fn test_object_structure_event_subscription_not_found_is_graceful() {
        let config = fixture_config();
        // A missing subscription is an in-band invalid-params error, not a parse crash.
        assert!(get_object_structure(&config, "ПодпискаНаСобытие", "НетТакой").is_err());
    }

    #[test]
    fn test_object_structure_not_found() {
        let config = fixture_config();
        let result = get_object_structure(&config, "Catalog", "НесуществующийОбъект");

        assert!(result.is_err(), "should return error for missing object");
    }

    #[test]
    fn test_object_structure_invalid_type() {
        let config = fixture_config();
        let result = get_object_structure(&config, "InvalidType", "Test");

        assert!(result.is_err(), "should return error for invalid type");
    }

    #[test]
    fn source_read_contract_configuration_settings() {
        for (compatibility, modality) in [
            (Some("Version8_2_16"), Some("Use")),
            (Some("Version8_3_27"), Some("DontUse")),
            (Some("FutureCompatibility"), Some("FutureModality")),
            (None, None),
        ] {
            let directory = stdx::test_temp::tempdir().unwrap();
            let property = |name: &str, value: Option<&str>| {
                value.map(|value| format!("<{name}>{value}</{name}>")).unwrap_or_default()
            };
            let xml = format!(
                "<MetaDataObject><Configuration><Properties><Name>Selected</Name>{}{}</Properties></Configuration></MetaDataObject>",
                property("CompatibilityMode", compatibility),
                property("ModalityUseMode", modality)
            );
            std::fs::write(directory.path().join("Configuration.xml"), xml).unwrap();
            let config = bsl_metadata::load_from_directory(directory.path()).unwrap();
            let response = get_configuration_info(&config, &[]).unwrap();
            let text = extract_text(&response);
            assert!(text
                .contains(&format!("CompatibilityMode: {}", compatibility.unwrap_or("unknown"))));
            assert!(text.contains(&format!("ModalityUseMode: {}", modality.unwrap_or("unknown"))));
            let body = response.structured_content.as_ref().unwrap();
            assert_eq!(body["source"], "source");
            assert_eq!(body["configuration"]["name"], "Selected");
            assert_eq!(
                body["configuration"]["compatibility_mode"],
                serde_json::json!(compatibility)
            );
            assert_eq!(body["configuration"]["modality_use_mode"], serde_json::json!(modality));
            assert_eq!(
                body["completeness"]["status"],
                if compatibility.is_some() { "complete" } else { "partial" }
            );
            if compatibility.is_none() {
                let reasons = body["completeness"]["reasons"].as_array().unwrap();
                assert_eq!(reasons.len(), 2);
                for path in
                    ["/configuration/compatibility_mode", "/configuration/modality_use_mode"]
                {
                    assert!(reasons
                        .iter()
                        .any(|reason| reason["code"] == "property_unavailable"
                            && reason["path"] == path));
                }
            }
        }
    }

    #[test]
    fn source_read_contract_exchange_plan() {
        for (content, expected) in [
            (Some("<ExchangePlanContent><Item><Metadata>Catalog.Products</Metadata><AutoRecord>Allow</AutoRecord></Item><Item><Metadata>Document.Sale</Metadata><AutoRecord>Deny</AutoRecord></Item></ExchangePlanContent>"), serde_json::json!([
                {"metadata":"Catalog.Products","auto_record":"Allow"},
                {"metadata":"Document.Sale","auto_record":"Deny"}
            ])),
            (Some("<ExchangePlanContent/>"), serde_json::json!([])),
            (None, serde_json::Value::Null),
        ] {
            let directory = stdx::test_temp::tempdir().unwrap();
            std::fs::create_dir_all(directory.path().join("ExchangePlans/Sync/Ext")).unwrap();
            std::fs::write(directory.path().join("ExchangePlans/Sync.xml"), "<MetaDataObject><ExchangePlan><Properties><Name>Sync</Name></Properties></ExchangePlan></MetaDataObject>").unwrap();
            if let Some(content) = content {
                std::fs::write(directory.path().join("ExchangePlans/Sync/Ext/Content.xml"), content).unwrap();
            }
            let config = bsl_metadata::load_from_directory(directory.path()).unwrap();
            for kind in ["ExchangePlan", "ПланОбмена"] {
                let response = get_object_structure(&config, kind, "Sync").unwrap();
                let text = extract_text(&response);
                let body = response.structured_content.as_ref().unwrap();
                assert_eq!(body["object"]["read_properties"]["exchange_plan_content"], expected);
                if expected.is_null() {
                    assert!(text.contains("Состав плана обмена: unknown"));
                    assert!(body["completeness"]["reasons"].as_array().unwrap().iter().any(|reason| reason["path"] == "/object/read_properties/exchange_plan_content"));
                } else {
                    let items = expected.as_array().unwrap();
                    assert!(text.contains(&format!("Состав плана обмена ({}):", items.len())));
                    for item in items {
                        assert!(text.contains(&format!("{}: AutoRecord={}", item["metadata"].as_str().unwrap(), item["auto_record"].as_str().unwrap())));
                    }
                }
            }
        }
    }

    #[test]
    fn source_read_contract_scheduled_job() {
        for known in [true, false] {
            let mut config = Configuration::new("Jobs");
            let properties = if known {
                "<MethodName>CommonModule.Jobs.Run</MethodName><Use>false</Use><Schedule><RepeatPeriod>60</RepeatPeriod></Schedule>"
            } else {
                ""
            };
            config.add_scheduled_job(bsl_metadata::xml_parser::parse_scheduled_job_xml(&format!("<MetaDataObject><ScheduledJob uuid=\"00000000-0000-0000-0000-000000000001\"><Properties><Name>Job</Name>{properties}</Properties></ScheduledJob></MetaDataObject>")).unwrap());
            for kind in ["ScheduledJobs", "РегламентныеЗадания"] {
                let response = get_object_structure(&config, kind, "Job").unwrap();
                let text = extract_text(&response);
                let body = response.structured_content.as_ref().unwrap();
                if known {
                    assert_eq!(body["object"]["handler"], "CommonModule.Jobs.Run");
                    assert_eq!(body["object"]["use"], false);
                    assert!(body["object"]["schedule"].to_string().contains("60"));
                    assert!(text.contains("CommonModule.Jobs.Run"));
                    assert!(text.contains("Use: false"));
                    assert_eq!(body["completeness"]["status"], "complete");
                } else {
                    for field in ["handler", "schedule", "use"] {
                        assert!(body["object"][field].is_null());
                        assert!(body["completeness"]["reasons"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|reason| reason["path"] == format!("/object/{field}")));
                    }
                    assert!(text.contains("Обработчик: unknown"));
                    assert_eq!(body["completeness"]["status"], "partial");
                }
            }
        }
    }

    #[test]
    fn source_functional_option_contract_uses_resident_values_and_explicit_unknowns() {
        use base_db::{SourceDatabase, SourceRoot, METADATA_SOURCE_ROOT};
        use vfs::{file_set::FileSet, FileId, VfsPath};

        for (properties, location, content) in [
            ("<Location>Constant.Feature</Location><PrivilegedGetMode>false</PrivilegedGetMode><Content><xr:Object>CommonCommand.Run</xr:Object><xr:Object>Catalog.Products</xr:Object></Content>", Some("Constant.Feature"), serde_json::json!(["CommonCommand.Run", "Catalog.Products"])),
            ("<Location/><PrivilegedGetMode>false</PrivilegedGetMode><Content/>", Some(""), serde_json::json!([])),
            ("", None, serde_json::Value::Null),
        ] {
            let mut db = ide::RootDatabaseImpl::new();
            db.set_all_config_paths(vec![(None, "/functional-option/base".into())], None);
            let file = FileId::from_raw(100);
            let mut files = FileSet::new();
            files.insert(file, VfsPath::new("/functional-option/base/FunctionalOptions/UseFeature.xml"));
            db.set_file_source_root(file, METADATA_SOURCE_ROOT);
            db.set_file_text(file, &format!(r#"<MetaDataObject xmlns:xr="http://v8.1c.ru/8.3/xcf/readable"><FunctionalOption uuid="00000000-0000-0000-0000-000000000001"><Properties><Name>UseFeature</Name><Synonym/>{properties}</Properties></FunctionalOption></MetaDataObject>"#));
            db.set_source_root(METADATA_SOURCE_ROOT, SourceRoot::new_metadata(files));
            for kind in ["FunctionalOption", "ФункциональнаяОпция"] {
                let response = bound_source_response(
                    object_from_db(&db, kind, "UseFeature").unwrap(),
                    512,
                )
                .unwrap();
                assert!(live_result_payload_bytes(&response) <= 2048);
                let text = extract_text(&response);
                let body = response.structured_content.as_ref().unwrap();
                assert_eq!(body["source"], "source");
                assert_eq!(body["source_roots"], serde_json::json!(["/functional-option/base"]));
                assert_eq!(body["object"]["location"], serde_json::json!(location));
                assert_eq!(body["object"]["content"], content);
                assert!(text.contains(&format!("Хранение: {}", location.unwrap_or("unknown"))));
                if location.is_some() {
                    assert_eq!(body["object"]["privileged_get_mode"], false);
                    assert_eq!(body["completeness"]["status"], "complete");
                    assert!(text.contains("Привилегированное получение: false"));
                    for item in content.as_array().unwrap() {
                        assert!(text.contains(item.as_str().unwrap()));
                    }
                } else {
                    assert!(body["object"]["privileged_get_mode"].is_null());
                    assert_eq!(body["completeness"]["status"], "partial");
                    for field in ["location", "privileged_get_mode", "content"] {
                        assert!(body["completeness"]["reasons"].as_array().unwrap().iter().any(|reason| reason["path"] == format!("/object/{field}")));
                    }
                }
            }
        }
    }

    #[test]
    fn test_configuration_info() {
        let config = fixture_config();
        let result = get_configuration_info(&config, &[]).unwrap();
        let text = extract_text(&result);

        assert!(text.contains("# Конфигурация:"), "should have config header");
        assert!(text.contains("UUID:"), "should have UUID");
        assert!(text.contains("Общие модули:"), "should have common modules count");
        assert!(text.contains("Регистры:"), "should have registers count");
    }

    #[test]
    fn test_form_structure_list_forms() {
        let fixture_root =
            concat!(env!("CARGO_MANIFEST_DIR"), "/../bsl-metadata/fixtures/designer");
        let root = std::path::Path::new(fixture_root);
        let result = get_form_structure(Some(root), "Document", Some("Документ1"), None).unwrap();
        let text = extract_text(&result);

        assert!(text.contains("Формы Document.Документ1"), "should have forms header");
        assert!(text.contains("ФормаДокумента"), "should list document form");
        assert!(text.contains("ФормаСписка"), "should list list form");
    }

    #[test]
    fn test_form_structure_specific_form() {
        let fixture_root =
            concat!(env!("CARGO_MANIFEST_DIR"), "/../bsl-metadata/fixtures/designer");
        let root = std::path::Path::new(fixture_root);
        let result =
            get_form_structure(Some(root), "Document", Some("Документ1"), Some("ФормаДокумента"))
                .unwrap();
        let text = extract_text(&result);

        assert!(text.contains("# Форма:"), "should have form header");
        // The heading carries a name (parsed, or the requested form name as fallback when
        // Ext/Form.xml omits it), never a blank title.
        assert!(!text.contains("# Форма: \n"), "heading must not be blank: {text}");
        // A nil UUID (the common case — Form.xml carries no UUID) is labelled, never printed as
        // a misleading all-zero UUID.
        assert!(
            !text.contains("00000000-0000-0000-0000-000000000000"),
            "nil UUID must be labelled, not printed as zeros: {text}",
        );
    }

    #[test]
    fn test_form_structure_no_workspace() {
        let result = get_form_structure(None, "Catalog", Some("Test"), None);
        assert!(result.is_err(), "should fail without workspace root");
    }

    #[test]
    fn test_form_structure_form_not_found() {
        let fixture_root =
            concat!(env!("CARGO_MANIFEST_DIR"), "/../bsl-metadata/fixtures/designer");
        let root = std::path::Path::new(fixture_root);
        let result = get_form_structure(
            Some(root),
            "Document",
            Some("Документ1"),
            Some("НесуществующаяФорма"),
        );

        assert!(result.is_err(), "should fail for missing form");
    }

    // ===== Wave 2d: explicit service enumerate/object/config-info =====
    //
    // These pin the contract that the MCP metadata tools enumerate HTTP/Web/Integration
    // services as explicit category listings and produce structured object dumps, instead
    // of forcing the agent through the hot typed config resolver. They RED-fail until
    // `format_filtered_tree` grows HTTP/Web/Integration-service branches and
    // `get_object_structure` recognises the service MDO types.

    #[test]
    fn metadata_tree_filter_lists_http_services_explicitly() {
        let config = fixture_config();
        let result = get_metadata_tree(
            &ide::RootDatabaseImpl::new(),
            &config,
            &[],
            Some("HTTPСервис".into()),
            usize::MAX,
        )
        .unwrap();
        let text = extract_text(&result);

        assert!(text.contains("HTTPСервис1"), "filter must enumerate http services: {text}");
        assert!(
            text.contains("HTTP") && text.contains("Сервис"),
            "filter must label the http-service category explicitly: {text}"
        );
    }

    #[test]
    fn metadata_tree_filter_lists_web_services_explicitly() {
        let config = fixture_config();
        let result = get_metadata_tree(
            &ide::RootDatabaseImpl::new(),
            &config,
            &[],
            Some("WebСервис".into()),
            usize::MAX,
        )
        .unwrap();
        let text = extract_text(&result);

        assert!(text.contains("WebСервис1"), "filter must enumerate web services: {text}");
    }

    #[test]
    fn metadata_tree_filter_lists_integration_services_explicitly() {
        // IntegrationService is deliberately absent from `MetadataReferenceKind` (no
        // `Метаданные.СервисыИнтеграции` plural), but the MCP enumeration surface must
        // still list integration services as a discrete category for agent discovery.
        let config = fixture_config();
        let result = get_metadata_tree(
            &ide::RootDatabaseImpl::new(),
            &config,
            &[],
            Some("СервисИнтеграции".into()),
            usize::MAX,
        )
        .unwrap();
        let text = extract_text(&result);

        assert!(
            text.contains("ОбменСообщениями"),
            "filter must enumerate integration services: {text}"
        );
    }

    #[test]
    fn object_structure_dumps_http_service_explicitly() {
        let config = fixture_config();
        let result = get_object_structure(&config, "HTTPService", "HTTPСервис1").unwrap();
        let text = extract_text(&result);

        assert!(
            text.contains("HTTPService.HTTPСервис1") || text.contains("HTTPСервис1"),
            "object structure must name the http service: {text}"
        );
        assert!(
            text.contains("URLTemplate") || text.contains("Метод") || text.contains("RootURL"),
            "object structure must dump http-service shape (templates/methods/root): {text}"
        );
    }

    #[test]
    fn object_structure_dumps_web_service_explicitly() {
        let config = fixture_config();
        let result = get_object_structure(&config, "WebService", "WebСервис1").unwrap();
        let text = extract_text(&result);

        assert!(
            text.contains("WebService.WebСервис1") || text.contains("WebСервис1"),
            "object structure must name the web service: {text}"
        );
        assert!(
            text.contains("Операция") || text.contains("Namespace"),
            "object structure must dump web-service shape (operations/namespace): {text}"
        );
    }

    #[test]
    fn object_structure_dumps_integration_service_explicitly() {
        let config = fixture_config();
        let result =
            get_object_structure(&config, "IntegrationService", "ОбменСообщениями").unwrap();
        let text = extract_text(&result);

        assert!(
            text.contains("IntegrationService.ОбменСообщениями")
                || text.contains("ОбменСообщениями"),
            "object structure must name the integration service: {text}"
        );
        assert!(
            text.contains("Канал") || text.contains("Channel"),
            "object structure must dump integration-service channels: {text}"
        );
    }

    #[test]
    fn configuration_info_reports_http_and_web_service_counts_explicitly() {
        let config = fixture_config();
        let result = get_configuration_info(&config, &[]).unwrap();
        let text = extract_text(&result);

        assert!(
            text.contains("HTTP-сервисы:") && !text.contains("HTTP-сервисы: 0"),
            "configuration info must report non-zero http-service count: {text}"
        );
        assert!(
            text.contains("Web-сервисы:") && !text.contains("Web-сервисы: 0"),
            "configuration info must report non-zero web-service count: {text}"
        );
    }

    /// The force-rescan retry gate predicate must accept every type `object_from_db` can
    /// dispatch — including HTTP/Web/Integration services, which are NOT `MdoType` variants
    /// (they route through `parse_service_kind`). Gating on `MdoType::from_str` alone (the
    /// bug) would classify a service miss as non-retryable, so a just-added service would
    /// never force a re-scan.
    #[test]
    fn is_resolvable_object_type_covers_services_not_in_mdotype() {
        for t in
            ["HTTPService", "WebService", "IntegrationService", "httpсервис", "сервисинтеграции"]
        {
            assert!(
                t.parse::<MdoType>().is_err(),
                "{t} is deliberately not an MdoType — this is what the old gate missed",
            );
            assert!(
                is_resolvable_object_type(t),
                "{t} must be resolvable (dispatched via parse_service_kind)",
            );
        }
        for t in ["Catalog", "InformationRegister", "ПодпискаНаСобытие", "Справочник"]
        {
            assert!(is_resolvable_object_type(t), "{t} (an MdoType) must stay resolvable");
        }
        assert!(
            !is_resolvable_object_type("НеизвестныйТип"),
            "a genuinely unknown type must not be classified resolvable (no wasted force-scan)",
        );
    }

    #[test]
    fn tree_items_keep_raw_names_scope_belonging_no_card_hint_and_extra_kinds() {
        let db = ide::RootDatabaseImpl::new();

        // Raw names (no `<Kind>.` prefix or ` (<NameEn>)` suffix) and distinct scope/belonging.
        let mut base = Configuration::new("Base");
        let mut goods = catalog("Товары", ObjectBelonging::Own);
        goods.name_en = Some("Goods".into());
        base.add_metadata_object(goods);
        base.add_read_object(
            bsl_metadata::read_object::ReadObject::from_xml(
                "<MetaDataObject><CommonCommand uuid='00000000-0000-0000-0000-000000000001'><Properties><Name>Sample</Name></Properties></CommonCommand></MetaDataObject>",
                bsl_metadata::read_object::ReadObjectKind::CommonCommand,
            )
            .unwrap(),
        );
        let mut ext = Configuration::new("Ext");
        ext.add_metadata_object(catalog("Товары", ObjectBelonging::Adopted));

        let cmd_tree =
            get_metadata_tree(&db, &base, &[], Some("CommonCommands".into()), 6000).unwrap();
        assert_eq!(cmd_tree.structured_content.unwrap()["items"][0]["name"], "Sample");

        let cat_tree =
            get_metadata_tree(&db, &base, &[("Расш".into(), ext)], Some("Catalog".into()), 6000)
                .unwrap();
        let items = cat_tree.structured_content.unwrap()["items"].as_array().unwrap().clone();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["name"], "Товары");
        assert_eq!(items[0]["scope"], "base");
        assert_eq!(items[1]["name"], "Товары");
        assert_eq!(items[1]["scope"], "Расш");
        assert_eq!(items[1]["object_belonging"], "Adopted");

        // DocumentNumerator + Sequence counted in tree and info; no-card substring omits `object` hint.
        let extra_xml = "<MetaDataObject><Configuration><Properties><Name>C</Name></Properties><ChildObjects><DocumentNumerator>Num</DocumentNumerator><Sequence>Seq</Sequence></ChildObjects></Configuration></MetaDataObject>";
        let extra_cfg = Configuration::from_xml_str(extra_xml).unwrap();
        let extra_tree = get_metadata_tree(&db, &extra_cfg, &[], None, 6000).unwrap();
        assert_eq!(extra_tree.structured_content.unwrap()["total"], 2);
        let extra_info = get_configuration_info(&extra_cfg, &[]).unwrap();
        assert_eq!(extra_info.structured_content.unwrap()["configuration"]["total_objects"], 2);

        let forms_xml = format!(
            "<MetaDataObject><Configuration><ChildObjects>{}</ChildObjects></Configuration></MetaDataObject>",
            (0..40).map(|i| format!("<CommonForm>Диалог{i}</CommonForm>")).collect::<String>()
        );
        let forms_cfg = Configuration::from_xml_str(&forms_xml).unwrap();
        let sub_forms =
            get_metadata_tree(&db, &forms_cfg, &[], Some("Диалог".into()), 128).unwrap();
        assert!(!extract_text(&sub_forms).contains("`object`"), "{}", extract_text(&sub_forms));

        // Constant without <Type> reports partial in both text and structuredContent.
        let untyped_const = bsl_metadata::parse_metadata_object_from_texts(
            MdoType::Constant,
            "<MetaDataObject><Constant><Properties><Name>X</Name></Properties></Constant></MetaDataObject>",
            None,
        )
        .unwrap();
        let const_card = source_metadata_object_response(&untyped_const).unwrap();
        assert!(extract_text(&const_card).contains("Полнота типов: partial"));
        assert_eq!(const_card.structured_content.unwrap()["completeness"]["status"], "partial");

        // Unfiltered tree on tight budget degrades to truncated text (never budget_too_small).
        let tight = get_metadata_tree(&db, &fixture_config(), &[], None, 128).unwrap();
        let tight = bound_source_response(tight, 128).unwrap();
        assert!(live_result_payload_bytes(&tight) <= 512);

        // Cancelled summary stops on declared extra child objects too.
        let cancelled_db = ide::RootDatabaseImpl::new();
        let cancel_tok = salsa::Database::cancellation_token(&cancelled_db);
        cancel_tok.cancel();
        let got = salsa::Cancelled::catch(std::panic::AssertUnwindSafe(|| {
            get_metadata_tree(&cancelled_db, &forms_cfg, &[], None, 6000)
        }));
        assert!(matches!(got, Err(salsa::Cancelled::Local)));
    }
}

#[cfg(test)]
mod form_probe_case_tests {
    #[test]
    fn a_case_variant_form_xml_is_found_by_the_tool_probe() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let container = dir.path().join("Forms");
        std::fs::create_dir_all(container.join("Ф/EXT")).unwrap();
        std::fs::write(container.join("Ф/EXT/FORM.XML"), "<Form/>").unwrap();
        let result = super::forms_in_container(&container, Some("Ф"), "Тест");
        assert!(result.is_ok(), "форма с EXT/FORM.XML читается: {result:?}");
    }
}
