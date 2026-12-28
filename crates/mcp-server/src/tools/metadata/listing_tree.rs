//! Listing-backed `metadata tree` and `metadata info` over Salsa's per-root
//! `MetadataListingInput`, `Configuration` header, and `RootSupplementalListing`.
//!
//! Avoids whole-configuration disk loads (`load_configuration_for_inspection`) and whole-
//! `Configuration` deep clones on every call, delegating response formatting and wire-budget
//! enforcement to the shared renderers in `tree.rs`.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write;
use std::path::PathBuf;
use std::sync::Arc;

use base_db::SourceDatabase as _;
use bsl_metadata::metadata_object::MdoType;
use bsl_metadata::read_object::ReadObjectKind;
use bsl_metadata::{Configuration, ObjectBelonging};
use rmcp::model::CallToolResult;
use rmcp::ErrorData as McpError;
use serde_json::Value;

use super::tree::{
    assemble_filtered_tree_response, format_common_module_flags, normalize_filter_category,
    parse_category_mdo_type, render_configuration_info, render_summary_tree_response,
    tree_item_json, ConfigurationInfoView, ExtensionInfoView,
};
use super::{
    belonging_mark, checkpointed, configs_arcs_from_db_with_roots, disk_probe, escape_markdown,
    get_configuration_info_refs, get_metadata_tree_refs, is_defined_type, parse_service_kind,
    ServiceKind,
};

struct ListingRoot {
    path: PathBuf,
    display_name: Option<String>,
    listing: ide::MetadataListingInput,
    header: Option<Arc<Configuration>>,
    supplemental: Arc<ide::RootSupplementalListing>,
}

impl ListingRoot {
    fn config_name(&self) -> &str {
        self.header.as_deref().map_or("Configuration", Configuration::name)
    }

    fn declared_child_objects(&self) -> Option<&BTreeMap<String, Vec<String>>> {
        self.header.as_deref().map(Configuration::declared_child_objects)
    }
}

struct PreparedListingRoots {
    base: Option<ListingRoot>,
    extensions: Vec<ListingRoot>,
}

fn checkpoint(db: &ide::RootDatabaseImpl) {
    salsa::Database::unwind_if_revision_cancelled(db);
}

fn try_listing_roots(
    db: &ide::RootDatabaseImpl,
    workspace_roots: Option<&bsl_search::WorkspaceRoots>,
) -> Option<PreparedListingRoots> {
    if !db.workspace_load_complete() {
        return None;
    }
    let paths = db.designer_config_paths();
    if paths.is_empty() {
        return None;
    }
    let snapshot = db.workspace_configs_snapshot();
    let effective_ids = disk_probe::effective_root_ids(&snapshot, workspace_roots);

    let mut base = None;
    let mut extensions = Vec::new();
    for (label, path) in paths {
        let listing = db.metadata_listing(&path.to_string_lossy())?;
        let supplemental = db.root_supplemental_listing(&path);
        let header =
            supplemental.header_file.and_then(|id| db.parse_configuration_header_by_file(id));
        match label {
            None => {
                base =
                    Some(ListingRoot { path, display_name: None, listing, header, supplemental });
            }
            Some(name) => {
                let display = snapshot
                    .paths
                    .iter()
                    .position(|(_, sp)| sp == &path)
                    .map(|idx| effective_ids[idx].clone())
                    .unwrap_or(name);
                extensions.push(ListingRoot {
                    path,
                    display_name: Some(display),
                    listing,
                    header,
                    supplemental,
                });
            }
        }
    }
    Some(PreparedListingRoots { base, extensions })
}

