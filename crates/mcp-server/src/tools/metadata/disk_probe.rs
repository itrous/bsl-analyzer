//! Targeted on-disk existence probe and `root_id` resolution for `metadata`.
//!
//! When `metadata(action="object")` misses on a ready resident, probing only the expected
//! descriptor path(s) across the visible roots avoids multi-second full workspace walks on
//! genuinely absent objects (#1106, #1127) while still triggering a rescan when a fresh
//! descriptor exists on disk.

use std::path::{Path, PathBuf};

use bsl_conventions::{MDO_EXTENSION, XML_EXTENSION};
use bsl_metadata::metadata_object::MdoType;
use bsl_metadata::source_layout::inspection_container_aliases;
use project_model::ExcludedPaths;

use super::{is_scheduled_job, parse_card_mdo_type, parse_service_kind};

/// Resolved target root for `metadata` actions (`form`, `template`, `role`, `object`).
/// Keeps `exact_path` alongside `display_id` so two extensions sharing the same leaf name
/// (e.g. `a/Ext` and `b/Ext`) never collapse to an ambiguous label.
pub(crate) struct ResolvedMetadataRoot {
    pub(crate) display_id: Option<String>,
    pub(crate) exact_path: Option<PathBuf>,
}

/// Map a snapshot root entry to its canonical workspace `root_id` (from `WorkspaceRoots`),
/// falling back to its full path string if the root is not registered in `WorkspaceRoots`.
fn canonical_root_id_for_snapshot(
    snapshot: &ide::WorkspaceConfigsSnapshot,
    workspace_roots: Option<&bsl_search::WorkspaceRoots>,
    idx: usize,
) -> String {
    let (_, path) = &snapshot.paths[idx];
    let walked = snapshot.walked_paths.get(idx);
    let canonical = snapshot.canonical_paths.get(idx);
    if let Some(ws) = workspace_roots {
        if let Some((id, _, _)) =
            ws.entries_with_canonical().find(|(_, ws_walked, ws_canonical)| {
                *ws_walked == path.as_path()
                    || *ws_canonical == path.as_path()
                    || walked
                        .is_some_and(|w| *ws_walked == w.as_path() || *ws_canonical == w.as_path())
                    || canonical
                        .is_some_and(|c| *ws_canonical == c.as_path() || *ws_walked == c.as_path())
            })
        {
            return id.to_owned();
        }
    }
    path.to_string_lossy().into_owned()
}

/// Compute unique, round-trippable display `root_id`s for every slot in `snapshot.paths`.
///
/// Unique explicit labels stay intact (preserving backwards-compatible labels like
/// `"Доработки"` or `"Sales"`). Whenever two or more slots collide — including when a
/// disambiguated `WorkspaceRoots` ID collides with another root's explicit label — all
/// colliding slots switch to their globally unique `WorkspaceRoots` ID until convergence.
pub(crate) fn effective_root_ids(
    snapshot: &ide::WorkspaceConfigsSnapshot,
    workspace_roots: Option<&bsl_search::WorkspaceRoots>,
) -> Vec<String> {
    let mut ids: Vec<String> =
        snapshot.paths.iter().map(|(label, _)| label.clone().unwrap_or_default()).collect();
    let mut changed = true;
    while changed {
        changed = false;
        let snapshot_ids = ids.clone();
        let mut counts: std::collections::HashMap<&str, usize> =
            std::collections::HashMap::with_capacity(snapshot_ids.len());
        for id in &snapshot_ids {
            if !id.is_empty() {
                *counts.entry(id.as_str()).or_insert(0) += 1;
            }
        }
        for (idx, id) in ids.iter_mut().enumerate() {
            if id.is_empty() || counts.get(id.as_str()).copied().unwrap_or(0) <= 1 {
                continue;
            }
            let canonical = canonical_root_id_for_snapshot(snapshot, workspace_roots, idx);
            if canonical != *id {
                *id = canonical;
                changed = true;
            }
        }
    }
    ids
}

/// Resolve visible inspection roots for `root_id`/`exact_path` and disambiguate their labels
/// using `effective_root_ids`. On error, list the effective (unique, round-trippable) root IDs
/// instead of raw colliding snapshot labels.
pub(crate) fn resolve_inspection_roots(
    db: &ide::RootDatabaseImpl,
    workspace_roots: Option<&bsl_search::WorkspaceRoots>,
    root_id: Option<&str>,
    exact_path: Option<&std::path::Path>,
) -> Result<Vec<(String, PathBuf)>, rmcp::ErrorData> {
    match db.inspection_roots_resolved(root_id, exact_path) {
        Ok(mut roots) => {
            disambiguate_inspection_roots(db, workspace_roots, &mut roots);
            Ok(roots)
        }
        Err(_) => {
            let snapshot = db.workspace_configs_snapshot();
            let available: Vec<String> = effective_root_ids(&snapshot, workspace_roots)
                .into_iter()
                .map(|id| format!("\"{id}\""))
                .collect();
            Err(rmcp::ErrorData::invalid_params(
                format!(
                    "Selected metadata root is absent or ambiguous; specify root_id (available: {})",
                    available.join(", ")
                ),
                None,
            ))
        }
    }
}

