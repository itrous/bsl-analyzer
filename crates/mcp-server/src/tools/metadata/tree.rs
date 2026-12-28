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
use rmcp::ErrorData as McpError;
use serde_json::{json, Value};

use super::{
    belonging_mark, checkpointed, escape_markdown, live_result_payload_bytes,
    truncate_tree_to_wire_budget, ServiceKind,
};
use bsl_metadata::metadata_object::MdoType;

pub(super) fn live_metadata_error(meta_type: &str, error: onec_client::Error) -> McpError {
    if matches!(error, onec_client::Error::Status { status: 400, .. }) {
        if let Some(plural) = live_plural_suggestion(meta_type) {
            return McpError::internal_error(
                format!(
                    "Ошибка чтения метаданных 1С: {error} (в режиме infobase используйте \
                     множественное число `{plural}`)"
                ),
                None,
            );
        }
    }
    McpError::internal_error(format!("Ошибка чтения метаданных 1С: {error}"), None)
}

fn live_plural_suggestion(meta_type: &str) -> Option<&'static str> {
    let trimmed = meta_type.trim();
    if MdoType::is_plural_form(trimmed) {
        return None;
    }
    if let Ok(mdo) = trimmed.parse::<MdoType>() {
        return mdo.russian_plural().or(match mdo {
            MdoType::CommonModule => Some("ОбщиеМодули"),
            MdoType::EventSubscription => Some("ПодпискиНаСобытия"),
            MdoType::Subsystem => Some("Подсистемы"),
            MdoType::Role => Some("Роли"),
            MdoType::ScheduledJob => Some("РегламентныеЗадания"),
            _ => None,
        });
    }
    match stdx::case::CaseExt::fold_lower(trimmed).as_str() {
        "httpсервис" | "httpservice" => Some("HTTPСервисы"),
        "webсервис" | "webservice" => Some("WebСервисы"),
        "сервисинтеграции" | "integrationservice" => Some("СервисыИнтеграции"),
        "определяемыйтип" | "definedtype" => Some("ОпределяемыеТипы"),
        "функциональнаяопция" | "functionaloption" => {
            Some("ФункциональныеОпции")
        }
        "параметрфункциональныхопций" | "functionaloptionsparameter" => {
            Some("ПараметрыФункциональныхОпций")
        }
        "общаякоманда" | "commoncommand" => Some("ОбщиеКоманды"),
        "общаякартинка" | "commonpicture" => Some("ОбщиеКартинки"),
        "общаяформа" | "commonform" => Some("ОбщиеФормы"),
        "общиймакет" | "commontemplate" => Some("ОбщиеМакеты"),
        "общийреквизит" | "commonattribute" => Some("ОбщиеРеквизиты"),
        "журналдокументов" | "documentjournal" => Some("ЖурналыДокументов"),
        "параметрсеанса" | "sessionparameter" => Some("ПараметрыСеанса"),
        "группакоманд" | "commandgroup" => Some("ГруппыКоманд"),
        "критерийотбора" | "filtercriterion" => Some("КритерииОтбора"),
        "хранилищенастроек" | "settingsstorage" => Some("ХранилищаНастроек"),
        "элементстиля" | "styleitem" => Some("ЭлементыСтиля"),
        "стиль" | "style" => Some("Стили"),
        "язык" | "language" => Some("Языки"),
        "пакетxdto" | "xdtopackage" => Some("ПакетыXDTO"),
        "wsссылка" | "wsreference" => Some("WSСсылки"),
        "нумератордокументов" | "documentnumerator" => {
            Some("НумераторыДокументов")
        }
        "последовательность" | "sequence" => Some("Последовательности"),
        "бот" | "bot" => Some("Боты"),
        "интерфейс" | "interface" => Some("Интерфейсы"),
        _ => None,
    }
}

