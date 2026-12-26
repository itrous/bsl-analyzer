//! Shared category counting, substring filtering, and structured payloads for `metadata tree`
//! and `metadata info`.
//!
//! Keeps base configuration, extensions, `tree`, and `info` reading the exact same set of
//! categories (including `DocumentJournal` and extra `ChildObjects` such as `CommonForm`,
//! `SessionParameter`, `DocumentNumerator`, and `Sequence`).

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write;

use bsl_metadata::traits::MdObject;
use bsl_metadata::{Configuration, ObjectBelonging};
use rmcp::model::{CallToolResult, ContentBlock};
use serde_json::{json, Value};

use super::{
    belonging_mark, checkpointed, escape_markdown, live_result_payload_bytes,
    truncate_tree_to_wire_budget, ServiceKind,
};
use bsl_metadata::metadata_object::MdoType;

pub(super) fn normalize_filter_category(raw: &str) -> String {
    let head = raw.split('.').next().unwrap_or(raw).trim();
    let depluralised = head.strip_suffix('s').filter(|s| !s.is_empty());
    if let Some(en) = depluralised {
        if en.parse::<MdoType>().is_ok() {
            return en.to_string();
        }
    }
    match head.to_lowercase().as_str() {
        "справочники" => "Справочник".to_string(),
        "документы" => "Документ".to_string(),
        "отчеты" | "отчёты" => "Отчет".to_string(),
        "обработки" => "Обработка".to_string(),
        "перечисления" => "Перечисление".to_string(),
        "задачи" => "Задача".to_string(),
        "константы" => "Константа".to_string(),
        "бизнеспроцессы" => "БизнесПроцесс".to_string(),
        "планыобмена" => "ПланОбмена".to_string(),
        _ => head.to_string(),
    }
}

pub(super) fn format_common_module_flags(m: &bsl_metadata::CommonModule) -> String {
    let mut flags = Vec::new();
    if m.is_server() {
        flags.push("Сервер");
    }
    if m.is_client_managed_application() {
        flags.push("Клиент");
    }
    if m.is_client_ordinary_application() {
        flags.push("Клиент (обычное приложение)");
    }
    if m.is_external_connection() {
        flags.push("Внешнее соединение");
    }
    if m.is_global() {
        flags.push("Глобальный");
    }
    if m.is_privileged() {
        flags.push("Привилегированный");
    }
    if m.is_server_call() {
        flags.push("ВызовСервера");
    }
    match m.return_values_reuse() {
        bsl_metadata::ReturnValueReuse::DuringRequest => {
            flags.push("Повторное использование (на время вызова)");
        }
        bsl_metadata::ReturnValueReuse::DuringSession => {
            flags.push("Повторное использование (на время сеанса)");
        }
        bsl_metadata::ReturnValueReuse::DontUse | bsl_metadata::ReturnValueReuse::Unknown => {}
    }
    if flags.is_empty() {
        String::new()
    } else {
        format!("[{}]", flags.join(", "))
    }
}

pub(super) fn format_service_listing(
    db: &ide::RootDatabaseImpl,
    config: &Configuration,
    kind: ServiceKind,
    scope: Option<&str>,
    mark: &str,
    out: &mut String,
    items: &mut Vec<Value>,
) -> bool {
    let belonging = scope.map(|_| ObjectBelonging::Unknown);
    match kind {
        ServiceKind::Http => {
            let services = config.http_services();
            if services.is_empty() {
                return false;
            }
            let _ = writeln!(out, "# HTTPСервисы ({})\n", services.len());
            for service in checkpointed(db, services) {
                let _ = writeln!(out, "- {}{mark}", service.name());
                items.push(tree_item_json("HTTPСервис", service.name(), scope, belonging));
            }
            true
        }
        ServiceKind::Web => {
            let services = config.web_services();
            if services.is_empty() {
                return false;
            }
            let _ = writeln!(out, "# WebСервисы ({})\n", services.len());
            for service in checkpointed(db, services) {
                let _ = writeln!(out, "- {}{mark}", service.name());
                items.push(tree_item_json("WebСервис", service.name(), scope, belonging));
            }
            true
        }
        ServiceKind::Integration => {
            let services = config.integration_services();
            if services.is_empty() {
                return false;
            }
            let _ = writeln!(out, "# СервисыИнтеграции ({})\n", services.len());
            for service in checkpointed(db, services) {
                let _ = writeln!(out, "- {}{mark}", service.name());
                items.push(tree_item_json("СервисИнтеграции", service.name(), scope, belonging));
            }
            true
        }
    }
}