fn external_owner_kind(object_type: &str) -> Option<(MdoType, bsl_metadata::ExternalObjectKind)> {
    match bsl_metadata::mdo_collections::by_singular_name(object_type)?.mdo_type? {
        MdoType::ExternalDataProcessor => {
            Some((MdoType::ExternalDataProcessor, bsl_metadata::ExternalObjectKind::DataProcessor))
        }
        MdoType::ExternalReport => {
            Some((MdoType::ExternalReport, bsl_metadata::ExternalObjectKind::Report))
        }
        _ => None,
    }
}

/// Resolve inspection roots for an object-owned `form`/`template` request. When no `root_id`
/// was specified and the owner is an `ExternalDataProcessor` or `ExternalReport`, look across
/// external roots so workspaces that have both a base configuration and `externals` still find
/// the external object's forms and templates without requiring an explicit `root_id`.
fn resolve_inspection_roots_for_owner(
    db: &ide::RootDatabaseImpl,
    workspace_roots: Option<&bsl_search::WorkspaceRoots>,
    root_id: Option<&str>,
    exact_path: Option<&std::path::Path>,
    object_type: &str,
    object_name: Option<&str>,
) -> Result<Vec<(String, PathBuf)>, rmcp::ErrorData> {
    let ext_kind = external_owner_kind(object_type);
    if let (Some((mdo_type, expected_ext_kind)), Some(owner)) = (ext_kind, object_name) {
        let snapshot = db.workspace_configs_snapshot();
        if root_id.is_none() && exact_path.is_none() {
            let effective = effective_root_ids(&snapshot, workspace_roots);
            let mut matched = Vec::new();
            let mut same_kind_externals = Vec::new();
            for (idx, (_, path)) in snapshot.paths.iter().enumerate() {
                if snapshot.kinds.get(idx)
                    != Some(&ide::WorkspaceRootKind::External(expected_ext_kind))
                {
                    continue;
                }
                let pair = (effective[idx].clone(), path.clone());
                if let Some(listing) = db.metadata_listing(&path.to_string_lossy()) {
                    if listing.entries(db).iter().any(|entry| {
                        entry.kind == mdo_type && stdx::case::eq_ignore_case(&entry.name, owner)
                    }) {
                        matched.push(pair.clone());
                    }
                }
                same_kind_externals.push(pair);
            }
            if !matched.is_empty() {
                return Ok(matched);
            }
            if !same_kind_externals.is_empty() {
                return Ok(same_kind_externals);
            }
            if snapshot.kinds.iter().any(|kind| matches!(kind, ide::WorkspaceRootKind::External(_)))
                || !snapshot.paths.iter().any(|(label, _)| label.is_none())
            {
                return Err(rmcp::ErrorData::invalid_params(
                    format!(
                        "Объект {object_type}.{owner} не найден в выбранной области метаданных"
                    ),
                    None,
                ));
            }
        } else {
            let roots = resolve_inspection_roots(db, workspace_roots, root_id, exact_path)?;
            if let Some((_, selected_path)) = roots.last() {
                if let Some(idx) = snapshot.paths.iter().position(|(_, p)| p == selected_path) {
                    if matches!(
                        snapshot.kinds.get(idx),
                        Some(ide::WorkspaceRootKind::External(actual)) if *actual != expected_ext_kind
                    ) {
                        return Err(rmcp::ErrorData::invalid_params(
                            format!(
                                "Объект {object_type}.{owner} не найден в выбранной области метаданных"
                            ),
                            None,
                        ));
                    }
                }
            }
            return Ok(roots);
        }
    }
    resolve_inspection_roots(db, workspace_roots, root_id, exact_path)
}

/// Extension roots with their emitted `root_id`s, in declaration order.
fn extension_roots(
    db: &ide::RootDatabaseImpl,
    workspace_roots: Option<&bsl_search::WorkspaceRoots>,
) -> Vec<(String, PathBuf)> {
    let snapshot = db.workspace_configs_snapshot();
    effective_root_ids(&snapshot, workspace_roots)
        .into_iter()
        .zip(&snapshot.paths)
        .zip(&snapshot.kinds)
        .filter(|(_, kind)| **kind == ide::WorkspaceRootKind::Extension)
        .map(|((id, (_, path)), _)| (id, path.clone()))
        .collect()
}