pub(super) fn normalize_filter_category(raw: &str) -> String {
    let head = raw.split('.').next().unwrap_or(raw).trim();
    let depluralised = head.strip_suffix(['s', 'S']).filter(|s| !s.is_empty());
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
        "подсистемы" => "Подсистема".to_string(),
        "регламентныезадания" => "РегламентноеЗадание".to_string(),
        _ => head.to_string(),
    }
}

/// Resolve a normalized category filter to an `MdoType`, accepting singular and plural forms.
pub(super) fn parse_category_mdo_type(category: &str) -> Option<MdoType> {
    category.parse::<MdoType>().ok().or_else(|| MdoType::from_plural(category))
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

/// Shared payload for rendering `metadata info` from either a `Configuration` or
/// `MetadataListingInput`.
pub(super) struct ConfigurationInfoView<'a> {
    pub(super) name: &'a str,
    pub(super) uuid: String,
    pub(super) version: Option<&'a str>,
    pub(super) vendor: Option<&'a str>,
    pub(super) script_variant: Option<&'a str>,
    pub(super) compatibility_mode: Option<&'a str>,
    pub(super) modality_use_mode: Option<&'a str>,
    pub(super) categories: BTreeMap<String, usize>,
    pub(super) common_modules: usize,
    pub(super) metadata_objects: usize,
    pub(super) registers: usize,
    pub(super) event_subscriptions: usize,
    pub(super) defined_types: usize,
    pub(super) scheduled_jobs: usize,
    pub(super) roles: usize,
    pub(super) subsystems: usize,
    pub(super) read_object_counts: [(bsl_metadata::read_object::ReadObjectKind, usize); 3],
    pub(super) http_services: usize,
    pub(super) web_services: usize,
    pub(super) integration_services: usize,
    pub(super) extensions: Vec<ExtensionInfoView<'a>>,
}

pub(super) struct ExtensionInfoView<'a> {
    pub(super) name: &'a str,
    pub(super) version: Option<&'a str>,
    pub(super) total_objects: usize,
}