fn checkpoint(db: Option<&ide::RootDatabaseImpl>) {
    if let Some(db) = db {
        salsa::Database::unwind_if_revision_cancelled(db);
    }
}

/// Build a structured tree item carrying the raw object name (never Markdown decoration),
/// category, scope (`"base"` or extension name), and belonging when inside an extension.
pub(super) fn tree_item_json(
    category: &str,
    name: &str,
    scope: Option<&str>,
    belonging: Option<ObjectBelonging>,
) -> Value {
    let mut item = json!({
        "category": category,
        "name": name,
        "scope": scope.unwrap_or("base"),
    });
    if let Some(belonging) = belonging {
        item["object_belonging"] = json!(format!("{belonging:?}"));
    }
    item
}

/// Collect deduplicated object names for an extra child kind (e.g. `"ОбщаяФорма"`,
/// `"ЖурналДокументов"`, `"ПараметрСеанса"`), checking cancellation and avoiding O(n²) scans.
pub(super) fn extra_child_names(
    db: Option<&ide::RootDatabaseImpl>,
    config: &Configuration,
    canonical_kind: &str,
) -> Vec<String> {
    if canonical_kind != "ЖурналДокументов" {
        let Some(declared) = config.declared_child_objects().get(canonical_kind) else {
            return Vec::new();
        };
        let mut names = Vec::with_capacity(declared.len());
        for name in declared {
            checkpoint(db);
            names.push(name.clone());
        }
        return names;
    }

    let mut names = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    if let Some(journals) = config.document_journals() {
        for name in journals {
            checkpoint(db);
            if seen.insert(stdx::case::fold_lower_per_char(name.as_str())) {
                names.push(name.clone());
            }
        }
    }
    if let Some(declared) = config.declared_child_objects().get(canonical_kind) {
        for name in declared {
            checkpoint(db);
            if seen.insert(stdx::case::fold_lower_per_char(name.as_str())) {
                names.push(name.clone());
            }
        }
    }
    names
}

/// All category counts for a configuration (base or extension), shared by `metadata tree`
/// and `metadata info`. Observes cancellation on every iterated collection.
pub(super) fn configuration_category_counts(
    db: Option<&ide::RootDatabaseImpl>,
    config: &Configuration,
) -> BTreeMap<String, usize> {
    let mut categories: BTreeMap<String, usize> = BTreeMap::new();

    for obj in config.metadata_objects() {
        checkpoint(db);
        *categories.entry(obj.mdo_type.russian_name().to_owned()).or_default() += 1;
    }
    for reg in config.registers() {
        checkpoint(db);
        *categories.entry(reg.mdo_type().russian_name().to_owned()).or_default() += 1;
    }

    for (name, count) in [
        ("ОбщийМодуль", config.common_modules().len()),
        ("ПодпискаНаСобытие", config.event_subscriptions().len()),
        ("ОпределяемыйТип", config.defined_types().len()),
        ("РегламентноеЗадание", config.scheduled_jobs().len()),
        ("Подсистема", config.subsystems().len()),
        ("Роль", config.roles().len()),
        ("HTTPСервис", config.http_services().len()),
        ("WebСервис", config.web_services().len()),
        ("СервисИнтеграции", config.integration_services().len()),
    ] {
        if count > 0 {
            checkpoint(db);
            categories.insert(name.to_owned(), count);
        }
    }

    for kind in bsl_metadata::read_object::ReadObjectKind::ALL {
        let count = config.read_objects().iter().filter(|object| object.kind == kind).count();
        if count > 0 {
            checkpoint(db);
            categories.insert(kind.russian_name().to_owned(), count);
        }
    }

    let journals = extra_child_names(db, config, "ЖурналДокументов");
    if !journals.is_empty() {
        categories.insert("ЖурналДокументов".to_owned(), journals.len());
    }
    for (kind, names) in config.declared_child_objects() {
        if kind == "ЖурналДокументов" || categories.contains_key(kind) || names.is_empty()
        {
            continue;
        }
        for _ in names {
            checkpoint(db);
        }
        categories.insert(kind.clone(), names.len());
    }

    categories
}