/// Resolve inspection roots for a `form`/`template` listing (no item name).
///
/// For non-external owners when no `root_id` was given, includes the base configuration (if
/// present) plus every extension root in declaration order — including extension-only workspaces
/// with two or more extensions. External data processors/reports stay isolated to external roots.
pub(crate) fn resolve_inspection_roots_for_listing(
    db: &ide::RootDatabaseImpl,
    workspace_roots: Option<&bsl_search::WorkspaceRoots>,
    root_id: Option<&str>,
    exact_path: Option<&std::path::Path>,
    object_type: &str,
    object_name: Option<&str>,
) -> Result<Vec<(String, PathBuf)>, rmcp::ErrorData> {
    if root_id.is_some() || exact_path.is_some() || external_owner_kind(object_type).is_some() {
        return resolve_inspection_roots_for_owner(
            db,
            workspace_roots,
            root_id,
            exact_path,
            object_type,
            object_name,
        );
    }
    let snapshot = db.workspace_configs_snapshot();
    let mut roots = Vec::new();
    if let Some((_, base_path)) = snapshot.paths.iter().find(|(label, _)| label.is_none()) {
        roots.push((String::new(), base_path.clone()));
    }
    for (id, path) in extension_roots(db, workspace_roots) {
        if !roots.iter().any(|(_, known)| *known == path) {
            roots.push((id, path));
        }
    }
    if !roots.is_empty() {
        return Ok(roots);
    }
    resolve_inspection_roots(db, workspace_roots, None, None)
}

/// Initial scope for a named `form`/`template` request.
pub(crate) enum NamedInspectionScope {
    /// Inspect in these roots; if `try_extensions_on_miss` is true and the item is absent without
    /// base-side unread errors, fall back to probing extension roots.
    Roots { roots: Vec<(String, PathBuf)>, try_extensions_on_miss: bool },
    /// No base configuration exists (extension-only workspace); probe extensions directly.
    ExtensionsOnly,
}

/// Resolve the initial scope for a named `form`/`template` request.
pub(crate) fn resolve_inspection_roots_for_named_item(
    db: &ide::RootDatabaseImpl,
    workspace_roots: Option<&bsl_search::WorkspaceRoots>,
    root_id: Option<&str>,
    exact_path: Option<&std::path::Path>,
    object_type: &str,
    object_name: Option<&str>,
) -> Result<NamedInspectionScope, rmcp::ErrorData> {
    if root_id.is_some() || exact_path.is_some() || external_owner_kind(object_type).is_some() {
        let roots = resolve_inspection_roots_for_owner(
            db,
            workspace_roots,
            root_id,
            exact_path,
            object_type,
            object_name,
        )?;
        return Ok(NamedInspectionScope::Roots { roots, try_extensions_on_miss: false });
    }
    let snapshot = db.workspace_configs_snapshot();
    if snapshot.paths.iter().any(|(label, _)| label.is_none()) {
        let roots = resolve_inspection_roots(db, workspace_roots, None, None)?;
        return Ok(NamedInspectionScope::Roots { roots, try_extensions_on_miss: true });
    }
    let extensions = extension_roots(db, workspace_roots);
    if extensions.len() == 1 {
        let (id, path) = &extensions[0];
        let roots = resolve_inspection_roots(db, workspace_roots, Some(id), Some(path))?;
        return Ok(NamedInspectionScope::Roots { roots, try_extensions_on_miss: false });
    }
    if !extensions.is_empty() {
        return Ok(NamedInspectionScope::ExtensionsOnly);
    }
    let roots = resolve_inspection_roots(db, workspace_roots, None, None)?;
    Ok(NamedInspectionScope::Roots { roots, try_extensions_on_miss: false })
}