pub(super) fn render_configuration_info(view: ConfigurationInfoView<'_>) -> CallToolResult {
    let total_objects: usize = view.categories.values().sum();

    let mut out = format!("# Конфигурация: {}\n\n", view.name);
    let _ = writeln!(out, "- UUID: {}", view.uuid);
    if let Some(version) = view.version {
        let _ = writeln!(out, "- Версия: {}", escape_markdown(version));
    }
    if let Some(vendor) = view.vendor {
        let _ = writeln!(out, "- Поставщик: {}", escape_markdown(vendor));
    }
    if let Some(script_variant) = view.script_variant {
        let _ = writeln!(out, "- Вариант встроенного языка: {}", escape_markdown(script_variant));
    }
    let _ = writeln!(out, "- Всего объектов метаданных: {total_objects}");
    let _ = writeln!(out, "- Общие модули: {}", view.common_modules);
    let _ = writeln!(out, "- Объекты метаданных: {}", view.metadata_objects);
    let _ = writeln!(out, "- Регистры: {}", view.registers);
    let _ = writeln!(out, "- Подписки на события: {}", view.event_subscriptions);
    let _ = writeln!(out, "- Определяемые типы: {}", view.defined_types);
    let _ = writeln!(out, "- Регламентные задания: {}", view.scheduled_jobs);
    let _ = writeln!(out, "- Роли: {}", view.roles);
    let _ = writeln!(out, "- Подсистемы: {}", view.subsystems);
    for (kind, count) in view.read_object_counts {
        let _ = writeln!(out, "- {}: {count}", kind.russian_name());
    }
    let _ = writeln!(out, "- HTTP-сервисы: {}", view.http_services);
    let _ = writeln!(out, "- Web-сервисы: {}", view.web_services);
    let _ = writeln!(out, "- Сервисы интеграции: {}", view.integration_services);
    for (category, count) in &view.categories {
        if bsl_metadata::xml_parser::extra_child_kind_alias(category).is_some() {
            let _ = writeln!(out, "- {category}: {count}");
        }
    }

    let mut ext_json = Vec::with_capacity(view.extensions.len());
    if !view.extensions.is_empty() {
        let _ = writeln!(out, "\n## Расширения ({})\n", view.extensions.len());
        for ext in &view.extensions {
            match ext.version {
                Some(ver) => {
                    let _ = writeln!(
                        out,
                        "- **{}** (v{}): {} объектов",
                        ext.name,
                        escape_markdown(ver),
                        ext.total_objects
                    );
                }
                None => {
                    let _ = writeln!(out, "- **{}**: {} объектов", ext.name, ext.total_objects);
                }
            }
            ext_json.push(json!({
                "name": ext.name,
                "version": ext.version,
                "total_objects": ext.total_objects,
            }));
        }
    }

    let _ = writeln!(
        out,
        "\nCompatibilityMode: {}\nModalityUseMode: {}\nИсточник: source",
        view.compatibility_mode.unwrap_or("unknown"),
        view.modality_use_mode.unwrap_or("unknown")
    );
    let mut reasons = Vec::new();
    if view.compatibility_mode.is_none() {
        reasons.push(
            json!({"code":"property_unavailable","path":"/configuration/compatibility_mode"}),
        );
    }
    if view.modality_use_mode.is_none() {
        reasons
            .push(json!({"code":"property_unavailable","path":"/configuration/modality_use_mode"}));
    }
    crate::tools::response::structured_with_text(
        out,
        json!({
            "schema_version":"2", "source":"source", "configuration": {
                "name":view.name,
                "version":view.version,
                "vendor":view.vendor,
                "script_variant":view.script_variant,
                "total_objects":total_objects,
                "compatibility_mode":view.compatibility_mode,
                "modality_use_mode":view.modality_use_mode,
                "extensions":ext_json,
            }, "completeness":{"status":if reasons.is_empty() {"complete"} else {"partial"},"reasons":reasons},"truncated":false
        }),
    )
}