pub(super) fn format_extra_child_category(
    db: &ide::RootDatabaseImpl,
    config: &Configuration,
    canonical_kind: &str,
    scope: Option<&str>,
    unknown_mark: &str,
    out: &mut String,
    items: &mut Vec<Value>,
) -> bool {
    let names = extra_child_names(Some(db), config, canonical_kind);
    if names.is_empty() {
        return false;
    }
    let belonging = scope.map(|_| ObjectBelonging::Unknown);
    let _ = writeln!(out, "# {canonical_kind} ({})\n", names.len());
    for name in checkpointed(db, &names) {
        let _ = writeln!(out, "- {}{unknown_mark}", escape_markdown(name));
        items.push(tree_item_json(canonical_kind, name, scope, belonging));
    }
    true
}

/// Case-insensitive substring match across every object in `config` when `filter` does not
/// name a category. Preserves scope and `ObjectBelonging` in both Markdown and structured items.
pub(super) fn format_substring_matches(
    db: &ide::RootDatabaseImpl,
    config: &Configuration,
    needle: &str,
    scope: Option<&str>,
) -> Option<(String, Vec<Value>)> {
    let needle_lower = stdx::case::CaseExt::fold_lower(needle.trim());
    if needle_lower.is_empty() {
        return None;
    }
    let extension = scope.is_some();
    let matches = |s: &str| stdx::case::CaseExt::fold_lower(s).contains(&needle_lower);
    let unknown = belonging_mark(extension, ObjectBelonging::Unknown);
    let unknown_belonging = extension.then_some(ObjectBelonging::Unknown);

    let mut grouped: BTreeMap<String, Vec<(String, Value)>> = BTreeMap::new();

    for obj in checkpointed(db, config.metadata_objects()) {
        if matches(&obj.name) || obj.name_en.as_deref().is_some_and(matches) {
            let kind = obj.mdo_type.russian_name().to_owned();
            let mark = belonging_mark(extension, obj.object_belonging);
            let line = match &obj.name_en {
                Some(en) => format!("- {} ({en}){mark}", obj.name),
                None => format!("- {}{mark}", obj.name),
            };
            let item =
                tree_item_json(&kind, &obj.name, scope, extension.then_some(obj.object_belonging));
            grouped.entry(kind).or_default().push((line, item));
        }
    }
    for reg in checkpointed(db, config.registers()) {
        if matches(reg.name()) {
            let kind = reg.mdo_type().russian_name().to_owned();
            let belonging = reg.object_belonging();
            let mark = belonging_mark(extension, belonging);
            let line = format!("- {}{mark}", reg.name());
            let item = tree_item_json(&kind, reg.name(), scope, extension.then_some(belonging));
            grouped.entry(kind).or_default().push((line, item));
        }
    }
    for m in checkpointed(db, config.common_modules()) {
        if matches(m.name()) {
            let belonging = m.object_belonging();
            let mark = belonging_mark(extension, belonging);
            let line = format!("- {}{mark}", m.name());
            let item =
                tree_item_json("ОбщийМодуль", m.name(), scope, extension.then_some(belonging));
            grouped.entry("ОбщийМодуль".to_owned()).or_default().push((line, item));
        }
    }
    for s in checkpointed(db, config.event_subscriptions()) {
        if matches(s.name()) {
            let item = tree_item_json("ПодпискаНаСобытие", s.name(), scope, unknown_belonging);
            grouped
                .entry("ПодпискаНаСобытие".to_owned())
                .or_default()
                .push((format!("- {}{unknown}", s.name()), item));
        }
    }
    for t in checkpointed(db, config.defined_types()) {
        if matches(t.name()) {
            let item = tree_item_json("ОпределяемыйТип", t.name(), scope, unknown_belonging);
            grouped
                .entry("ОпределяемыйТип".to_owned())
                .or_default()
                .push((format!("- {}{unknown}", t.name()), item));
        }
    }
    for j in checkpointed(db, config.scheduled_jobs()) {
        if matches(j.name()) {
            let item = tree_item_json("РегламентноеЗадание", j.name(), scope, unknown_belonging);
            grouped
                .entry("РегламентноеЗадание".to_owned())
                .or_default()
                .push((format!("- {}{unknown}", escape_markdown(j.name())), item));
        }
    }
    for s in checkpointed(db, config.subsystems()) {
        if matches(s.address()) {
            let mark = belonging_mark(extension, s.object_belonging);
            let item = tree_item_json(
                "Подсистема",
                s.address(),
                scope,
                extension.then_some(s.object_belonging),
            );
            grouped
                .entry("Подсистема".to_owned())
                .or_default()
                .push((format!("- {}{mark}", escape_markdown(s.address())), item));
        }
    }
    for r in checkpointed(db, config.roles()) {
        if matches(r.name()) {
            let item = tree_item_json("Роль", r.name(), scope, unknown_belonging);
            grouped
                .entry("Роль".to_owned())
                .or_default()
                .push((format!("- {}{unknown}", r.name()), item));
        }
    }
    for o in checkpointed(db, config.read_objects()) {
        if matches(&o.name) {
            let kind = o.kind.russian_name().to_owned();
            let mark = belonging_mark(extension, o.object_belonging);
            let item =
                tree_item_json(&kind, &o.name, scope, extension.then_some(o.object_belonging));
            grouped
                .entry(kind.clone())
                .or_default()
                .push((format!("- {}.{}{mark}", kind, escape_markdown(&o.name)), item));
        }
    }
    for (kind, names_iter) in [
        ("HTTPСервис", config.http_services().iter().map(|s| s.name()).collect::<Vec<_>>()),
        ("WebСервис", config.web_services().iter().map(|s| s.name()).collect::<Vec<_>>()),
        (
            "СервисИнтеграции",
            config.integration_services().iter().map(|s| s.name()).collect::<Vec<_>>(),
        ),
    ] {
        for name in checkpointed(db, names_iter) {
            if matches(name) {
                let item = tree_item_json(kind, name, scope, unknown_belonging);
                grouped
                    .entry(kind.to_owned())
                    .or_default()
                    .push((format!("- {name}{unknown}"), item));
            }
        }
    }

    let mut extra_kinds: Vec<String> = config.declared_child_objects().keys().cloned().collect();
    if !extra_kinds.iter().any(|k| k == "ЖурналДокументов") {
        extra_kinds.push("ЖурналДокументов".to_owned());
    }
    for kind in extra_kinds {
        let mut seen: HashSet<String> = HashSet::new();
        for name in extra_child_names(Some(db), config, &kind) {
            if matches(&name) && seen.insert(stdx::case::fold_lower_per_char(name.as_str())) {
                let item = tree_item_json(&kind, &name, scope, unknown_belonging);
                grouped
                    .entry(kind.clone())
                    .or_default()
                    .push((format!("- {}{unknown}", escape_markdown(&name)), item));
            }
        }
    }

    if grouped.is_empty() {
        return None;
    }

    let mut out = String::new();
    let mut items_json = Vec::new();
    for (kind, entries) in grouped {
        let _ = writeln!(out, "# {kind} ({})\n", entries.len());
        for (line, item) in entries {
            let _ = writeln!(out, "{line}");
            items_json.push(item);
        }
        out.push('\n');
    }
    Some((out, items_json))
}