/// Result of checking every extension root for a named form/template declaration when no `root_id`
/// was supplied.
pub(crate) struct ExtensionLookup {
    pub(crate) sole: Option<(String, PathBuf)>,
    pub(crate) unreadable: Vec<(String, PathBuf, &'static str)>,
}

/// Point-check every extension root for `name` in `container` using `db.inspection_item_presence`.
/// Several declaring extensions are refused by their effective `root_id`s; unreadable EDT owner
/// descriptors are preserved so callers emit `partial` completeness rather than a false miss or
/// false completeness.
pub(crate) fn find_extension_declaring(
    db: &ide::RootDatabaseImpl,
    workspace_roots: Option<&bsl_search::WorkspaceRoots>,
    container: &str,
    name: &str,
    is_form: bool,
) -> Result<ExtensionLookup, rmcp::ErrorData> {
    let mut declaring = Vec::new();
    let mut unreadable = Vec::new();
    for (id, root) in extension_roots(db, workspace_roots) {
        match db.inspection_item_presence(&root, container, name, is_form) {
            ide::InspectionItemPresence::Declared => declaring.push((id, root)),
            ide::InspectionItemPresence::Unreadable(code) => unreadable.push((id, root, code)),
            ide::InspectionItemPresence::Absent => {}
        }
    }
    if declaring.len() > 1 {
        let ids: Vec<String> = declaring.iter().map(|(id, _)| format!("\"{id}\"")).collect();
        return Err(rmcp::ErrorData::invalid_params(
            format!(
                "{container}/{name} is declared in several extensions; specify root_id (found in: {})",
                ids.join(", ")
            ),
            None,
        ));
    }
    Ok(ExtensionLookup { sole: declaring.pop(), unreadable })
}

/// Resolve the visible root closure for a declaring extension while excluding ancestor extensions
/// already known to have unreadable/malformed EDT owner descriptors (their `owner_descriptor_unread`
/// reasons are preserved on the resulting card as `partial` completeness).
pub(crate) fn resolve_declaring_extension_roots(
    db: &ide::RootDatabaseImpl,
    workspace_roots: Option<&bsl_search::WorkspaceRoots>,
    id: &str,
    path: &std::path::Path,
    unreadable: &[(String, PathBuf, &'static str)],
) -> Result<Vec<(String, PathBuf)>, rmcp::ErrorData> {
    let mut roots = resolve_inspection_roots(db, workspace_roots, Some(id), Some(path))?;
    if !unreadable.is_empty() {
        roots.retain(|(_, root_path)| {
            root_path == path || !unreadable.iter().any(|(_, u_path, _)| u_path == root_path)
        });
    }
    Ok(roots)
}

/// Check whether an owner descriptor (or any form/template container) exists in `root`'s
/// `METADATA_SOURCE_ROOT` snapshot across English and Russian collection aliases, respecting the
/// root's active format and external object kind.
fn owner_descriptor_exists_in_root(
    db: &ide::RootDatabaseImpl,
    snapshot: &ide::WorkspaceConfigsSnapshot,
    root: &Path,
    object_type: &str,
    owner_name: &str,
    checked_container: &str,
) -> bool {
    let Some(dir) = super::mdo_type_to_dir(object_type) else {
        return false;
    };
    let expected_ext_kind = external_owner_kind(object_type).map(|(_, kind)| kind);
    let active_format = db.inspection_root_format(root);
    let allow_designer = active_format != Some(bsl_metadata::SourceFormat::Edt);
    let allow_edt = active_format != Some(bsl_metadata::SourceFormat::Designer);
    let forms_suffix = format!("/{}", bsl_conventions::ConventionalName::Forms.canonical());
    let container = format!("{dir}/{owner_name}{forms_suffix}");
    let matching_external_root = expected_ext_kind.is_some_and(|expected| {
        snapshot.paths.iter().position(|(_, p)| p == root).is_some_and(|idx| {
            snapshot.kinds.get(idx) == Some(&ide::WorkspaceRootKind::External(expected))
        })
    });
    for alias in inspection_container_aliases(&container) {
        let Some(owner_dir) = alias.strip_suffix(&forms_suffix) else {
            continue;
        };
        if owner_dir.contains('/') {
            if allow_designer
                && db.inspection_file_id(root, &format!("{owner_dir}.{XML_EXTENSION}")).is_some()
            {
                return true;
            }
            if allow_edt
                && db
                    .inspection_file_id(root, &format!("{owner_dir}/{owner_name}.{MDO_EXTENSION}"))
                    .is_some()
            {
                return true;
            }
        } else if matching_external_root {
            if allow_designer
                && db.inspection_file_id(root, &format!("{owner_name}.{XML_EXTENSION}")).is_some()
            {
                return true;
            }
            if allow_edt
                && (db.inspection_file_id(root, &format!("{owner_name}.{MDO_EXTENSION}")).is_some()
                    || db
                        .inspection_file_id(
                            root,
                            &format!("{owner_name}/{owner_name}.{MDO_EXTENSION}"),
                        )
                        .is_some())
            {
                return true;
            }
        }
    }
    for leaf in [bsl_conventions::ConventionalName::Forms.canonical(), "Templates"] {
        let candidate = format!("{dir}/{owner_name}/{leaf}");
        if candidate == checked_container {
            continue;
        }
        let (names, incomplete) = db.inspection_names_with_status(root, &candidate);
        if !names.is_empty() || incomplete.is_some() {
            return true;
        }
    }
    false
}

/// Check whether an owner object exists in any of `roots` using bootstrapped metadata listings
/// and `METADATA_SOURCE_ROOT` owner descriptors (covering localized Russian collection dirs).
/// Returns `Some(true)` if present (or if completeness of the listing for that kind is unknown),
/// `Some(false)` when every root has a complete bootstrapped listing and none declare the owner,
/// and `None` when listings are not bootstrapped (e.g. stripped unit-test databases).
pub(crate) fn owner_exists_in_roots(
    db: &ide::RootDatabaseImpl,
    roots: &[(String, PathBuf)],
    object_type: &str,
    owner_name: &str,
    checked_container: &str,
) -> Option<bool> {
    if roots.is_empty() {
        return Some(false);
    }
    let lowered = object_type.to_lowercase();
    let is_journal = matches!(lowered.as_str(), "documentjournal" | "журналдокументов");
    // Neither kind has a dedicated listing slice: check the configuration header's
    // declared child objects alongside the descriptor on disk.
    let descriptor_only_kind = bsl_metadata::mdo_collections::by_singular_name(object_type)
        .filter(|info| matches!(info.xml_dir, "FilterCriteria" | "SettingsStorages"))
        .map(|info| info.ru_singular);
    let mdo_type = if is_journal || descriptor_only_kind.is_some() {
        None
    } else {
        Some(parse_card_mdo_type(object_type).ok()?)
    };

    let mut snapshot = None;
    let mut all_bootstrapped = true;
    for (_, root) in roots {
        if let Some(listing) = db.metadata_listing(&root.to_string_lossy()) {
            let in_listing = if is_journal {
                *listing.document_journals_incomplete(db)
                    || listing
                        .document_journals(db)
                        .iter()
                        .any(|entry| stdx::case::eq_ignore_case(&entry.name, owner_name))
            } else if let Some(canonical_kind) = descriptor_only_kind {
                db.root_supplemental_listing(root)
                    .header_file
                    .and_then(|id| db.parse_configuration_header_by_file(id))
                    .is_some_and(|header| {
                        header.declared_child_objects().get(canonical_kind).is_some_and(|names| {
                            names.iter().any(|name| stdx::case::eq_ignore_case(name, owner_name))
                        })
                    })
            } else {
                let mdo = mdo_type?;
                if mdo == MdoType::EventSubscription {
                    listing
                        .event_subscriptions(db)
                        .iter()
                        .any(|entry| stdx::case::eq_ignore_case(&entry.name, owner_name))
                } else if mdo == MdoType::ScheduledJob {
                    listing
                        .scheduled_jobs(db)
                        .iter()
                        .any(|entry| stdx::case::eq_ignore_case(&entry.name, owner_name))
                } else {
                    listing.entries(db).iter().any(|entry| {
                        entry.kind == mdo && stdx::case::eq_ignore_case(&entry.name, owner_name)
                    })
                }
            };
            if in_listing {
                return Some(true);
            }
        } else {
            all_bootstrapped = false;
        }
        let snap = snapshot.get_or_insert_with(|| db.workspace_configs_snapshot());
        if owner_descriptor_exists_in_root(
            db,
            snap,
            root,
            object_type,
            owner_name,
            checked_container,
        ) {
            return Some(true);
        }
    }
    if all_bootstrapped {
        Some(false)
    } else {
        None
    }
}

/// Disambiguate any colliding extension labels in `roots` using `effective_root_ids` so every
/// emitted `root_id` (including closure dependencies of an external object) is unique and
/// round-trippable.
pub(crate) fn disambiguate_inspection_roots(
    db: &ide::RootDatabaseImpl,
    workspace_roots: Option<&bsl_search::WorkspaceRoots>,
    roots: &mut [(String, PathBuf)],
) {
    let snapshot = db.workspace_configs_snapshot();
    let ids = effective_root_ids(&snapshot, workspace_roots);
    for (label, path) in roots.iter_mut() {
        if label.is_empty() {
            continue;
        }
        if let Some(idx) = snapshot.paths.iter().position(|(_, p)| p == path) {
            *label = ids[idx].clone();
        }
    }
}

/// Normalize a caller-supplied `root_id` so both effective display labels (`"Доработки"`,
/// `"Sales"`, disambiguated `"pkg/a/Ext"`) and workspace-relative root IDs returned by
/// `search_code` / accepted by `outline` (`"src/cfe/Доработки"`) resolve unambiguously to
/// the exact snapshot root.
pub(crate) fn resolve_metadata_root(
    resident: &crate::diagnostics_state::DiagnosticsResident,
    db: &ide::RootDatabaseImpl,
    raw: Option<&str>,
) -> ResolvedMetadataRoot {
    let Some(raw) = raw else {
        return ResolvedMetadataRoot { display_id: None, exact_path: None };
    };
    let snapshot = db.workspace_configs_snapshot();
    let ws = resident.workspace_roots();
    let ids = effective_root_ids(&snapshot, Some(ws));

    // Match against the same effective root_id table used for emission first so every emitted
    // label/ID round-trips to the exact root (even when an explicit label collides with a
    // disambiguated WorkspaceRoots ID or another extension's workspace path).
    let mut exact_matches =
        ids.iter().enumerate().filter(|(_, id)| id.as_str() == raw).map(|(idx, _)| idx);
    if let (Some(idx), None) = (exact_matches.next(), exact_matches.next()) {
        return ResolvedMetadataRoot {
            display_id: Some(raw.to_owned()),
            exact_path: Some(snapshot.paths[idx].1.clone()),
        };
    }

    // Otherwise resolve workspace root IDs (`"src/cfe/Доработки"`, `"ext/Sales"`) against the
    // snapshot's recorded paths (exact first, then walked/canonical snapshot paths — never
    // live canonicalization that could redirect an unchanged snapshot slot).
    if let Some((_, walked, canonical)) = ws.entries_with_canonical().find(|(id, _, _)| *id == raw)
    {
        let matched = snapshot
            .paths
            .iter()
            .position(|(_, path)| path == walked || path == canonical)
            .or_else(|| {
                snapshot.walked_paths.iter().position(|path| path == walked || path == canonical)
            })
            .or_else(|| {
                snapshot.canonical_paths.iter().position(|path| path == canonical || path == walked)
            });
        if let Some(idx) = matched {
            return ResolvedMetadataRoot {
                display_id: Some(raw.to_owned()),
                exact_path: Some(snapshot.paths[idx].1.clone()),
            };
        }
    }

    ResolvedMetadataRoot { display_id: Some(raw.to_owned()), exact_path: None }
}

fn mdo_type_disk_dir(mdo_type: MdoType) -> Option<&'static str> {
    (mdo_type != MdoType::ExternalDataSource)
        .then(|| bsl_metadata::mdo_collections::for_mdo_type(mdo_type).xml_dir)
}

fn object_type_disk_dirs(object_type: &str) -> Option<(Vec<String>, bool)> {
    if is_scheduled_job(object_type) {
        return Some((vec!["ScheduledJobs".to_owned()], false));
    }
    if let Some(kind) = bsl_metadata::read_object::ReadObjectKind::parse(object_type) {
        return Some((vec![kind.collection().to_owned()], false));
    }
    if let Some(kind) = parse_service_kind(object_type) {
        return Some((vec![kind.xml_dir().to_owned()], false));
    }
    let mdo_type = parse_card_mdo_type(object_type).ok()?;
    let primary = mdo_type_disk_dir(mdo_type)?;
    let is_external = matches!(mdo_type, MdoType::ExternalDataProcessor | MdoType::ExternalReport);
    let dirs = match mdo_type {
        MdoType::Role | MdoType::ExternalDataProcessor | MdoType::ExternalReport => {
            bsl_metadata::mdo_collections::collection_dir_aliases(primary)
        }
        _ => vec![primary.to_owned()],
    };
    Some((dirs, is_external))
}

/// Find ALL non-excluded child entries of `dir` matching `expected` case-insensitively
/// (exact-case entry first). Reading `dir` entries once avoids duplicate entries on
/// case-insensitive filesystems (NTFS/APFS) while still probing every case-variant sibling
/// on case-sensitive filesystems.
fn find_children_ci(
    dir: &Path,
    expected: &str,
    exclusions: &ExcludedPaths,
) -> Result<Vec<PathBuf>, ()> {
    if exclusions.is_excluded_resolved(dir) {
        return Ok(Vec::new());
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(()),
    };
    let mut found = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            return Err(());
        };
        let path = entry.path();
        if exclusions.is_excluded_resolved(&path) {
            continue;
        }
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name == expected {
            found.insert(0, path);
        } else if stdx::case::eq_ignore_case(name, expected) {
            found.push(path);
        }
    }
    if found.is_empty() {
        // Fallback for normalization-insensitive filesystems (e.g. macOS HFS+/APFS storing NFD
        // while `expected` is NFC): only runs when `read_dir` found nothing, so case-insensitive
        // filesystems never see duplicate entries.
        let exact = dir.join(expected);
        if !exclusions.is_excluded_resolved(&exact) {
            match std::fs::symlink_metadata(&exact) {
                Ok(_) => found.push(exact),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err(()),
            }
        }
    }
    Ok(found)
}