/// Shared renderer for unfiltered `metadata tree` responses from either `Configuration`
/// or `MetadataListingInput`.
pub(super) fn render_summary_tree_response(
    base_name: &str,
    base_categories: BTreeMap<String, usize>,
    extensions: Vec<(&str, BTreeMap<String, usize>)>,
    max_output_tokens: usize,
) -> CallToolResult {
    let base_total: usize = base_categories.values().sum();

    let mut out = format!("# {base_name} — дерево метаданных\n\n");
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

    let mut ext_json = Vec::with_capacity(extensions.len());
    for (name, ext_categories) in extensions {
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
        "configuration": base_name,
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

/// Build the unfiltered `metadata tree` response carrying both Markdown and `structuredContent`
/// when both fit in `max_output_tokens`, falling back gracefully to truncated text on tight
/// budgets instead of failing with `budget_too_small`.
pub(super) fn build_summary_tree_response_refs(
    db: &ide::RootDatabaseImpl,
    config: &Configuration,
    extensions: &[(&str, &Configuration)],
    max_output_tokens: usize,
) -> CallToolResult {
    let base_categories = configuration_category_counts(Some(db), config);
    let ext_categories = extensions
        .iter()
        .map(|(name, ext_config)| (*name, configuration_category_counts(Some(db), ext_config)))
        .collect();
    render_summary_tree_response(config.name(), base_categories, ext_categories, max_output_tokens)
}

/// Shared filtered `metadata tree` orchestration (category pass → substring pass → error with
/// available categories, plus wire-budget truncation and structured response framing).
#[allow(
    clippy::too_many_arguments,
    reason = "the filter's inputs plus one accumulator per grouping"
)]
pub(super) fn assemble_filtered_tree_response<R>(
    raw_filter: &str,
    roots: &[R],
    has_extensions: bool,
    max_output_tokens: usize,
    scope_of: impl Fn(&R) -> (Option<&str>, String),
    mut by_category: impl FnMut(&R, Option<&str>) -> Option<(String, Vec<Value>)>,
    mut by_substring: impl FnMut(&R, Option<&str>) -> Option<(String, Vec<Value>)>,
    mut category_keys: impl FnMut(&R) -> Vec<String>,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let has_card = super::kind_without_card(&normalize_filter_category(raw_filter)).is_none();
    let note_for = |card_ok: bool| {
        if card_ok {
            "\n-- список усечён под max_output_tokens; повысьте бюджет или запросите объект действием `object` --\n"
        } else {
            "\n-- список усечён под max_output_tokens; повысьте бюджет для полного списка --\n"
        }
    };

    // 1. Try exact/plural category match across base + extensions.
    let mut cat_out = String::new();
    let mut cat_sections = Vec::new();
    let mut cat_items = Vec::new();
    for root in roots {
        let (label, heading) = scope_of(root);
        if let Some((listing, mut items)) = by_category(root, label) {
            if has_extensions {
                let start = cat_out.len();
                let _ = writeln!(cat_out, "## {heading}\n");
                cat_out.push_str(&listing);
                cat_sections.push((start, heading));
            } else {
                cat_out.push_str(&listing);
            }
            cat_items.append(&mut items);
        }
    }
    if !cat_out.is_empty() {
        let before = cat_out.len();
        if cat_sections.is_empty() {
            truncate_tree_to_wire_budget(&mut cat_out, max_output_tokens, note_for(has_card));
        } else {
            super::truncate_sections_to_budget(
                &mut cat_out,
                &cat_sections,
                max_output_tokens,
                has_card,
            );
        }
        let truncated = cat_out.len() != before;
        if truncated {
            let kept_rows = cat_out.lines().filter(|line| line.starts_with("- ")).count();
            cat_items.truncate(kept_rows);
        }
        return Ok(finalize_filtered_tree_response(
            cat_out,
            raw_filter,
            "category",
            cat_items,
            truncated,
            max_output_tokens,
        ));
    }

    // 2. Fallback: case-insensitive substring match over object names across base + extensions.
    let mut sub_out = String::new();
    let mut sub_sections = Vec::new();
    let mut sub_items = Vec::new();
    for root in roots {
        let (label, heading) = scope_of(root);
        if let Some((listing, mut items)) = by_substring(root, label) {
            if has_extensions {
                let start = sub_out.len();
                let _ = writeln!(sub_out, "## {heading}\n");
                sub_out.push_str(&listing);
                sub_sections.push((start, heading));
            } else {
                sub_out.push_str(&listing);
            }
            sub_items.append(&mut items);
        }
    }
    if !sub_out.is_empty() {
        let sub_has_card = sub_items.iter().any(|item| {
            item.get("category")
                .and_then(Value::as_str)
                .is_none_or(|cat| super::kind_without_card(cat).is_none())
        });
        let before = sub_out.len();
        if sub_sections.is_empty() {
            truncate_tree_to_wire_budget(&mut sub_out, max_output_tokens, note_for(sub_has_card));
        } else {
            super::truncate_sections_to_budget(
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
        return Ok(finalize_filtered_tree_response(
            sub_out,
            raw_filter,
            "substring",
            sub_items,
            truncated,
            max_output_tokens,
        ));
    }

    let mut available: Vec<String> = Vec::new();
    for root in roots {
        for key in category_keys(root) {
            if !available.contains(&key) {
                available.push(key);
            }
        }
    }
    available.sort();
    Err(rmcp::ErrorData::invalid_params(
        format!(
            "По фильтру '{raw_filter}' не найдены ни категория, ни объекты. Доступные категории: {}. Вызовите metadata с action=\"tree\" без фильтра для списка категорий.",
            if available.is_empty() { "нет".to_owned() } else { available.join(", ") }
        ),
        None,
    ))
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
