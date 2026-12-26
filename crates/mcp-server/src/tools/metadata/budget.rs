//! Progressive output-budget enforcement for source metadata cards (`metadata object`,
//! `metadata form`, `metadata template`, `metadata role`, `metadata tree`).
//!
//! When a card exceeds `max_output_tokens`, this trims verbose per-member details first,
//! prunes stale completeness reasons pointing into dropped tails, truncates large item
//! arrays (largest first, recording shown/total/remaining counts and the exact budget
//! required for the full card), and only falls back to `object: null` when the budget cannot
//! fit even a minimal partial card.

use std::fmt::Write;

use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::ErrorData as McpError;
use serde_json::{json, Map, Value};

use super::{live_result_payload_bytes, metadata_budget_error};

/// `(json_pointer, summary_key, russian_label)` for array truncation on non-form cards.
const OBJECT_ARRAY_TARGETS: &[(&str, &str, &str)] = &[
    (
        "/object/read_properties/predefined_accounts",
        "predefined_accounts",
        "предопределённых счетов",
    ),
    (
        "/object/read_properties/exchange_plan_content",
        "exchange_plan_content",
        "элементов состава плана обмена",
    ),
    ("/object/predefined_items", "predefined_items", "предопределённых элементов"),
    ("/object/tabular_sections", "tabular_sections", "табличных частей"),
    ("/object/attributes", "attributes", "реквизитов"),
    ("/object/dimensions", "dimensions", "измерений"),
    ("/object/resources", "resources", "ресурсов"),
    ("/object/enum_values", "enum_values", "значений перечисления"),
    ("/object/content", "content", "элементов состава"),
    ("/object/items", "items", "элементов"),
    ("/object/rights/objects", "rights_objects", "объектов прав"),
];

const FORM_ARRAY_TARGETS: &[(&str, &str, &str)] = &[
    ("/object/form/bindings", "bindings", "привязок"),
    ("/object/form/elements", "elements", "элементов формы"),
    ("/object/form/attributes", "attributes", "реквизитов формы"),
    ("/object/form/parameters", "parameters", "параметров формы"),
];

fn tokens_for_bytes(bytes: usize) -> usize {
    bytes.saturating_add(3) / 4
}

fn push_budget_reason(body: &mut Value, path: &str) {
    body["truncated"] = json!(true);
    if !body.get("completeness").is_some_and(Value::is_object) {
        body["completeness"] = json!({"status": "partial", "reasons": []});
    }
    body["completeness"]["status"] = json!("partial");
    let reason = json!({"code": "output_budget", "path": path});
    if let Some(reasons) = body["completeness"]["reasons"].as_array_mut() {
        if !reasons.contains(&reason) {
            reasons.push(reason);
        }
    }
}

/// Remove stale completeness reasons whose JSON pointer references an index `>= keep` inside
/// a truncated array `ptr` (or any index when `keep == 0`). Keeping reasons for dropped
/// items both points at non-existent indices and prevents budget reduction from taking effect.
fn prune_completeness_reasons(body: &mut Value, ptr: &str, keep: usize) {
    let Some(reasons) = body.pointer_mut("/completeness/reasons").and_then(Value::as_array_mut)
    else {
        return;
    };
    let prefix = format!("{ptr}/");
    reasons.retain(|reason| {
        let Some(path) = reason.get("path").and_then(Value::as_str) else {
            return true;
        };
        let Some(rest) = path.strip_prefix(&prefix) else {
            return true;
        };
        let seg = rest.split('/').next().unwrap_or("");
        match seg.parse::<usize>() {
            Ok(idx) => idx < keep,
            Err(_) => keep > 0,
        }
    });
}