/// Parse a qualified subsystem name matching `resolve_subsystem_in_root` (`Parent.Subsystem.Child`),
/// returning the individual subsystem segment names (`["Parent", "Child"]`).
fn parse_subsystem_segments(name: &str) -> Option<Vec<&str>> {
    let parts: Vec<&str> = name.split('.').collect();
    if parts.len().is_multiple_of(2)
        || parts.iter().step_by(2).any(|part| part.is_empty() || part.contains(['/', '\\']))
        || !parts.iter().skip(1).step_by(2).all(|part| part.eq_ignore_ascii_case("Subsystem"))
    {
        return None;
    }
    Some(parts.into_iter().step_by(2).collect())
}

fn probe_nested_subsystem_designer(
    root: &Path,
    segments: &[&str],
    exclusions: &ExcludedPaths,
) -> bool {
    let Some((&head, tail)) = segments.split_first() else {
        return false;
    };
    let Ok(sub_dirs) = find_children_ci(root, "Subsystems", exclusions) else {
        return true;
    };
    for sub_dir in sub_dirs {
        if tail.is_empty() {
            match find_children_ci(&sub_dir, &format!("{head}.{XML_EXTENSION}"), exclusions) {
                Ok(found) if !found.is_empty() => return true,
                Ok(_) => {}
                Err(()) => return true,
            }
        } else {
            let Ok(next_dirs) = find_children_ci(&sub_dir, head, exclusions) else {
                return true;
            };
            for next in next_dirs {
                if probe_nested_subsystem_designer(&next, tail, exclusions) {
                    return true;
                }
            }
        }
    }
    false
}