/// Build the unfiltered `metadata tree` response carrying both Markdown and `structuredContent`
/// when both fit in `max_output_tokens`, falling back gracefully to truncated text on tight
/// budgets instead of failing with `budget_too_small`.
pub(super) fn build_summary_tree_response(
    db: &ide::RootDatabaseImpl,
    config: &Configuration,
    extensions: &[(String, Configuration)],
    max_output_tokens: usize,
) -> CallToolResult {
    let base_categories = configuration_category_counts(Some(db), config);
    let base_total: usize = base_categories.values().sum();

    let mut out = format!("# {} — дерево метаданных\n\n", config.name());
    let _ = writeln!(out, "Всего объектов: {base_total}\n");
    let _ = writeln!(out, "| Категория | Количество |");
    let _ = writeln!(out, "|-----------|------------|");
    for (category, count) in &base_categories {
        let _ = writeln!(out, "| {category} | {count} |");
    }
    let _ = writeln!(
        out,
        "\nИспользуйте `filter` для получения списка объектов категории или поиска по подстроке имени."
    );

    let mut ext_json = Vec::new();
    for (name, ext_config) in extensions {
        let ext_categories = configuration_category_counts(Some(db), ext_config);
        let ext_total: usize = ext_categories.values().sum();
        let _ = writeln!(out, "\n---\n\n# Расширение: {name}\n");
        let _ = writeln!(out, "Всего объектов: {ext_total}\n");
        let _ = writeln!(out, "| Категория | Количество |");
        let _ = writeln!(out, "|-----------|------------|");
        for (category, count) in &ext_categories {
            let _ = writeln!(out, "| {category} | {count} |");
        }
        ext_json.push(json!({
            "name": name,
            "total": ext_total,
            "categories": ext_categories,
        }));
    }

    let body = json!({
        "schema_version": "2",
        "source": "source",
        "configuration": config.name(),
        "total": base_total,
        "categories": base_categories,
        "extensions": ext_json,
    });
    let structured = crate::tools::response::structured_with_text(out.clone(), body);
    let ceiling = max_output_tokens.saturating_mul(4);
    if live_result_payload_bytes(&structured) <= ceiling {
        structured
    } else {
        truncate_tree_to_wire_budget(
            &mut out,
            max_output_tokens,
            "\n-- усечено под max_output_tokens --\n",
        );
        CallToolResult::success(vec![ContentBlock::text(out)])
    }
}

/// Attach `structuredContent` to a filtered `metadata tree` listing when the combined
/// text + JSON payload fits within `max_output_tokens`, falling back to text-only on tight
/// wire budgets so existing line-accurate truncation stays intact.
pub(super) fn finalize_filtered_tree_response(
    text: String,
    filter: &str,
    matched_by: &str,
    items: Vec<Value>,
    truncated: bool,
    max_output_tokens: usize,
) -> CallToolResult {
    let ceiling = max_output_tokens.saturating_mul(4);
    let structured = crate::tools::response::structured_with_text(
        text.clone(),
        json!({
            "schema_version": "2",
            "source": "source",
            "filter": filter,
            "matched_by": matched_by,
            "items": items,
            "truncated": truncated,
        }),
    );
    if live_result_payload_bytes(&structured) <= ceiling {
        structured
    } else {
        CallToolResult::success(vec![ContentBlock::text(text)])
    }
}