fn extra_child_names_from_listing(
    db: &ide::RootDatabaseImpl,
    root: &ListingRoot,
    canonical_kind: &str,
) -> Vec<String> {
    if canonical_kind != "ЖурналДокументов" {
        let Some(declared) = root.declared_child_objects().and_then(|map| map.get(canonical_kind))
        else {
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
    for entry in root.listing.document_journals(db).iter() {
        checkpoint(db);
        if seen.insert(stdx::case::fold_lower_per_char(entry.name.as_str())) {
            names.push(entry.name.clone());
        }
    }
    if let Some(declared) = root.declared_child_objects().and_then(|map| map.get(canonical_kind)) {
        for name in declared {
            checkpoint(db);
            if seen.insert(stdx::case::fold_lower_per_char(name.as_str())) {
                names.push(name.clone());
            }
        }
    }
    names
}

fn count_readable<T>(
    db: &ide::RootDatabaseImpl,
    items: &[T],
    main_of: impl Fn(&T) -> vfs::FileId,
) -> usize {
    let mut count = 0usize;
    for item in items {
        checkpoint(db);
        if !db.file_is_unread(main_of(item)) {
            count += 1;
        }
    }
    count
}

fn listing_category_counts(
    db: &ide::RootDatabaseImpl,
    root: &ListingRoot,
) -> BTreeMap<String, usize> {
    let mut categories: BTreeMap<String, usize> = BTreeMap::new();

    for entry in root.listing.entries(db).iter() {
        checkpoint(db);
        if db.file_is_unread(entry.main) {
            continue;
        }
        *categories.entry(entry.kind.russian_name().to_owned()).or_default() += 1;
    }
    let eds_count = count_readable(db, &root.supplemental.external_data_sources, |e| e.main);
    if eds_count > 0 {
        *categories.entry(MdoType::ExternalDataSource.russian_name().to_owned()).or_default() +=
            eds_count;
    }

    for (name, count) in [
        ("ОбщийМодуль", count_readable(db, root.listing.common_modules(db), |e| e.main)),
        ("ПодпискаНаСобытие", count_readable(db, root.listing.event_subscriptions(db), |e| e.main)),
        ("ОпределяемыйТип", count_readable(db, root.listing.defined_types(db), |e| e.main)),
        ("РегламентноеЗадание", count_readable(db, root.listing.scheduled_jobs(db), |e| e.main)),
        ("Подсистема", count_readable(db, root.listing.subsystems(db), |e| e.main)),
        ("Роль", count_readable(db, root.listing.roles(db), |e| e.main)),
        ("HTTPСервис", count_readable(db, root.listing.http_services(db), |e| e.main)),
        ("WebСервис", count_readable(db, root.listing.web_services(db), |e| e.main)),
        ("СервисИнтеграции", count_readable(db, root.listing.integration_services(db), |e| e.main)),
    ] {
        if count > 0 {
            checkpoint(db);
            categories.insert(name.to_owned(), count);
        }
    }

    for kind in ReadObjectKind::ALL {
        let count = root
            .supplemental
            .read_objects
            .iter()
            .filter(|o| o.kind == kind && !db.file_is_unread(o.main))
            .count();
        if count > 0 {
            checkpoint(db);
            categories.insert(kind.russian_name().to_owned(), count);
        }
    }

    let journals = extra_child_names_from_listing(db, root, "ЖурналДокументов");
    if !journals.is_empty() {
        categories.insert("ЖурналДокументов".to_owned(), journals.len());
    }
    if let Some(declared) = root.declared_child_objects() {
        for (kind, names) in declared {
            if kind == "ЖурналДокументов" || categories.contains_key(kind) || names.is_empty()
            {
                continue;
            }
            for _ in names {
                checkpoint(db);
            }
            categories.insert(kind.clone(), names.len());
        }
    }

    categories
}

pub(crate) fn info_from_db(
    db: &ide::RootDatabaseImpl,
    workspace_roots: Option<&bsl_search::WorkspaceRoots>,
) -> Result<CallToolResult, McpError> {
    let Some(roots) = try_listing_roots(db, workspace_roots) else {
        let (base, extensions) = configs_arcs_from_db_with_roots(db, workspace_roots);
        let ext_refs: Vec<(&str, &Configuration)> =
            extensions.iter().map(|(name, cfg)| (name.as_str(), cfg.as_ref())).collect();
        return get_configuration_info_refs(&base, &ext_refs);
    };

    let header = roots.base.as_ref().and_then(|r| r.header.as_deref());
    let (
        categories,
        common_modules,
        metadata_objects,
        registers,
        event_subscriptions,
        defined_types,
        scheduled_jobs,
        roles,
        subsystems,
        read_object_counts,
        http_services,
        web_services,
        integration_services,
    ) = match &roots.base {
        Some(base) => {
            let categories = listing_category_counts(db, base);
            let mut mdo_count =
                count_readable(db, &base.supplemental.external_data_sources, |e| e.main);
            let mut reg_count = 0usize;
            for entry in base.listing.entries(db).iter() {
                if db.file_is_unread(entry.main) {
                    continue;
                }
                if entry.kind.is_register() {
                    reg_count += 1;
                } else {
                    mdo_count += 1;
                }
            }
            let ro_counts = ReadObjectKind::ALL.map(|kind| {
                (
                    kind,
                    base.supplemental
                        .read_objects
                        .iter()
                        .filter(|o| o.kind == kind && !db.file_is_unread(o.main))
                        .count(),
                )
            });
            (
                categories,
                count_readable(db, base.listing.common_modules(db), |e| e.main),
                mdo_count,
                reg_count,
                count_readable(db, base.listing.event_subscriptions(db), |e| e.main),
                count_readable(db, base.listing.defined_types(db), |e| e.main),
                count_readable(db, base.listing.scheduled_jobs(db), |e| e.main),
                count_readable(db, base.listing.roles(db), |e| e.main),
                count_readable(db, base.listing.subsystems(db), |e| e.main),
                ro_counts,
                count_readable(db, base.listing.http_services(db), |e| e.main),
                count_readable(db, base.listing.web_services(db), |e| e.main),
                count_readable(db, base.listing.integration_services(db), |e| e.main),
            )
        }
        None => (
            BTreeMap::new(),
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            ReadObjectKind::ALL.map(|kind| (kind, 0)),
            0,
            0,
            0,
        ),
    };

    let ext_views = roots
        .extensions
        .iter()
        .map(|ext| ExtensionInfoView {
            name: ext.display_name.as_deref().unwrap_or(""),
            version: ext.header.as_deref().and_then(Configuration::version),
            total_objects: listing_category_counts(db, ext).values().sum(),
        })
        .collect();

    Ok(render_configuration_info(ConfigurationInfoView {
        name: header.map_or("Configuration", Configuration::name),
        // Deterministic nil UUID when Configuration.xml is absent or unreadable instead of
        // synthesizing a fresh random UUID on every call.
        uuid: header.map_or_else(
            || "00000000-0000-0000-0000-000000000000".to_owned(),
            |cfg| cfg.uuid().to_string(),
        ),
        version: header.and_then(Configuration::version),
        vendor: header.and_then(Configuration::vendor),
        script_variant: header.and_then(Configuration::script_variant),
        compatibility_mode: header.and_then(Configuration::compatibility_mode),
        modality_use_mode: header.and_then(Configuration::modality_use_mode),
        categories,
        common_modules,
        metadata_objects,
        registers,
        event_subscriptions,
        defined_types,
        scheduled_jobs,
        roles,
        subsystems,
        read_object_counts,
        http_services,
        web_services,
        integration_services,
        extensions: ext_views,
    }))
}

pub(crate) fn tree_from_db(
    db: &ide::RootDatabaseImpl,
    workspace_roots: Option<&bsl_search::WorkspaceRoots>,
    filter: Option<String>,
    max_output_tokens: usize,
) -> Result<CallToolResult, McpError> {
    let Some(roots) = try_listing_roots(db, workspace_roots) else {
        let (base, extensions) = configs_arcs_from_db_with_roots(db, workspace_roots);
        let ext_refs: Vec<(&str, &Configuration)> =
            extensions.iter().map(|(name, cfg)| (name.as_str(), cfg.as_ref())).collect();
        return get_metadata_tree_refs(db, &base, &ext_refs, filter, max_output_tokens);
    };

    let Some(ref raw_filter) = filter else {
        let base_name = roots.base.as_ref().map_or("Configuration", ListingRoot::config_name);
        let base_categories =
            roots.base.as_ref().map(|base| listing_category_counts(db, base)).unwrap_or_default();
        let ext_categories = roots
            .extensions
            .iter()
            .map(|ext| {
                (ext.display_name.as_deref().unwrap_or(""), listing_category_counts(db, ext))
            })
            .collect();
        return Ok(render_summary_tree_response(
            base_name,
            base_categories,
            ext_categories,
            max_output_tokens,
        ));
    };

    let ordered: Vec<&ListingRoot> = roots.base.iter().chain(roots.extensions.iter()).collect();
    assemble_filtered_tree_response(
        raw_filter,
        &ordered,
        !roots.extensions.is_empty(),
        max_output_tokens,
        |root| {
            let label = root.display_name.as_deref();
            let heading = label.map_or_else(
                || format!("Базовая конфигурация {}", root.config_name()),
                |name| format!("Расширение {name}"),
            );
            (label, heading)
        },
        |root, label| format_filtered_tree_from_listing(db, root, raw_filter, label),
        |root, label| format_substring_matches_from_listing(db, root, raw_filter, label),
        |root| listing_category_counts(db, root).into_keys().collect(),
    )
}

fn belonging_for(
    db: &ide::RootDatabaseImpl,
    extension: bool,
    main: vfs::FileId,
    expected_tag: &str,
) -> ObjectBelonging {
    if extension {
        db.parse_object_belonging_by_file(main, expected_tag).unwrap_or(ObjectBelonging::Unknown)
    } else {
        ObjectBelonging::Own
    }
}

fn format_simple_category(
    db: &ide::RootDatabaseImpl,
    heading: &str,
    item_kind: &str,
    names: Vec<&str>,
    scope: Option<&str>,
    escape: bool,
) -> Option<(String, Vec<Value>)> {
    if names.is_empty() {
        return None;
    }
    let extension = scope.is_some();
    let unknown_mark = belonging_mark(extension, ObjectBelonging::Unknown);
    let unknown_belonging = extension.then_some(ObjectBelonging::Unknown);
    let mut out = String::new();
    let mut items = Vec::with_capacity(names.len());
    if !heading.is_empty() {
        let _ = writeln!(out, "# {heading} ({})\n", names.len());
    }
    for name in checkpointed(db, names) {
        if escape {
            let _ = writeln!(out, "- {}{unknown_mark}", escape_markdown(name));
        } else {
            let _ = writeln!(out, "- {name}{unknown_mark}");
        }
        items.push(tree_item_json(item_kind, name, scope, unknown_belonging));
    }
    Some((out, items))
}

fn format_filtered_tree_from_listing(
    db: &ide::RootDatabaseImpl,
    root: &ListingRoot,
    raw_category: &str,
    scope: Option<&str>,
) -> Option<(String, Vec<Value>)> {
    let extension = scope.is_some();
    let category = normalize_filter_category(raw_category);
    let category = category.as_str();
    let mut out = String::new();
    let mut items = Vec::new();
    let mut found = false;

    // shortcut: displays enrolled listing stem/folder names rather than parsing every MDO XML
    // `<Name>` on cold requests; upgrade if stem-vs-`<Name>` divergence becomes common in exports.
    if let Some(mdo_type) = parse_category_mdo_type(category) {
        match mdo_type {
            MdoType::ExternalDataSource => {
                let names: Vec<&str> = root
                    .supplemental
                    .external_data_sources
                    .iter()
                    .filter(|e| !db.file_is_unread(e.main))
                    .map(|e| e.name.as_str())
                    .collect();
                if let Some(res) = format_simple_category(
                    db,
                    mdo_type.russian_name(),
                    mdo_type.russian_name(),
                    names,
                    scope,
                    false,
                ) {
                    return Some(res);
                }
            }
            MdoType::CommonModule => {
                let entries: Vec<_> = checkpointed(db, root.listing.common_modules(db).iter())
                    .filter(|e| !db.file_is_unread(e.main))
                    .collect();
                if !entries.is_empty() {
                    found = true;
                    let _ = writeln!(out, "# ОбщиеМодули ({})\n", entries.len());
                    for entry in checkpointed(db, entries) {
                        let belonging = belonging_for(
                            db,
                            extension,
                            entry.main,
                            MdoType::CommonModule.english_name(),
                        );
                        let flags = db
                            .parse_object_belonging_by_file(
                                entry.main,
                                MdoType::CommonModule.english_name(),
                            )
                            .and_then(|_| db.parse_common_module_by_file(entry.main))
                            .as_deref()
                            .map(format_common_module_flags)
                            .unwrap_or_default();
                        let mark = belonging_mark(extension, belonging);
                        let _ = writeln!(out, "- {} {flags}{mark}", entry.name);
                        items.push(tree_item_json(
                            "ОбщийМодуль",
                            &entry.name,
                            scope,
                            extension.then_some(belonging),
                        ));
                    }
                }
            }
            MdoType::Subsystem => {
                for entry in checkpointed(db, root.listing.subsystems(db).iter()) {
                    if db.file_is_unread(entry.main) {
                        continue;
                    }
                    found = true;
                    let parsed = db.parse_subsystem_by_file(entry.main);
                    let address = parsed
                        .as_deref()
                        .and_then(|s| s.qualified_name.as_deref())
                        .map(str::to_owned)
                        .or_else(|| db.subsystem_address_for_file(&root.path, entry.main))
                        .or_else(|| parsed.as_deref().map(|s| s.name().to_owned()))
                        .unwrap_or_else(|| entry.name.clone());
                    let belonging =
                        parsed.as_deref().map_or(ObjectBelonging::Unknown, |s| s.object_belonging);
                    let uuid = parsed.as_deref().and_then(|s| s.uuid);
                    let extended = parsed.as_deref().and_then(|s| s.extended_configuration_object);
                    let _ = writeln!(out, "- {}", escape_markdown(&address));
                    let _ = writeln!(
                        out,
                        "  ObjectBelonging={belonging:?}; UUID={}; ExtendedConfigurationObject={}",
                        uuid.map(|id| id.to_string()).as_deref().unwrap_or("unknown"),
                        extended.map(|id| id.to_string()).as_deref().unwrap_or("unknown")
                    );
                    items.push(tree_item_json(
                        "Подсистема",
                        &address,
                        scope,
                        extension.then_some(belonging),
                    ));
                }
            }
            MdoType::EventSubscription => {
                let names: Vec<&str> =
                    checkpointed(db, root.listing.event_subscriptions(db).iter())
                        .filter(|e| !db.file_is_unread(e.main))
                        .map(|e| e.name.as_str())
                        .collect();
                if let Some(res) = format_simple_category(
                    db,
                    "ПодпискиНаСобытия",
                    "ПодпискаНаСобытие",
                    names,
                    scope,
                    false,
                ) {
                    return Some(res);
                }
            }
            MdoType::ScheduledJob => {
                let names: Vec<&str> = checkpointed(db, root.listing.scheduled_jobs(db).iter())
                    .filter(|e| !db.file_is_unread(e.main))
                    .map(|e| e.name.as_str())
                    .collect();
                if let Some(res) =
                    format_simple_category(db, "", "РегламентноеЗадание", names, scope, true)
                {
                    return Some(res);
                }
            }
            MdoType::Role => {
                let names: Vec<&str> = checkpointed(db, root.listing.roles(db).iter())
                    .filter(|e| !db.file_is_unread(e.main))
                    .map(|e| e.name.as_str())
                    .collect();
                if let Some(res) = format_simple_category(db, "Роли", "Роль", names, scope, false)
                {
                    return Some(res);
                }
            }
            _ => {
                let matched: Vec<_> = checkpointed(db, root.listing.entries(db).iter())
                    .filter(|e| e.kind == mdo_type && !db.file_is_unread(e.main))
                    .collect();
                if !matched.is_empty() {
                    found = true;
                    let kind = mdo_type.russian_name();
                    let _ = writeln!(out, "# {kind} ({})\n", matched.len());
                    for entry in checkpointed(db, matched) {
                        let belonging =
                            belonging_for(db, extension, entry.main, entry.kind.english_name());
                        let mark = belonging_mark(extension, belonging);
                        let _ = writeln!(out, "- {}{mark}", entry.name);
                        items.push(tree_item_json(
                            kind,
                            &entry.name,
                            scope,
                            extension.then_some(belonging),
                        ));
                    }
                }
            }
        }
    }

    if !found {
        if let Some(kind) = parse_service_kind(category) {
            let (heading, item_kind, names): (&str, &str, Vec<&str>) = match kind {
                ServiceKind::Http => (
                    "HTTPСервисы",
                    "HTTPСервис",
                    root.listing
                        .http_services(db)
                        .iter()
                        .filter(|e| !db.file_is_unread(e.main))
                        .map(|e| e.name.as_str())
                        .collect(),
                ),
                ServiceKind::Web => (
                    "WebСервисы",
                    "WebСервис",
                    root.listing
                        .web_services(db)
                        .iter()
                        .filter(|e| !db.file_is_unread(e.main))
                        .map(|e| e.name.as_str())
                        .collect(),
                ),
                ServiceKind::Integration => (
                    "СервисыИнтеграции",
                    "СервисИнтеграции",
                    root.listing
                        .integration_services(db)
                        .iter()
                        .filter(|e| !db.file_is_unread(e.main))
                        .map(|e| e.name.as_str())
                        .collect(),
                ),
            };
            if let Some(res) = format_simple_category(db, heading, item_kind, names, scope, false) {
                return Some(res);
            }
        }
    }

    if !found {
        if let Some(kind) = ReadObjectKind::parse(category) {
            let detailed =
                matches!(kind, ReadObjectKind::CommonCommand | ReadObjectKind::CommonPicture);
            for entry in checkpointed(db, root.supplemental.read_objects.iter())
                .filter(|entry| entry.kind == kind && !db.file_is_unread(entry.main))
            {
                found = true;
                if detailed {
                    let parsed = db.parse_read_object_by_file(kind, entry.main);
                    let belonging =
                        parsed.as_deref().map_or(ObjectBelonging::Unknown, |o| o.object_belonging);
                    let uuid = parsed.as_deref().map(|o| o.uuid.to_string());
                    let extended = parsed
                        .as_deref()
                        .and_then(|o| o.extended_configuration_object)
                        .map(|id| id.to_string());
                    let _ =
                        writeln!(out, "- {}.{}", kind.russian_name(), escape_markdown(&entry.name));
                    let _ = writeln!(
                        out,
                        "  ObjectBelonging={belonging:?}; UUID={}; ExtendedConfigurationObject={}",
                        uuid.as_deref().unwrap_or("unknown"),
                        extended.as_deref().unwrap_or("unknown")
                    );
                    items.push(tree_item_json(
                        kind.russian_name(),
                        &entry.name,
                        scope,
                        extension.then_some(belonging),
                    ));
                } else {
                    let belonging = belonging_for(db, extension, entry.main, kind.english_name());
                    let mark = belonging_mark(extension, belonging);
                    let _ = writeln!(
                        out,
                        "- {}.{}{mark}",
                        kind.russian_name(),
                        escape_markdown(&entry.name)
                    );
                    items.push(tree_item_json(
                        kind.russian_name(),
                        &entry.name,
                        scope,
                        extension.then_some(belonging),
                    ));
                }
            }
        }
    }

    if !found && is_defined_type(category) {
        let names: Vec<&str> = checkpointed(db, root.listing.defined_types(db).iter())
            .filter(|e| !db.file_is_unread(e.main))
            .map(|e| e.name.as_str())
            .collect();
        if let Some(res) =
            format_simple_category(db, "ОпределяемыеТипы", "ОпределяемыйТип", names, scope, false)
        {
            return Some(res);
        }
    }

    if !found {
        if let Some(canonical_kind) = bsl_metadata::xml_parser::extra_child_kind_alias(category) {
            let owned = extra_child_names_from_listing(db, root, canonical_kind);
            let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
            if let Some(res) =
                format_simple_category(db, canonical_kind, canonical_kind, refs, scope, true)
            {
                return Some(res);
            }
        }
    }

    found.then_some((out, items))
}

fn format_substring_matches_from_listing(
    db: &ide::RootDatabaseImpl,
    root: &ListingRoot,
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

    for entry in checkpointed(db, root.listing.entries(db).iter()) {
        if db.file_is_unread(entry.main) || !matches(&entry.name) {
            continue;
        }
        let kind = entry.kind.russian_name().to_owned();
        let belonging = belonging_for(db, extension, entry.main, entry.kind.english_name());
        let mark = belonging_mark(extension, belonging);
        let item = tree_item_json(&kind, &entry.name, scope, extension.then_some(belonging));
        grouped.entry(kind).or_default().push((format!("- {}{mark}", entry.name), item));
    }

    for entry in checkpointed(db, &root.supplemental.external_data_sources) {
        if db.file_is_unread(entry.main) || !matches(&entry.name) {
            continue;
        }
        let kind = MdoType::ExternalDataSource.russian_name().to_owned();
        let item = tree_item_json(&kind, &entry.name, scope, unknown_belonging);
        grouped.entry(kind).or_default().push((format!("- {}{unknown}", entry.name), item));
    }

    for m in checkpointed(db, root.listing.common_modules(db).iter()) {
        if db.file_is_unread(m.main) || !matches(&m.name) {
            continue;
        }
        let belonging = belonging_for(db, extension, m.main, MdoType::CommonModule.english_name());
        let mark = belonging_mark(extension, belonging);
        let item = tree_item_json("ОбщийМодуль", &m.name, scope, extension.then_some(belonging));
        grouped
            .entry("ОбщийМодуль".to_owned())
            .or_default()
            .push((format!("- {}{mark}", m.name), item));
    }

    for (kind, entries, escape) in [
        (
            "ПодпискаНаСобытие",
            root.listing
                .event_subscriptions(db)
                .iter()
                .filter(|e| !db.file_is_unread(e.main))
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            false,
        ),
        (
            "ОпределяемыйТип",
            root.listing
                .defined_types(db)
                .iter()
                .filter(|e| !db.file_is_unread(e.main))
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            false,
        ),
        (
            "РегламентноеЗадание",
            root.listing
                .scheduled_jobs(db)
                .iter()
                .filter(|e| !db.file_is_unread(e.main))
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            true,
        ),
        (
            "Роль",
            root.listing
                .roles(db)
                .iter()
                .filter(|e| !db.file_is_unread(e.main))
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            false,
        ),
        (
            "HTTPСервис",
            root.listing
                .http_services(db)
                .iter()
                .filter(|e| !db.file_is_unread(e.main))
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            false,
        ),
        (
            "WebСервис",
            root.listing
                .web_services(db)
                .iter()
                .filter(|e| !db.file_is_unread(e.main))
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            false,
        ),
        (
            "СервисИнтеграции",
            root.listing
                .integration_services(db)
                .iter()
                .filter(|e| !db.file_is_unread(e.main))
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            false,
        ),
    ] {
        for name in checkpointed(db, entries) {
            if !matches(name) {
                continue;
            }
            let line = if escape {
                format!("- {}{unknown}", escape_markdown(name))
            } else {
                format!("- {name}{unknown}")
            };
            let item = tree_item_json(kind, name, scope, unknown_belonging);
            grouped.entry(kind.to_owned()).or_default().push((line, item));
        }
    }

    for s in checkpointed(db, root.listing.subsystems(db).iter()) {
        if db.file_is_unread(s.main) {
            continue;
        }
        let address =
            db.subsystem_address_for_file(&root.path, s.main).unwrap_or_else(|| s.name.clone());
        if !matches(&address) {
            continue;
        }
        let belonging = belonging_for(db, extension, s.main, MdoType::Subsystem.english_name());
        let mark = belonging_mark(extension, belonging);
        let item = tree_item_json("Подсистема", &address, scope, extension.then_some(belonging));
        grouped
            .entry("Подсистема".to_owned())
            .or_default()
            .push((format!("- {}{mark}", escape_markdown(&address)), item));
    }

    for o in checkpointed(db, root.supplemental.read_objects.iter()) {
        if db.file_is_unread(o.main) || !matches(&o.name) {
            continue;
        }
        let kind = o.kind.russian_name().to_owned();
        let belonging = belonging_for(db, extension, o.main, o.kind.english_name());
        let mark = belonging_mark(extension, belonging);
        let item = tree_item_json(&kind, &o.name, scope, extension.then_some(belonging));
        grouped
            .entry(kind.clone())
            .or_default()
            .push((format!("- {}.{}{mark}", kind, escape_markdown(&o.name)), item));
    }

    let mut extra_kinds: Vec<String> =
        root.declared_child_objects().map(|m| m.keys().cloned().collect()).unwrap_or_default();
    if !extra_kinds.iter().any(|k| k == "ЖурналДокументов") {
        extra_kinds.push("ЖурналДокументов".to_owned());
    }
    for kind in extra_kinds {
        let mut seen: HashSet<String> = HashSet::new();
        for name in extra_child_names_from_listing(db, root, &kind) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::metadata::{configs_from_db, get_configuration_info, get_metadata_tree};
    use base_db::METADATA_SOURCE_ROOT;

    struct TestVfs(std::cell::RefCell<vfs::Vfs>);
    impl ide_host_core::VfsWrite for TestVfs {
        fn with_write<R>(&self, f: impl FnOnce(&mut vfs::Vfs) -> R) -> R {
            f(&mut self.0.borrow_mut())
        }
    }

    fn xml(kind: &str, name: &str, id: u32, props: &str, children: &str) -> String {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <MetaDataObject xmlns=\"http://v8.1c.ru/8.3/MDClasses\" version=\"2.10\">\
             <{kind} uuid=\"00000000-0000-0000-0000-{id:012}\">\
             <Properties><Name>{name}</Name>{props}</Properties>\
             <ChildObjects>{children}</ChildObjects>\
             </{kind}></MetaDataObject>"
        )
    }

    fn text(result: &CallToolResult) -> &str {
        result.content[0].as_text().expect("text content").text.as_str()
    }

    fn build_workspace() -> (ide::RootDatabaseImpl, tempfile::TempDir) {
        let dir = stdx::test_temp::tempdir().unwrap();
        let files: &[(&str, &str, String)] = &[
            (
                "base",
                "Configuration.xml",
                xml(
                    "Configuration",
                    "ТестКонф",
                    1,
                    "<Version>1.2.3</Version><Vendor>Test</Vendor>\
                     <ScriptVariant>Russian</ScriptVariant>\
                     <CompatibilityMode>Version8_3_24</CompatibilityMode>\
                     <ModalityUseMode>DontUse</ModalityUseMode>",
                    "<CommonForm>ОбщаяФормаДиалог</CommonForm>\
                     <DocumentJournal>ЖурналОпераций</DocumentJournal>\
                     <SessionParameter>ТекущийПользователь</SessionParameter>",
                ),
            ),
            (
                "ext",
                "Configuration.xml",
                xml(
                    "Configuration",
                    "ТестРасш",
                    2,
                    "<Version>0.5</Version><ConfigurationExtensionPurpose>Customization</ConfigurationExtensionPurpose>",
                    "<CommonForm>РасшФорма</CommonForm>",
                ),
            ),
            ("base", "Catalogs/Номенклатура.xml", xml("Catalog", "Номенклатура", 10, "", "")),
            (
                "ext",
                "Catalogs/Номенклатура.xml",
                xml(
                    "Catalog",
                    "Номенклатура",
                    11,
                    "<ObjectBelonging>Adopted</ObjectBelonging>\
                     <ExtendedConfigurationObject>00000000-0000-0000-0000-000000000010</ExtendedConfigurationObject>",
                    "",
                ),
            ),
            ("ext", "Catalogs/РасшСправочник.xml", xml("Catalog", "РасшСправочник", 12, "", "")),
            (
                "base",
                "InformationRegisters/ЦеныНоменклатуры.xml",
                xml("InformationRegister", "ЦеныНоменклатуры", 20, "", ""),
            ),
            (
                "base",
                "CommonModules/ОбщийСервер.xml",
                xml(
                    "CommonModule",
                    "ОбщийСервер",
                    30,
                    "<Global>false</Global><ClientManagedApplication>false</ClientManagedApplication>\
                     <Server>true</Server><ExternalConnection>false</ExternalConnection>\
                     <ClientOrdinaryApplication>false</ClientOrdinaryApplication>\
                     <ServerCall>true</ServerCall><Privileged>false</Privileged>\
                     <ReturnValuesReuse>DontUse</ReturnValuesReuse>",
                    "",
                ),
            ),
            (
                "base",
                "Subsystems/Торговля.xml",
                xml(
                    "Subsystem",
                    "Торговля",
                    40,
                    "<IncludeInCommandInterface>true</IncludeInCommandInterface>",
                    "",
                ),
            ),
            (
                "base",
                "Subsystems/Торговля/Subsystems/Цены.xml",
                xml(
                    "Subsystem",
                    "Цены",
                    41,
                    "<IncludeInCommandInterface>true</IncludeInCommandInterface>",
                    "",
                ),
            ),
            (
                "ext",
                "Subsystems/Торговля.xml",
                xml(
                    "Subsystem",
                    "Торговля",
                    42,
                    "<ObjectBelonging>Adopted</ObjectBelonging>\
                     <ExtendedConfigurationObject>00000000-0000-0000-0000-000000000040</ExtendedConfigurationObject>",
                    "",
                ),
            ),
            ("base", "Roles/БазовыеПрава.xml", xml("Role", "БазовыеПрава", 50, "", "")),
            (
                "base",
                "DefinedTypes/ДенежнаяСумма.xml",
                xml("DefinedType", "ДенежнаяСумма", 60, "<Type><Type>boolean</Type></Type>", ""),
            ),
            (
                "base",
                "EventSubscriptions/ПередЗаписьюНоменклатуры.xml",
                xml("EventSubscription", "ПередЗаписьюНоменклатуры", 70, "", ""),
            ),
            (
                "base",
                "ScheduledJobs/ОбновлениеЦен.xml",
                xml("ScheduledJob", "ОбновлениеЦен", 80, "", ""),
            ),
            (
                "base",
                "HTTPServices/API.xml",
                xml("HTTPService", "API", 90, "<RootURL>api</RootURL>", ""),
            ),
            ("base", "HTTPServices/API/Ext/Module.bsl", "// api".to_owned()),
            (
                "base",
                "CommonCommands/ОткрытьСправочник.xml",
                xml("CommonCommand", "ОткрытьСправочник", 100, "", ""),
            ),
            (
                "base",
                "FunctionalOptions/ИспользоватьЦены.xml",
                xml("FunctionalOption", "ИспользоватьЦены", 110, "", ""),
            ),
            (
                "base",
                "ExternalDataSources/ВнешнийИсточник.xml",
                xml("ExternalDataSource", "ВнешнийИсточник", 120, "", ""),
            ),
            (
                "base",
                "ExternalDataSources/ВнешнийИсточник/Tables/Таблица1.xml",
                xml("Table", "Таблица1", 121, "", ""),
            ),
        ];

        for (root, rel, body) in files {
            let path = dir.path().join(root).join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }

        let mut db = ide::RootDatabaseImpl::new();
        db.set_all_config_paths(
            vec![
                (None, dir.path().join("base")),
                (Some("Расш".to_owned()), dir.path().join("ext")),
            ],
            None,
        );
        let vfs = TestVfs(std::cell::RefCell::new(vfs::Vfs::default()));
        ide_host_core::bootstrap_metadata_substrate(&mut db, &vfs);
        let source = db.source_root_input(METADATA_SOURCE_ROOT).root(&db);
        let all_files: Vec<_> = source
            .iter()
            .map(|id| (id, source.file_set().path_for_file(&id).unwrap().as_path().to_path_buf()))
            .collect();
        for (id, path) in all_files {
            db.set_file_text(id, &std::fs::read_to_string(path).unwrap());
        }
        (db, dir)
    }

    #[test]
    fn listing_tree_and_info_match_whole_configuration_output() {
        let (db, _dir) = build_workspace();
        let (base_cfg, ext_cfgs) = configs_from_db(&db);

        let info_fast = info_from_db(&db, None).unwrap();
        let info_ref = get_configuration_info(&base_cfg, &ext_cfgs).unwrap();
        assert_eq!(text(&info_fast), text(&info_ref));
        assert_eq!(info_fast.structured_content, info_ref.structured_content);

        let summary_fast = tree_from_db(&db, None, None, 6000).unwrap();
        let summary_ref = get_metadata_tree(&db, &base_cfg, &ext_cfgs, None, 6000).unwrap();
        assert_eq!(text(&summary_fast), text(&summary_ref));
        assert_eq!(summary_fast.structured_content, summary_ref.structured_content);

        for filter in [
            "Справочник",
            "РегистрСведений",
            "ОбщийМодуль",
            "Подсистема",
            "Роль",
            "ОпределяемыйТип",
            "ПодпискаНаСобытие",
            "РегламентноеЗадание",
            "HTTPСервис",
            "ОбщаяКоманда",
            "ФункциональнаяОпция",
            "ВнешнийИсточникДанных",
            "ЖурналДокументов",
            "ОбщаяФорма",
            "Номенклатур",
            "Цены",
            "Расш",
        ] {
            let fast = tree_from_db(&db, None, Some(filter.into()), 6000).unwrap();
            let reference =
                get_metadata_tree(&db, &base_cfg, &ext_cfgs, Some(filter.into()), 6000).unwrap();
            let mut fast_lines: Vec<&str> = text(&fast).lines().collect();
            let mut ref_lines: Vec<&str> = text(&reference).lines().collect();
            fast_lines.sort();
            ref_lines.sort();
            assert_eq!(fast_lines, ref_lines, "text mismatch for filter={filter}");
            let mut fast_sc = fast.structured_content.clone().unwrap();
            let mut ref_sc = reference.structured_content.clone().unwrap();
            for sc in [&mut fast_sc, &mut ref_sc] {
                if let Some(items) = sc.get_mut("items").and_then(Value::as_array_mut) {
                    items.sort_by_key(|v| v.to_string());
                }
            }
            assert_eq!(fast_sc, ref_sc, "structuredContent mismatch for filter={filter}");
        }

        let err_fast = tree_from_db(&db, None, Some("НетТакогоОбъекта".into()), 6000).unwrap_err();
        let err_ref =
            get_metadata_tree(&db, &base_cfg, &ext_cfgs, Some("НетТакогоОбъекта".into()), 6000)
                .unwrap_err();
        assert_eq!(err_fast.message, err_ref.message);
    }

    #[test]
    fn listing_tree_and_info_do_not_reload_from_disk_or_parse_base_mdos() {
        let (mut db, dir) = build_workspace();
        let base_root = dir.path().join("base");
        let listing = db.metadata_listing(&base_root.to_string_lossy()).unwrap();
        let catalog_entry = listing
            .entries(&db)
            .iter()
            .find(|e| e.kind == MdoType::Catalog && e.name == "Номенклатура")
            .unwrap()
            .clone();

        db.set_file_text(catalog_entry.main, "<not valid xml");
        std::fs::remove_dir_all(dir.path()).unwrap();

        let info = info_from_db(&db, None).unwrap();
        assert!(text(&info).contains("# Конфигурация: ТестКонф"));
        assert!(text(&info).contains("- Объекты метаданных: 2"));

        let summary = tree_from_db(&db, None, None, 6000).unwrap();
        assert!(text(&summary).contains("| Справочник | 1 |"));

        let catalogs = tree_from_db(&db, None, Some("Справочник".into()), 6000).unwrap();
        assert!(text(&catalogs).contains("- Номенклатура"));
        assert!(text(&catalogs).contains("- Номенклатура [ObjectBelonging=Adopted]"));
        assert!(text(&catalogs).contains("- РасшСправочник"));

        let substr = tree_from_db(&db, None, Some("Номенклатур".into()), 6000).unwrap();
        assert!(text(&substr).contains("- Номенклатура"));
        assert!(text(&substr).contains("- ЦеныНоменклатуры"));
        assert!(text(&substr).contains("- ПередЗаписьюНоменклатуры"));
    }

    #[test]
    fn broken_xml_stays_consistent_across_summary_category_and_substring() {
        let (mut db, dir) = build_workspace();
        let base_root = dir.path().join("base");
        let listing = db.metadata_listing(&base_root.to_string_lossy()).unwrap();
        let cm_id = listing.common_modules(&db)[0].main;
        let cmd_id = db.root_supplemental_listing(&base_root).read_objects[0].main;

        db.set_file_text(cm_id, "<broken");
        db.set_file_text(cmd_id, "<broken");

        let summary = tree_from_db(&db, None, None, 6000).unwrap();
        assert_eq!(summary.structured_content.unwrap()["categories"]["ОбщийМодуль"], 1);

        let cm_cat = tree_from_db(&db, None, Some("ОбщийМодуль".into()), 6000).unwrap();
        assert!(text(&cm_cat).contains("- ОбщийСервер"));
        let cm_sub = tree_from_db(&db, None, Some("ОбщийСервер".into()), 6000).unwrap();
        assert!(text(&cm_sub).contains("- ОбщийСервер"));

        let cmd_cat = tree_from_db(&db, None, Some("ОбщаяКоманда".into()), 6000).unwrap();
        assert!(text(&cmd_cat).contains("ОткрытьСправочник"));
        assert!(text(&cmd_cat).contains("ObjectBelonging=Unknown; UUID=unknown"));
    }

    #[test]
    fn missing_or_broken_configuration_header_produces_stable_uuid() {
        let (mut db, dir) = build_workspace();
        let src = db.source_root_input(METADATA_SOURCE_ROOT).root(&db);
        let header_id = src
            .iter()
            .find(|id| {
                src.file_set().path_for_file(id).unwrap().as_path()
                    == dir.path().join("base/Configuration.xml")
            })
            .unwrap();
        db.set_file_text(header_id, "<broken");

        let a = info_from_db(&db, None).unwrap();
        let b = info_from_db(&db, None).unwrap();
        assert_eq!(text(&a), text(&b));
        assert_eq!(a.structured_content, b.structured_content);
        assert!(text(&a).contains("- UUID: 00000000-0000-0000-0000-000000000000"));
    }

    #[test]
    fn extension_object_belonging_does_not_read_unrelated_common_attributes() {
        let dir = stdx::test_temp::tempdir().unwrap();
        for (rel, body) in [
            ("base/Configuration.xml", xml("Configuration", "Base", 1, "", "")),
            ("ext/Configuration.xml", xml("Configuration", "Ext", 2, "", "")),
            ("ext/Catalogs/РасшСправочник.xml", xml("Catalog", "РасшСправочник", 12, "", "")),
            ("ext/CommonAttributes/Other.xml", xml("CommonAttribute", "Other", 130, "", "")),
        ] {
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        let mut db = ide::RootDatabaseImpl::new();
        db.set_all_config_paths(
            vec![(None, dir.path().join("base")), (Some("Ext".to_owned()), dir.path().join("ext"))],
            None,
        );
        let vfs = TestVfs(std::cell::RefCell::new(vfs::Vfs::default()));
        ide_host_core::bootstrap_metadata_substrate(&mut db, &vfs);
        let source = db.source_root_input(METADATA_SOURCE_ROOT).root(&db);
        let files: Vec<_> = source
            .iter()
            .map(|id| (id, source.file_set().path_for_file(&id).unwrap().as_path().to_path_buf()))
            .collect();
        for (id, path) in files {
            if path.file_name().is_some_and(|n| n == "Other.xml") {
                continue;
            }
            db.set_file_text(id, &std::fs::read_to_string(path).unwrap());
        }
        // Mutating an unpinned CommonAttribute on disk would trigger PendingWrite if the
        // belonging lookup pulled `common_attribute_set`.
        std::fs::write(dir.path().join("ext/CommonAttributes/Other.xml"), "<changed/>").unwrap();

        let res = tree_from_db(&db, None, Some("РасшСправочник".into()), 6000).unwrap();
        assert!(text(&res).contains("- РасшСправочник"));
    }

    #[test]
    fn plural_category_filters_match_whole_configuration_aliases() {
        let (db, _dir) = build_workspace();
        for (filter, expected) in [
            ("Подсистемы", "Торговля.Subsystem.Цены"),
            ("РегламентныеЗадания", "ОбновлениеЦен"),
            ("SUBSYSTEMS", "Торговля.Subsystem.Цены"),
            ("SCHEDULEDJOBS", "ОбновлениеЦен"),
            ("ROLES", "БазовыеПрава"),
            ("EVENTSUBSCRIPTIONS", "ПередЗаписьюНоменклатуры"),
            ("ОбщиеМодули", "ОбщийСервер"),
        ] {
            let res = tree_from_db(&db, None, Some(filter.into()), 6000)
                .unwrap_or_else(|e| panic!("filter {filter} failed: {e:?}"));
            assert!(
                text(&res).contains(expected),
                "filter {filter} missing {expected}:\n{}",
                text(&res)
            );
            assert_eq!(res.structured_content.unwrap()["matched_by"], "category");
        }
    }

    #[test]
    fn nested_subsystem_category_preserves_full_address_under_canonical_vfs_path() {
        let (mut db, dir) = build_workspace();
        let mut snap = (*db.workspace_configs_snapshot()).clone();
        let data = db.metadata_listing_snapshot(&snap.paths[0].1.to_string_lossy()).unwrap();
        let alias = dir.path().join("alias");
        snap.paths[0].1 = alias.clone();
        db.set_workspace_configs_snapshot(snap);
        db.set_metadata_listing_snapshot(&alias.to_string_lossy(), data);

        let res = tree_from_db(&db, None, Some("Подсистема".into()), 6000).unwrap();
        assert!(text(&res).contains("Торговля.Subsystem.Цены"), "{}", text(&res));
    }

    #[test]
    fn substring_search_does_not_inherit_belonging_from_mismatched_xml_kind() {
        let (mut db, dir) = build_workspace();
        let ext_root = dir.path().join("ext").to_string_lossy().into_owned();
        let sub_id = db.metadata_listing(&ext_root).unwrap().subsystems(&db)[0].main;
        db.set_file_text(
            sub_id,
            &xml("Catalog", "Другой", 123, "<ObjectBelonging>Adopted</ObjectBelonging>", ""),
        );

        let res = tree_from_db(&db, None, Some("Торговля".into()), 6000).unwrap();
        assert!(text(&res).contains("Торговля [ObjectBelonging=Unknown]"), "{}", text(&res));
    }

    #[test]
    fn multi_root_edt_tree_runs_zero_vfs_ci_scans() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let edt_header = r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>C</name></mdclass:Configuration>"#;
        for root in ["base", "e1", "e2"] {
            let path = dir.path().join(root).join("Configuration/Configuration.mdo");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, edt_header).unwrap();
        }
        let mut db = ide::RootDatabaseImpl::new_with_salsa_events();
        db.set_all_config_paths(
            vec![
                (None, dir.path().join("base")),
                (Some("E1".into()), dir.path().join("e1")),
                (Some("E2".into()), dir.path().join("e2")),
            ],
            None,
        );
        let vfs = TestVfs(std::cell::RefCell::new(vfs::Vfs::default()));
        ide_host_core::bootstrap_metadata_substrate(&mut db, &vfs);
        let source = db.source_root_input(METADATA_SOURCE_ROOT).root(&db);
        let files: Vec<_> = source
            .iter()
            .map(|id| (id, source.file_set().path_for_file(&id).unwrap().as_path().to_path_buf()))
            .collect();
        for (id, path) in files {
            db.set_file_text(id, &std::fs::read_to_string(path).unwrap());
        }

        db.salsa_events_reset();
        let res = tree_from_db(&db, None, None, 6000).unwrap();
        assert!(text(&res).contains("# C — дерево метаданных"));
        assert_eq!(
            db.salsa_family_churn("resolve_vfs_path_ci_scan_query")
                .map(|(exec, _)| exec)
                .unwrap_or(0),
            0
        );
    }

    #[test]
    fn mismatched_common_module_xml_keeps_unknown_belonging_in_category_and_substring() {
        let dir = stdx::test_temp::tempdir().unwrap();
        for (rel, body) in [
            ("base/Configuration.xml", xml("Configuration", "Base", 1, "", "")),
            ("ext/Configuration.xml", xml("Configuration", "Ext", 2, "", "")),
            (
                "ext/CommonModules/Утилиты.xml",
                xml("Catalog", "Другой", 123, "<ObjectBelonging>Adopted</ObjectBelonging>", ""),
            ),
        ] {
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        let mut db = ide::RootDatabaseImpl::new();
        db.set_all_config_paths(
            vec![(None, dir.path().join("base")), (Some("Ext".into()), dir.path().join("ext"))],
            None,
        );
        let vfs = TestVfs(std::cell::RefCell::new(vfs::Vfs::default()));
        ide_host_core::bootstrap_metadata_substrate(&mut db, &vfs);
        let source = db.source_root_input(METADATA_SOURCE_ROOT).root(&db);
        let files: Vec<_> = source
            .iter()
            .map(|id| (id, source.file_set().path_for_file(&id).unwrap().as_path().to_path_buf()))
            .collect();
        for (id, path) in files {
            db.set_file_text(id, &std::fs::read_to_string(path).unwrap());
        }

        let cat = tree_from_db(&db, None, Some("ОбщийМодуль".into()), 6000).unwrap();
        let sub = tree_from_db(&db, None, Some("Утилиты".into()), 6000).unwrap();
        assert_eq!(cat.structured_content.unwrap()["items"][0]["object_belonging"], "Unknown");
        assert_eq!(sub.structured_content.unwrap()["items"][0]["object_belonging"], "Unknown");
    }

    #[test]
    fn external_data_sources_plural_truncation_omits_object_hint_and_matches_fallback() {
        let (db, dir) = build_workspace();
        let base_cfg = super::super::configs_from_db(&db).0;
        let fallback_regs = super::super::get_metadata_tree(
            &db,
            &base_cfg,
            &[],
            Some("РегистрыСведений".into()),
            6000,
        )
        .unwrap();
        assert!(text(&fallback_regs).contains("ЦеныНоменклатуры"));

        let dir2 = stdx::test_temp::tempdir().unwrap();
        let base = dir2.path().join("base");
        std::fs::create_dir_all(base.join("ExternalDataSources")).unwrap();
        std::fs::write(base.join("Configuration.xml"), xml("Configuration", "Base", 1, "", ""))
            .unwrap();
        for i in 0..6 {
            let name = format!("{}{i}", "А".repeat(60));
            std::fs::write(
                base.join(format!("ExternalDataSources/{name}.xml")),
                xml("ExternalDataSource", &name, 200 + i, "", ""),
            )
            .unwrap();
        }
        let mut db2 = ide::RootDatabaseImpl::new();
        db2.set_all_config_paths(vec![(None, base.clone())], None);
        let vfs = TestVfs(std::cell::RefCell::new(vfs::Vfs::default()));
        ide_host_core::bootstrap_metadata_substrate(&mut db2, &vfs);
        let source = db2.source_root_input(METADATA_SOURCE_ROOT).root(&db2);
        let files: Vec<_> = source
            .iter()
            .map(|id| (id, source.file_set().path_for_file(&id).unwrap().as_path().to_path_buf()))
            .collect();
        for (id, path) in files {
            db2.set_file_text(id, &std::fs::read_to_string(path).unwrap());
        }
        let _ = dir;
        let truncated =
            tree_from_db(&db2, None, Some("ВнешниеИсточникиДанных".into()), 155).unwrap();
        let out = text(&truncated);
        assert!(out.contains("список усечён"), "{out}");
        assert!(!out.contains("`object`"), "{out}");
    }
}