fn probe_nested_subsystem_edt(base: &Path, segments: &[&str], exclusions: &ExcludedPaths) -> bool {
    let Some((&head, tail)) = segments.split_first() else {
        return false;
    };
    let Ok(sub_dirs) = find_children_ci(base, "Subsystems", exclusions) else {
        return true;
    };
    for sub_dir in sub_dirs {
        let Ok(next_dirs) = find_children_ci(&sub_dir, head, exclusions) else {
            return true;
        };
        for next in next_dirs {
            if tail.is_empty() {
                match find_children_ci(&next, &format!("{head}.{MDO_EXTENSION}"), exclusions) {
                    Ok(found) if !found.is_empty() => return true,
                    Ok(_) => {}
                    Err(()) => return true,
                }
            } else if probe_nested_subsystem_edt(&next, tail, exclusions) {
                return true;
            }
        }
    }
    false
}

fn probe_category_in_dir(
    base: &Path,
    dir: &str,
    object_name: &str,
    xml_name: &str,
    mdo_name: &str,
    check_designer: bool,
    exclusions: &ExcludedPaths,
) -> bool {
    let Ok(category_dirs) = find_children_ci(base, dir, exclusions) else {
        return true;
    };
    for category_dir in category_dirs {
        if check_designer {
            match find_children_ci(&category_dir, xml_name, exclusions) {
                Ok(found) if !found.is_empty() => return true,
                Ok(_) => {}
                Err(()) => return true,
            }
        }
        let Ok(obj_dirs) = find_children_ci(&category_dir, object_name, exclusions) else {
            return true;
        };
        for obj_dir in obj_dirs {
            match find_children_ci(&obj_dir, mdo_name, exclusions) {
                Ok(found) if !found.is_empty() => return true,
                Ok(_) => {}
                Err(()) => return true,
            }
        }
    }
    false
}

