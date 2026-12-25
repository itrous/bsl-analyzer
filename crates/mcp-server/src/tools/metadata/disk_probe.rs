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

use super::{is_scheduled_job, parse_card_mdo_type, parse_service_kind, ServiceKind};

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
    match mdo_type {
        MdoType::Catalog => Some("Catalogs"),
        MdoType::Document => Some("Documents"),
        MdoType::InformationRegister => Some("InformationRegisters"),
        MdoType::AccumulationRegister => Some("AccumulationRegisters"),
        MdoType::AccountingRegister => Some("AccountingRegisters"),
        MdoType::CalculationRegister => Some("CalculationRegisters"),
        MdoType::ChartOfCharacteristicTypes => Some("ChartsOfCharacteristicTypes"),
        MdoType::ChartOfAccounts => Some("ChartsOfAccounts"),
        MdoType::ChartOfCalculationTypes => Some("ChartsOfCalculationTypes"),
        MdoType::BusinessProcess => Some("BusinessProcesses"),
        MdoType::Task => Some("Tasks"),
        MdoType::Enum => Some("Enums"),
        MdoType::ExchangePlan => Some("ExchangePlans"),
        MdoType::Constant => Some("Constants"),
        MdoType::DataProcessor => Some("DataProcessors"),
        MdoType::Report => Some("Reports"),
        MdoType::CommonModule => Some("CommonModules"),
        MdoType::EventSubscription => Some("EventSubscriptions"),
        MdoType::Subsystem => Some("Subsystems"),
        MdoType::Role => Some("Roles"),
        MdoType::ExternalDataProcessor => Some("ExternalDataProcessors"),
        MdoType::ExternalReport => Some("ExternalReports"),
        MdoType::Queue => Some("Queues"),
        MdoType::PaletteColor => Some("PaletteColors"),
        MdoType::ExternalDataSource => None,
    }
}

fn object_type_disk_dirs(object_type: &str) -> Option<(Vec<String>, bool)> {
    if is_scheduled_job(object_type) {
        return Some((vec!["ScheduledJobs".to_owned()], false));
    }
    if let Some(kind) = bsl_metadata::read_object::ReadObjectKind::parse(object_type) {
        return Some((vec![kind.collection().to_owned()], false));
    }
    if let Some(kind) = parse_service_kind(object_type) {
        let dir = match kind {
            ServiceKind::Http => "HTTPServices",
            ServiceKind::Web => "WebServices",
            ServiceKind::Integration => "IntegrationServices",
        };
        return Some((vec![dir.to_owned()], false));
    }
    let mdo_type = parse_card_mdo_type(object_type).ok()?;
    let primary = mdo_type_disk_dir(mdo_type)?;
    let is_external = matches!(mdo_type, MdoType::ExternalDataProcessor | MdoType::ExternalReport);
    let dirs = match mdo_type {
        MdoType::Role => inspection_container_aliases(primary),
        MdoType::ExternalDataProcessor => {
            vec!["ExternalDataProcessors".to_owned(), "ВнешниеОбработки".to_owned()]
        }
        MdoType::ExternalReport => vec![
            "ExternalReports".to_owned(),
            "ВнешниеОтчеты".to_owned(),
            "ВнешниеОтчёты".to_owned(),
            "ВнешниеОтче\u{0308}ты".to_owned(),
        ],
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