fn strip_verbose_member_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let is_member_detail = line.starts_with("- ChoiceParameters ")
            || line.starts_with("- ChoiceParameterLinks ")
            || line.starts_with("- FillChecking ")
            || line.starts_with("- Use ")
            || line.starts_with("- FillValue ")
            || line.starts_with("- Синоним Attribute.")
            || line.starts_with("- Синоним TabularSection.")
            || line.starts_with("- Синоним Dimension.")
            || line.starts_with("- Синоним Resource.")
            || line.starts_with("- Языки синонима Attribute.")
            || line.starts_with("- Языки синонима TabularSection.")
            || line.starts_with("- Языки синонима Dimension.")
            || line.starts_with("- Языки синонима Resource.");
        if !is_member_detail {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn strip_form_choice_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        if !line.starts_with("  Choice/fill:") {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn strip_empty_form_properties(form: &mut Value) -> bool {
    let mut stripped = false;
    for key in ["elements", "attributes"] {
        if let Some(items) = form.get_mut(key).and_then(Value::as_array_mut) {
            for item in items {
                if let Some(obj) = item.as_object_mut() {
                    if obj.remove("properties").is_some() {
                        stripped = true;
                    }
                }
            }
        }
    }
    stripped
}

fn render_trimmed_card_text(
    original_text: &str,
    body: &Value,
    omitted: &[(&str, usize, usize)],
    required_tokens: usize,
) -> String {
    let header = original_text.lines().next().unwrap_or("# Карточка метаданных");
    let mut out = format!("{header}\n\n");
    let is_form = body.pointer("/object/form").is_some_and(Value::is_object);
    if is_form {
        if let Some(form) = body.pointer("/object/form") {
            for (field, title) in [
                ("parameters", "Параметры формы"),
                ("attributes", "Реквизиты формы"),
                ("elements", "Элементы формы"),
                ("bindings", "Привязки"),
            ] {
                if let Some(items) = form.get(field).and_then(Value::as_array) {
                    if !items.is_empty() {
                        let _ = writeln!(out, "## {title} ({})", items.len());
                        for item in items {
                            let label = item
                                .get("name")
                                .and_then(Value::as_str)
                                .or_else(|| item.get("event").and_then(Value::as_str))
                                .or_else(|| {
                                    item.get("path")
                                        .and_then(Value::as_array)
                                        .and_then(|p| p.last())
                                        .and_then(Value::as_str)
                                })
                                .unwrap_or("?");
                            let _ = writeln!(out, "- {label}");
                        }
                        out.push('\n');
                    }
                }
            }
        }
    } else if let Some(object) = body.get("object") {
        for (ptr, title) in [
            ("/attributes", "Реквизиты"),
            ("/tabular_sections", "Табличные части"),
            ("/dimensions", "Измерения"),
            ("/resources", "Ресурсы"),
            ("/enum_values", "Значения перечисления"),
            ("/predefined_items", "Предопределённые элементы"),
            ("/read_properties/predefined_accounts", "Предопределённые счета"),
            ("/read_properties/exchange_plan_content", "Состав плана обмена"),
            ("/content", "Состав"),
            ("/items", "Элементы"),
            ("/rights/objects", "Объекты прав"),
        ] {
            if let Some(items) = object.pointer(ptr).and_then(Value::as_array) {
                if !items.is_empty() {
                    let _ = writeln!(out, "## {title} ({})", items.len());
                    for item in items {
                        let label = item
                            .as_str()
                            .or_else(|| item.get("name").and_then(Value::as_str))
                            .or_else(|| item.get("object").and_then(Value::as_str))
                            .or_else(|| item.get("metadata").and_then(Value::as_str))
                            .unwrap_or("?");
                        let _ = writeln!(out, "- {label}");
                    }
                    out.push('\n');
                }
            }
        }
    }
    let parts: Vec<String> = omitted
        .iter()
        .map(|(label, shown, total)| {
            format!("{label}: показано {shown} из {total} (осталось {})", total - shown)
        })
        .collect();
    if parts.is_empty() {
        let _ = write!(
            out,
            "Подробности карточки усечены под max_output_tokens. Для полной карточки укажите max_output_tokens >= {required_tokens}."
        );
    } else {
        let _ = write!(
            out,
            "Карточка усечена под max_output_tokens ({}). Для полной карточки укажите max_output_tokens >= {required_tokens}.",
            parts.join("; ")
        );
    }
    out
}

fn try_progressive_trim(
    original_text: &str,
    original_body: &Value,
    ceiling: usize,
    required_tokens: usize,
) -> Option<CallToolResult> {
    let mut body = original_body.clone();
    body["required_output_tokens"] = json!(required_tokens);

    // Stage 1: strip verbose per-member / per-element details while keeping all items.
    let mut stage1_text = original_text.to_owned();
    let mut stripped_details = false;
    if body
        .pointer("/object/read_properties/members")
        .and_then(Value::as_array)
        .is_some_and(|members| !members.is_empty())
    {
        if let Some(members) = body.pointer_mut("/object/read_properties/members") {
            *members = json!([]);
        }
        prune_completeness_reasons(&mut body, "/object/read_properties/members", 0);
        stage1_text = strip_verbose_member_lines(&stage1_text);
        push_budget_reason(&mut body, "/object/read_properties/members");
        stripped_details = true;
    }
    if let Some(form) = body.pointer_mut("/object/form") {
        if form.is_object() && strip_empty_form_properties(form) {
            stage1_text = strip_form_choice_lines(&stage1_text);
            push_budget_reason(&mut body, "/object/form");
            stripped_details = true;
        }
    }
    if stripped_details {
        let _ = write!(
            stage1_text,
            "\nПодробные свойства элементов/реквизитов опущены из-за max_output_tokens; для полной карточки укажите max_output_tokens >= {required_tokens}."
        );
        let candidate =
            crate::tools::response::structured_with_text(stage1_text.clone(), body.clone());
        if live_result_payload_bytes(&candidate) <= ceiling {
            return Some(candidate);
        }
    }

    // Stage 2: truncate item arrays (largest serialized arrays first) via binary search,
    // pruning stale completeness reasons for dropped tails.
    let is_form = body.pointer("/object/form").is_some_and(Value::is_object);
    let targets = if is_form { FORM_ARRAY_TARGETS } else { OBJECT_ARRAY_TARGETS };
    let originals: Vec<(&str, &str, &str, Vec<Value>)> = targets
        .iter()
        .filter_map(|(ptr, key, label)| {
            let items = body.pointer(ptr)?.as_array()?;
            (!items.is_empty()).then(|| (*ptr, *key, *label, items.clone()))
        })
        .collect();
    if originals.is_empty() {
        return None;
    }

    let mut kept: Vec<usize> = originals.iter().map(|(_, _, _, items)| items.len()).collect();
    let build_candidate = |kept: &[usize]| -> CallToolResult {
        let mut candidate_body = body.clone();
        let mut omitted_map = Map::new();
        let mut omitted_labels = Vec::new();
        for (idx, (ptr, key, label, items)) in originals.iter().enumerate() {
            let keep = kept[idx];
            if let Some(slot) = candidate_body.pointer_mut(ptr) {
                *slot = Value::Array(items[..keep].to_vec());
            }
            if keep < items.len() {
                prune_completeness_reasons(&mut candidate_body, ptr, keep);
                push_budget_reason(&mut candidate_body, ptr);
                omitted_map.insert(
                    (*key).to_owned(),
                    json!({
                        "shown": keep,
                        "total": items.len(),
                        "remaining": items.len() - keep,
                    }),
                );
                omitted_labels.push((*label, keep, items.len()));
            }
        }
        if !omitted_map.is_empty() {
            candidate_body["omitted_counts"] = Value::Object(omitted_map);
        }
        let text = render_trimmed_card_text(
            original_text,
            &candidate_body,
            &omitted_labels,
            required_tokens,
        );
        crate::tools::response::structured_with_text(text, candidate_body)
    };

    // First try keeping all items with the compact text summary alone.
    let compact = build_candidate(&kept);
    if live_result_payload_bytes(&compact) <= ceiling {
        return Some(compact);
    }

    // Order arrays by serialized byte size descending so one oversized section (e.g. a wide
    // tabular section) is trimmed before small collections (e.g. a single predefined item).
    let mut order: Vec<usize> = (0..originals.len()).collect();
    order.sort_by_key(|&idx| {
        std::cmp::Reverse(crate::tools::response::serialized_bytes(&originals[idx].3))
    });

    for &idx in &order {
        let total = originals[idx].3.len();
        kept[idx] = 0;
        if live_result_payload_bytes(&build_candidate(&kept)) > ceiling {
            continue;
        }
        let mut lo = 0usize;
        let mut hi = total;
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            kept[idx] = mid;
            if live_result_payload_bytes(&build_candidate(&kept)) <= ceiling {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        kept[idx] = lo;
        break;
    }

    // If any earlier array was zeroed while a larger later array caused the overflow, try
    // restoring a fitting prefix into zeroed arrays (smallest first).
    if live_result_payload_bytes(&build_candidate(&kept)) <= ceiling {
        for &idx in order.iter().rev() {
            if kept[idx] == 0 {
                let total = originals[idx].3.len();
                let mut lo = 0usize;
                let mut hi = total;
                while lo < hi {
                    let mid = lo + (hi - lo).div_ceil(2);
                    kept[idx] = mid;
                    if live_result_payload_bytes(&build_candidate(&kept)) <= ceiling {
                        lo = mid;
                    } else {
                        hi = mid - 1;
                    }
                }
                kept[idx] = lo;
            }
        }
    }

    if !kept.iter().any(|&k| k > 0) {
        return None;
    }
    let final_card = build_candidate(&kept);
    (live_result_payload_bytes(&final_card) <= ceiling).then_some(final_card)
}

/// Enforce the combined wire budget. Attempts progressive card trimming first; falls back
/// to explicit `object: null` with `required_output_tokens` only when the budget cannot fit
/// even a minimal partial card. For structured responses without an `"object"` payload (such
/// as summary trees), falls back to text truncation rather than failing with `budget_too_small`.
pub fn bound_source_response(
    mut result: CallToolResult,
    max_output_tokens: usize,
) -> Result<CallToolResult, McpError> {
    let ceiling = max_output_tokens.saturating_mul(4);
    let full_bytes = live_result_payload_bytes(&result);
    if full_bytes <= ceiling {
        return Ok(result);
    }
    let required_tokens = tokens_for_bytes(full_bytes);

    let has_object = result
        .structured_content
        .as_ref()
        .is_some_and(|body| body.get("object").is_some_and(Value::is_object));

    if has_object {
        if let Some(body) = result.structured_content.as_ref() {
            let original_text = result
                .content
                .iter()
                .filter_map(|c| c.as_text())
                .map(|t| t.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            if let Some(trimmed) =
                try_progressive_trim(&original_text, body, ceiling, required_tokens)
            {
                return Ok(trimmed);
            }
        }
    }

    if result.structured_content.as_ref().is_some_and(|body| body.get("object").is_some()) {
        if let Some(body) = result.structured_content.as_mut() {
            let identity =
                body.get("object").and_then(|obj| obj.get("name")).cloned().unwrap_or(Value::Null);
            body["object"] = Value::Null;
            body["name"] = identity;
            body["completeness"] =
                json!({"status":"partial","reasons":[{"code":"output_budget","path":"/object"}]});
            body["truncated"] = json!(true);
            body["required_output_tokens"] = json!(required_tokens);
            result.content = vec![ContentBlock::text(format!(
                "Карточка не помещается в max_output_tokens; свойства не выданы. Для полной карточки укажите max_output_tokens >= {required_tokens}."
            ))];
        }
    } else {
        // Plain text or non-object structured payload (e.g. summary tree): drop JSON mirror
        // if it doesn't fit and truncate text gracefully.
        result.structured_content = None;
        let mut text = String::new();
        for content in &result.content {
            if let Some(value) = content.as_text() {
                text.push_str(&value.text);
            }
        }
        crate::tools::response::truncate_text_to_budget(
            &mut text,
            max_output_tokens / 2,
            "\n-- усечено под max_output_tokens --",
        );
        result.content = vec![ContentBlock::text(text)];
    }
    if live_result_payload_bytes(&result) <= ceiling {
        Ok(result)
    } else {
        Err(metadata_budget_error(live_result_payload_bytes(&result)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progressive_trim_prunes_stale_member_reasons_and_keeps_small_earlier_arrays() {
        let cols: Vec<_> = (0..40)
            .map(|i| {
                json!({
                    "name": format!("C{i}"),
                    "uuid": "00000000-0000-0000-0000-000000000001",
                    "attr_type": "Boolean"
                })
            })
            .collect();
        let member_reasons: Vec<_> = (0..50)
            .map(|i| {
                json!({
                    "code": "property_unavailable",
                    "path": format!("/object/read_properties/members/{i}/use_mode")
                })
            })
            .collect();
        let body = json!({
            "schema_version": "2",
            "source": "source",
            "object": {
                "name": "C",
                "read_properties": {"members": [{"path": ["Attribute", "A"]}]},
                "predefined_items": [{"name": "One"}],
                "tabular_sections": [{"name": "Rows", "attributes": cols}]
            },
            "completeness": {"status": "partial", "reasons": member_reasons},
            "truncated": false
        });
        let result = bound_source_response(
            crate::tools::response::structured_with_text("# C".into(), body),
            600,
        )
        .unwrap();
        let out = result.structured_content.as_ref().unwrap();
        assert_eq!(out["object"]["predefined_items"][0]["name"], "One");
        let reasons = out["completeness"]["reasons"].as_array().unwrap();
        assert!(
            !reasons.iter().any(|r| r["path"]
                .as_str()
                .is_some_and(|p| p.starts_with("/object/read_properties/members/"))),
            "stale per-member reasons must be pruned: {reasons:?}"
        );
    }

    #[test]
    fn progressive_trim_handles_listing_items_and_non_object_structured_payloads() {
        let items: Vec<_> = (0..40)
            .map(|i| json!({"name": format!("Dialog{i:02}"), "root_id": "Extension"}))
            .collect();
        let body = json!({
            "schema_version": "2",
            "source": "source",
            "object": {"name": "forms", "items": items},
            "completeness": {"status": "complete", "reasons": []},
            "truncated": false
        });
        let text = format!("# Forms\n{}", "- Dialog00 [Extension]\n".repeat(40));
        let trimmed =
            bound_source_response(crate::tools::response::structured_with_text(text, body), 512)
                .unwrap();
        let trimmed_items =
            trimmed.structured_content.as_ref().unwrap()["object"]["items"].as_array().unwrap();
        assert!(!trimmed_items.is_empty() && trimmed_items.len() < 40);

        let non_object = crate::tools::response::structured_with_text(
            "A".repeat(2000),
            json!({"schema_version": "2", "categories": {"Справочник": 10}}),
        );
        let bounded = bound_source_response(non_object, 128).unwrap();
        assert!(live_result_payload_bytes(&bounded) <= 512);

        // Role `rights.objects` renders each entry's `object` field in text (not `?`).
        let rows: Vec<_> = (0..40)
            .map(|i| {
                json!({
                    "object": format!("Catalog.C{i}"),
                    "rights": [{"name": "Read", "value": true, "restrictions": []}]
                })
            })
            .collect();
        let role_body = json!({
            "schema_version": "2",
            "source": "source",
            "object": {"name": "Reader", "rights": {"objects": rows}},
            "completeness": {"status": "complete", "reasons": []},
            "truncated": false
        });
        let trimmed_role = bound_source_response(
            crate::tools::response::structured_with_text("# Роль: Reader".into(), role_body),
            512,
        )
        .unwrap();
        assert_eq!(
            trimmed_role.structured_content.as_ref().unwrap()["object"]["rights"]["objects"][0]
                ["object"],
            "Catalog.C0"
        );
        assert!(
            trimmed_role.content[0].as_text().unwrap().text.contains("- Catalog.C0"),
            "{}",
            trimmed_role.content[0].as_text().unwrap().text
        );
    }
}