fn probe_in_root(
    root: &Path,
    dirs: &[String],
    is_external: bool,
    object_name: &str,
    exclusions: &ExcludedPaths,
) -> bool {
    if exclusions.is_excluded_resolved(root) {
        return false;
    }
    if !root.exists() {
        return true;
    }
    if dirs.iter().any(|d| d == "Subsystems") && object_name.contains('.') {
        let Some(segments) = parse_subsystem_segments(object_name) else {
            return false;
        };
        if probe_nested_subsystem_designer(root, &segments, exclusions)
            || probe_nested_subsystem_edt(root, &segments, exclusions)
        {
            return true;
        }
        let Ok(src_dirs) = find_children_ci(root, "src", exclusions) else {
            return true;
        };
        return src_dirs.iter().any(|src| probe_nested_subsystem_edt(src, &segments, exclusions));
    }

    let xml_name = format!("{object_name}.{XML_EXTENSION}");
    let mdo_name = format!("{object_name}.{MDO_EXTENSION}");

    // External data processors / reports may live directly as `<root>/<Name>.xml` or `<root>/<Name>.mdo`.
    if is_external {
        for candidate in [&xml_name, &mdo_name] {
            match find_children_ci(root, candidate, exclusions) {
                Ok(found) if !found.is_empty() => return true,
                Ok(_) => {}
                Err(()) => return true,
            }
        }
    }

    let src_dirs = match find_children_ci(root, "src", exclusions) {
        Ok(dirs) => dirs,
        Err(()) => return true,
    };

    for dir in dirs {
        if probe_category_in_dir(root, dir, object_name, &xml_name, &mdo_name, true, exclusions) {
            return true;
        }
        for src_dir in &src_dirs {
            if probe_category_in_dir(
                src_dir,
                dir,
                object_name,
                &xml_name,
                &mdo_name,
                false,
                exclusions,
            ) {
                return true;
            }
        }
    }

    false
}

/// Returns `true` if a non-excluded descriptor for `(object_type, object_name)` may exist on
/// disk in the selected roots (or if probing is inconclusive), meaning a forced rescan is
/// worthwhile. Returns `false` when the targeted probe confirms the object is absent.
pub(crate) fn object_may_exist_on_disk(
    db: &ide::RootDatabaseImpl,
    root: &ResolvedMetadataRoot,
    object_type: &str,
    object_name: &str,
) -> bool {
    if object_name.is_empty() || object_name.contains('/') || object_name.contains('\\') {
        return false;
    }
    let Some((dirs, is_external)) = object_type_disk_dirs(object_type) else {
        return true;
    };
    let snapshot = db.workspace_configs_snapshot();
    let exclusions = &snapshot.source_exclusions;
    let is_role = matches!(object_type.to_lowercase().as_str(), "role" | "роль");
    let roots: Vec<PathBuf> = if root.display_id.is_some() || root.exact_path.is_some() {
        match db.inspection_roots_resolved(root.display_id.as_deref(), root.exact_path.as_deref()) {
            Ok(roots) if is_role => roots.into_iter().last().map(|(_, p)| p).into_iter().collect(),
            Ok(roots) => roots.into_iter().map(|(_, p)| p).collect(),
            Err(_) => return false,
        }
    } else {
        if snapshot.paths.is_empty() {
            return true;
        }
        snapshot.paths.iter().map(|(_, p)| p.clone()).collect()
    };
    roots.iter().any(|r| probe_in_root(r, &dirs, is_external, object_name, exclusions))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_finds_nested_subsystems_russian_roles_external_xml_and_respects_exclusions() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();

        // Nested subsystem: `Operations.Subsystem.Rules` -> `Subsystems/Operations/Subsystems/Rules.xml`
        let sub_dir = root.join("Subsystems/Operations/Subsystems");
        std::fs::create_dir_all(&sub_dir).unwrap();
        std::fs::write(sub_dir.join("Rules.xml"), "<MetaDataObject/>").unwrap();

        // Case-variant sibling directory for nested subsystem (`Subsystems/P/Subsystems` empty,
        // `subsystems/P/Subsystems/New.xml` holds the actual file).
        std::fs::create_dir_all(root.join("Subsystems/P/Subsystems")).unwrap();
        let variant_sub = root.join("subsystems/P/Subsystems");
        std::fs::create_dir_all(&variant_sub).unwrap();
        std::fs::write(variant_sub.join("New.xml"), "<MetaDataObject/>").unwrap();

        // Russian role directory: `Роли/Читатель.xml`
        let roles_dir = root.join("Роли");
        std::fs::create_dir_all(&roles_dir).unwrap();
        std::fs::write(roles_dir.join("Читатель.xml"), "<MetaDataObject/>").unwrap();

        // Direct external report XML, Russian EDT external report directory, and NFD `ё` dir.
        std::fs::write(root.join("МойОтчет.xml"), "<MetaDataObject/>").unwrap();
        let ru_ext_dir = root.join("ВнешниеОтчеты/Новый");
        std::fs::create_dir_all(&ru_ext_dir).unwrap();
        std::fs::write(ru_ext_dir.join("Новый.mdo"), "<mdclass:ExternalReport/>").unwrap();
        let nfd_ext_dir = root.join("ВнешниеОтче\u{0308}ты/Декомпоз");
        std::fs::create_dir_all(&nfd_ext_dir).unwrap();
        std::fs::write(nfd_ext_dir.join("Декомпоз.mdo"), "<mdclass:ExternalReport/>").unwrap();

        // Excluded catalog: `Catalogs/Hidden.xml`
        let catalogs = root.join("Catalogs");
        std::fs::create_dir_all(&catalogs).unwrap();
        std::fs::write(catalogs.join("Hidden.xml"), "<MetaDataObject/>").unwrap();

        let no_excl = ExcludedPaths::default();
        assert_eq!(find_children_ci(root, "Catalogs", &no_excl).unwrap().len(), 1);
        assert_eq!(find_children_ci(root, "catalogs", &no_excl).unwrap().len(), 1);
        assert!(probe_in_root(
            root,
            &["Subsystems".into()],
            false,
            "Operations.Subsystem.Rules",
            &no_excl
        ));
        assert!(probe_in_root(root, &["Subsystems".into()], false, "P.Subsystem.New", &no_excl));
        assert!(!probe_in_root(
            root,
            &["Subsystems".into()],
            false,
            "Operations.Subsystem.Missing",
            &no_excl
        ));
        let role_dirs = inspection_container_aliases("Roles");
        assert!(probe_in_root(root, &role_dirs, false, "Читатель", &no_excl));
        let (ext_dirs, is_ext) = object_type_disk_dirs("ExternalReport").unwrap();
        assert!(probe_in_root(root, &ext_dirs, is_ext, "МойОтчет", &no_excl));
        assert!(probe_in_root(root, &ext_dirs, is_ext, "Новый", &no_excl));
        assert!(probe_in_root(root, &ext_dirs, is_ext, "Декомпоз", &no_excl));
        assert!(!probe_in_root(root, &["Queues".into()], false, "НетОчереди", &no_excl));
        assert!(!probe_in_root(root, &["PaletteColors".into()], false, "НетЦвета", &no_excl));

        let excl = ExcludedPaths::new([root.join("Catalogs")]);
        assert!(!probe_in_root(root, &["Catalogs".into()], false, "Hidden", &excl));
    }
}
