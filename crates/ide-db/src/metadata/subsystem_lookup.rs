//! Fast-path subsystem lookup directly from `METADATA_SOURCE_ROOT` paths before touching
//! `SnapshotDirIndex` (`metadata_dir_index`).
//!
//! Keeps cold `metadata(action="object", object_type="Подсистема")` lookups across base +
//! extensions O(1) on misses without building a full 50k+ entry `SnapshotDirIndex` or running
//! `resolve_vfs_path_ci_scan_query` scans, while staying 100% faithful to `resolve_subsystem_in`
//! across Designer/EDT layouts, case-variant `Subsystems/` directories, Unicode case folding
//! (including Greek final sigma), canonical root aliases, detached files, and unreadable files.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use base_db::SourceDatabase as _;
use rustc_hash::FxHashMap;

use super::{
    active_root_format_in_metadata_source, canonicalize_configuration_path, parse_subsystem_query,
    resolve_metadata_file_in_root, SubsystemFile, WorkspaceConfigsInput, WorkspaceConfigsSnapshot,
};

#[derive(Clone, PartialEq, Eq, Debug)]
struct RootSubsystemIndex {
    configured: PathBuf,
    canonical: PathBuf,
    by_leaf: FxHashMap<String, Vec<vfs::FileId>>,
}

fn workspace_subsystem_index_heap(v: &Arc<FxHashMap<String, Arc<RootSubsystemIndex>>>) -> usize {
    let mut bytes = stdx::heap::map_table_bytes::<String, Arc<RootSubsystemIndex>>(v.len());
    for (root_key, root) in v.iter() {
        bytes += root_key.capacity();
        bytes += root.configured.as_os_str().len() + root.canonical.as_os_str().len();
        bytes += stdx::heap::map_table_bytes::<String, Vec<vfs::FileId>>(root.by_leaf.len());
        for (leaf, ids) in &root.by_leaf {
            bytes += leaf.capacity() + stdx::heap::vec_bytes::<vfs::FileId>(ids.capacity());
        }
    }
    bytes
}

/// Strip whichever of `configured` or `canonical` matched `path` with the longest prefix length,
/// matching `WorkspaceConfigsSnapshot::owner_of_path`.
fn strip_winning_root_prefix<'a>(
    path: &'a Path,
    configured: &Path,
    canonical: &Path,
) -> Option<&'a Path> {
    let cfg_rel = path.strip_prefix(configured).ok();
    let canon_rel = if canonical != configured { path.strip_prefix(canonical).ok() } else { None };
    match (cfg_rel, canon_rel) {
        (Some(a), Some(b)) => {
            if canonical.as_os_str().len() >= configured.as_os_str().len() {
                Some(b)
            } else {
                Some(a)
            }
        }
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// Return the winning root path (configured or canonical) that owns `path` in `snapshot`,
/// so `Subsystem::set_source_identity` preserves qualified addresses under canonical VFS paths.
pub(super) fn owning_root_for_path<'a>(
    snapshot: &'a WorkspaceConfigsSnapshot,
    path: &Path,
) -> Option<&'a Path> {
    let idx = snapshot.owner_of_path(path)?;
    let configured = snapshot.paths[idx].1.as_path();
    let canonical = snapshot
        .canonical_paths
        .get(idx)
        .filter(|p| !p.as_os_str().is_empty())
        .map(PathBuf::as_path)
        .unwrap_or(configured);
    let cfg_match = path.strip_prefix(configured).is_ok();
    let canon_match = canonical != configured && path.strip_prefix(canonical).is_ok();
    match (cfg_match, canon_match) {
        (true, true) => {
            if canonical.as_os_str().len() >= configured.as_os_str().len() {
                Some(canonical)
            } else {
                Some(configured)
            }
        }
        (true, false) => Some(configured),
        (false, true) => Some(canonical),
        (false, false) => None,
    }
}

/// O(1) trailing-component pre-filter so non-header, non-subsystem files skip root matching.
fn may_be_header_or_subsystem(path: &Path) -> bool {
    let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    if file_name
        .eq_ignore_ascii_case(bsl_conventions::ConventionalName::ConfigurationXml.canonical())
        || file_name
            .eq_ignore_ascii_case(bsl_conventions::ConventionalName::ConfigurationMdo.canonical())
    {
        return true;
    }
    if bsl_conventions::has_extension(path, bsl_conventions::XML_EXTENSION) {
        return path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .is_some_and(|dir| dir.eq_ignore_ascii_case("Subsystems"));
    }
    if bsl_conventions::has_extension(path, bsl_conventions::MDO_EXTENSION) {
        return path
            .parent()
            .and_then(Path::parent)
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .is_some_and(|dir| dir.eq_ignore_ascii_case("Subsystems"));
    }
    false
}

fn leaf_bucket_key(leaf: &str) -> String {
    // Per-character folding matches `stdx::unicode::eq_ignore_case_nfc`, avoiding contextual
    // Final_Sigma divergence (`AΣ` -> `aς` vs `aσ`) in `str::to_lowercase`.
    let nfc = stdx::unicode::normalize_nfc(leaf);
    stdx::case::fold_lower_per_char(&nfc)
}

/// Extract `(is_edt, leaf_bucket_key)` when `relative` is a valid Designer or EDT subsystem
/// descriptor path with all UTF-8 components.
fn classify_subsystem_rel_path(relative: &Path) -> Option<(bool, String)> {
    let parts: Vec<&str> = relative.iter().map(|p| p.to_str()).collect::<Option<Vec<_>>>()?;
    if parts.len() < 2 {
        return None;
    }
    if parts.len().is_multiple_of(2) {
        // Designer: Subsystems/<P0>/.../Subsystems/<Leaf>.xml
        let leaf_file = Path::new(*parts.last()?);
        let ext = leaf_file.extension()?.to_str()?;
        if !ext.eq_ignore_ascii_case(bsl_conventions::XML_EXTENSION) {
            return None;
        }
        let stem = leaf_file.file_stem()?.to_str()?;
        if !parts.iter().step_by(2).all(|seg| seg.eq_ignore_ascii_case("Subsystems")) {
            return None;
        }
        return Some((false, leaf_bucket_key(stem)));
    }
    if parts.len() >= 3 {
        // EDT: Subsystems/<P0>/.../Subsystems/<Leaf>/<Leaf>.mdo
        let leaf_file = Path::new(*parts.last()?);
        let ext = leaf_file.extension()?.to_str()?;
        if !ext.eq_ignore_ascii_case(bsl_conventions::MDO_EXTENSION) {
            return None;
        }
        let stem = leaf_file.file_stem()?.to_str()?;
        let leaf_dir = parts[parts.len() - 2];
        if !stdx::unicode::eq_nfc(stem, leaf_dir) {
            return None;
        }
        if !parts[..parts.len() - 1]
            .iter()
            .step_by(2)
            .all(|seg| seg.eq_ignore_ascii_case("Subsystems"))
        {
            return None;
        }
        return Some((true, leaf_bucket_key(leaf_dir)));
    }
    None
}

/// Scan `METADATA_SOURCE_ROOT` once (skipping detached files via `SourceRoot::iter`) and index
/// every enrolled subsystem descriptor per non-external configured root by per-char folded NFC
/// leaf name. Detects Designer vs EDT headers in the same pass with zero `resolve_vfs_path_ci`
/// scans and without reading per-file `unreadable` flags.
#[salsa::tracked(heap_size = workspace_subsystem_index_heap, returns(clone))]
fn workspace_subsystem_index(
    db: &dyn crate::RootDatabase,
    meta_root: base_db::SourceRootInput,
) -> Arc<FxHashMap<String, Arc<RootSubsystemIndex>>> {
    let _span = tracing::info_span!("workspace_subsystem_index").entered();
    let Some(snapshot) = WorkspaceConfigsInput::try_get(db).map(|input| input.snapshot(db)) else {
        return Arc::new(FxHashMap::default());
    };
    if snapshot.paths.is_empty() {
        return Arc::new(FxHashMap::default());
    }

    #[derive(Default)]
    struct RootAcc {
        has_designer_header: bool,
        has_edt_header: bool,
        designer: FxHashMap<String, Vec<vfs::FileId>>,
        edt: FxHashMap<String, Vec<vfs::FileId>>,
    }

    let mut roots: Vec<RootAcc> = (0..snapshot.paths.len()).map(|_| RootAcc::default()).collect();
    let source = meta_root.root(db);
    let file_set = source.file_set();

    for id in source.iter() {
        let Some(path) = file_set.path_for_file(&id) else {
            continue;
        };
        let as_path = path.as_path();
        if !may_be_header_or_subsystem(as_path) {
            continue;
        }
        let Some(owner_idx) = snapshot.owner_of_path(as_path) else {
            continue;
        };
        if snapshot.is_external(owner_idx) {
            continue;
        }
        let configured = &snapshot.paths[owner_idx].1;
        let canonical = snapshot
            .canonical_paths
            .get(owner_idx)
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(configured);
        let Some(relative) = strip_winning_root_prefix(as_path, configured, canonical) else {
            continue;
        };
        let acc = &mut roots[owner_idx];

        let mut comps = relative.iter().map(|part| part.to_str());
        match (comps.next(), comps.next(), comps.next()) {
            (Some(Some(first)), None, None)
                if first.eq_ignore_ascii_case(
                    bsl_conventions::ConventionalName::ConfigurationXml.canonical(),
                ) =>
            {
                acc.has_designer_header = true;
                continue;
            }
            (Some(Some(first)), Some(Some(second)), None)
                if first.eq_ignore_ascii_case(
                    bsl_conventions::ConventionalName::Configuration.canonical(),
                ) && second.eq_ignore_ascii_case(
                    bsl_conventions::ConventionalName::ConfigurationMdo.canonical(),
                ) =>
            {
                acc.has_edt_header = true;
                continue;
            }
            _ => {}
        }

        if let Some((is_edt, leaf_key)) = classify_subsystem_rel_path(relative) {
            let target = if is_edt { &mut acc.edt } else { &mut acc.designer };
            target.entry(leaf_key).or_default().push(id);
        }
    }

    let mut by_root = FxHashMap::with_capacity_and_hasher(snapshot.paths.len(), Default::default());
    for (idx, acc) in roots.into_iter().enumerate() {
        if snapshot.is_external(idx) {
            continue;
        }
        let configured = snapshot.paths[idx].1.clone();
        let canonical = snapshot
            .canonical_paths
            .get(idx)
            .filter(|p| !p.as_os_str().is_empty())
            .cloned()
            .unwrap_or_else(|| configured.clone());
        let by_leaf =
            if acc.has_designer_header || !acc.has_edt_header { acc.designer } else { acc.edt };
        let key = canonicalize_configuration_path(&configured.to_string_lossy());
        by_root.insert(key, Arc::new(RootSubsystemIndex { configured, canonical, by_leaf }));
    }
    Arc::new(by_root)
}

/// Match `relative` against the subsystem chain `names` for either Designer
/// (`Subsystems/P/.../Subsystems/L.xml`) or EDT (`Subsystems/P/.../Subsystems/L/L.mdo`),
/// returning the same `(name_miss, svc_miss)` tie-breaker tuple as
/// `bsl_metadata::source_layout::resolve_subsystem_in`. Rejects any non-UTF-8 segment.
fn score_subsystem_rel_path(relative: &Path, names: &[&str]) -> Option<(Vec<bool>, Vec<bool>)> {
    let parts: Vec<&str> = relative.iter().map(|p| p.to_str()).collect::<Option<Vec<_>>>()?;
    let k = names.len();
    if k == 0 {
        return None;
    }

    if parts.len() == 2 * k {
        // Designer: Subsystems/<P0>/.../Subsystems/<Leaf>.xml
        let leaf_file = Path::new(parts[2 * k - 1]);
        let ext = leaf_file.extension()?.to_str()?;
        if !ext.eq_ignore_ascii_case(bsl_conventions::XML_EXTENSION) {
            return None;
        }
        let stem = leaf_file.file_stem()?.to_str()?;
        let mut name_miss = Vec::with_capacity(k);
        let mut svc_miss = Vec::with_capacity(k + 1);
        for (i, &expected) in names.iter().enumerate() {
            let col = parts[2 * i];
            if !col.eq_ignore_ascii_case("Subsystems") {
                return None;
            }
            svc_miss.push(col != "Subsystems");
            let actual = if i + 1 == k { stem } else { parts[2 * i + 1] };
            if !stdx::unicode::eq_ignore_case_nfc(actual, expected) {
                return None;
            }
            name_miss.push(actual != expected);
        }
        svc_miss.push(ext != bsl_conventions::XML_EXTENSION);
        return Some((name_miss, svc_miss));
    }

    if parts.len() == 2 * k + 1 {
        // EDT: Subsystems/<P0>/.../Subsystems/<Leaf>/<Leaf>.mdo
        let leaf_file = Path::new(parts[2 * k]);
        let ext = leaf_file.extension()?.to_str()?;
        if !ext.eq_ignore_ascii_case(bsl_conventions::MDO_EXTENSION) {
            return None;
        }
        let stem = leaf_file.file_stem()?.to_str()?;
        let leaf_dir = parts[2 * k - 1];
        if !stdx::unicode::eq_nfc(stem, leaf_dir) {
            return None;
        }
        let mut name_miss = Vec::with_capacity(k);
        let mut svc_miss = Vec::with_capacity(k + 1);
        for (i, &expected) in names.iter().enumerate() {
            let col = parts[2 * i];
            if !col.eq_ignore_ascii_case("Subsystems") {
                return None;
            }
            svc_miss.push(col != "Subsystems");
            let actual = parts[2 * i + 1];
            if !stdx::unicode::eq_ignore_case_nfc(actual, expected) {
                return None;
            }
            name_miss.push(actual != expected);
        }
        svc_miss.push(ext != bsl_conventions::MDO_EXTENSION);
        return Some((name_miss, svc_miss));
    }

    None
}

fn resolve_subsystem_id_from_index(
    db: &crate::RootDatabaseImpl,
    root_index: &RootSubsystemIndex,
    source: base_db::SourceRootInput,
    names: &[&str],
) -> Option<vfs::FileId> {
    let leaf = *names.last()?;
    let candidates = root_index.by_leaf.get(&leaf_bucket_key(leaf))?;

    let source_root = source.root(db);
    let file_set = source_root.file_set();
    let mut best: Option<(Vec<bool>, Vec<bool>, PathBuf, vfs::FileId)> = None;

    for &file_id in candidates {
        if db.file_is_unread(file_id) || source_root.is_detached(file_id) {
            continue;
        }
        let Some(vfs_path) = file_set.path_for_file(&file_id) else {
            continue;
        };
        let as_path = vfs_path.as_path();
        let Some(relative) =
            strip_winning_root_prefix(as_path, &root_index.configured, &root_index.canonical)
        else {
            continue;
        };
        let Some((name_miss, svc_miss)) = score_subsystem_rel_path(relative, names) else {
            continue;
        };
        let candidate = (name_miss, svc_miss, as_path.to_path_buf(), file_id);
        if best
            .as_ref()
            .is_none_or(|cur| (&candidate.0, &candidate.1, &candidate.2) < (&cur.0, &cur.1, &cur.2))
        {
            best = Some(candidate);
        }
    }

    best.map(|(_, _, _, id)| id)
}

/// `name` is `Parent.Subsystem.Child` for a nested subsystem; the letter case of every part
/// is free, as in [`super::resolve_read_object_in_root`].
pub fn resolve_subsystem_in_root(
    db: &crate::RootDatabaseImpl,
    root: &str,
    name: &str,
) -> Option<Arc<bsl_metadata::Subsystem>> {
    let parts: Vec<_> = name.split('.').collect();
    if parts.len().is_multiple_of(2)
        || parts.iter().step_by(2).any(|part| part.is_empty() || part.contains(['/', '\\']))
        || !parts.iter().skip(1).step_by(2).all(|part| part.eq_ignore_ascii_case("Subsystem"))
    {
        return None;
    }
    let source = db.try_source_root_input(base_db::METADATA_SOURCE_ROOT)?;
    let root_path = Path::new(root);
    let names: Vec<&str> = parts.iter().step_by(2).copied().collect();

    let all = workspace_subsystem_index(db, source);
    let key = canonicalize_configuration_path(root);
    if let Some(root_index) = all.get(&key) {
        let main = resolve_subsystem_id_from_index(db, root_index, source, &names)?;
        return parse_subsystem_query(db, SubsystemFile::new(db, main));
    }

    let active_format = active_root_format_in_metadata_source(db, source, root_path);
    let exact = bsl_metadata::source_layout::subsystem_candidate(root_path, active_format, &names)?;
    let main = resolve_metadata_file_in_root(db, source, exact, |tree| {
        bsl_metadata::source_layout::resolve_subsystem_in(root_path, active_format, &names, tree)
    })?;
    parse_subsystem_query(db, SubsystemFile::new(db, main))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base_db::{SourceRoot, METADATA_SOURCE_ROOT};
    use vfs::{file_set::FileSet, FileId, VfsPath};

    fn subsystem_xml(name: &str, uuid_num: u32) -> String {
        format!(
            "<MetaDataObject><Subsystem uuid='00000000-0000-0000-0000-{uuid_num:012}'><Properties><Name>{name}</Name><Synonym/></Properties><ChildObjects/></Subsystem></MetaDataObject>"
        )
    }

    #[test]
    fn subsystem_lookup_miss_in_extension_does_not_build_snapshot_dir_index_or_ci_scan() {
        let mut db = crate::RootDatabaseImpl::new_with_salsa_events();
        let snap = WorkspaceConfigsSnapshot::from_paths(vec![
            (None, PathBuf::from("/base")),
            (Some("Ext".to_owned()), PathBuf::from("/ext")),
        ]);
        db.set_workspace_configs_snapshot(snap);

        let mut file_set = FileSet::default();
        file_set.insert(FileId(1), VfsPath::new(PathBuf::from("/base/Configuration.xml")));
        file_set.insert(FileId(2), VfsPath::new(PathBuf::from("/base/Subsystems/Торговля.xml")));
        file_set.insert(
            FileId(3),
            VfsPath::new(PathBuf::from("/base/Subsystems/Торговля/Subsystems/Цены.xml")),
        );
        file_set.insert(FileId(4), VfsPath::new(PathBuf::from("/ext/Configuration.xml")));
        db.set_source_root(METADATA_SOURCE_ROOT, SourceRoot::new_metadata(file_set));
        db.set_file_text(FileId(1), "");
        db.set_file_text(FileId(2), &subsystem_xml("Торговля", 1));
        db.set_file_text(FileId(3), &subsystem_xml("Цены", 2));
        db.set_file_text(FileId(4), "");

        db.salsa_events_reset();

        let top = db.resolve_subsystem_across_roots("торговля").unwrap();
        assert_eq!(top.name(), "Торговля");
        let nested = db.resolve_subsystem_across_roots("торговля.subsystem.цены").unwrap();
        assert_eq!(nested.name(), "Цены");
        assert_eq!(nested.address(), "Торговля.Subsystem.Цены");
        assert!(db.resolve_subsystem_across_roots("Несуществующая").is_none());

        assert_eq!(
            db.salsa_family_churn("metadata_snapshot_dir_index_query")
                .map(|(exec, _)| exec)
                .unwrap_or(0),
            0
        );
        assert_eq!(
            db.salsa_family_churn("resolve_vfs_path_ci_scan_query")
                .map(|(exec, _)| exec)
                .unwrap_or(0),
            0
        );

        // Detaching a subsystem removes it from project lookup without leaving stale hits.
        let root = db.source_root_input(METADATA_SOURCE_ROOT).root(&db).clone();
        db.set_source_root(METADATA_SOURCE_ROOT, root.with_detached([FileId(2)]));
        assert!(db.resolve_subsystem_across_roots("торговля").is_none());
    }

    #[test]
    fn subsystem_lookup_ranks_case_variant_dirs_same_leaf_and_skips_unread() {
        let mut db = crate::RootDatabaseImpl::new();
        let snap = WorkspaceConfigsSnapshot::from_paths(vec![(None, PathBuf::from("/base"))]);
        db.set_workspace_configs_snapshot(snap);

        let mut file_set = FileSet::default();
        file_set.insert(
            FileId(1),
            VfsPath::new(PathBuf::from("/base/Subsystems/Operations/Subsystems/Rules.xml")),
        );
        file_set.insert(
            FileId(2),
            VfsPath::new(PathBuf::from("/base/Subsystems/Other/Subsystems/Rules.xml")),
        );
        file_set.insert(
            FileId(3),
            VfsPath::new(PathBuf::from("/base/Subsystems/Operations/Subsystems/rules.xml")),
        );
        file_set.insert(FileId(4), VfsPath::new(PathBuf::from("/base/Subsystems/Goods.xml")));
        file_set.insert(FileId(5), VfsPath::new(PathBuf::from("/base/subsystems/goods.xml")));
        db.set_source_root(METADATA_SOURCE_ROOT, SourceRoot::new_metadata(file_set));
        db.set_file_text(FileId(1), &subsystem_xml("Rules", 10));
        db.set_file_text(FileId(2), &subsystem_xml("Rules", 20));
        db.set_file_text(FileId(3), &subsystem_xml("rules", 30));
        db.set_file_text(FileId(4), &subsystem_xml("Goods", 31));
        db.set_file_text(FileId(5), &subsystem_xml("goods", 32));

        // Exact name wins even when its `subsystems` directory casing differs.
        let goods = resolve_subsystem_in_root(&db, "/base", "goods").unwrap();
        assert_eq!(goods.name(), "goods");
        assert_eq!(goods.uuid.unwrap().to_string(), "00000000-0000-0000-0000-000000000032");

        // Exact case beats lowercase variant.
        let ops = resolve_subsystem_in_root(&db, "/base", "Operations.Subsystem.Rules").unwrap();
        assert_eq!(ops.uuid.unwrap().to_string(), "00000000-0000-0000-0000-000000000010");

        let other = resolve_subsystem_in_root(&db, "/base", "Other.Subsystem.Rules").unwrap();
        assert_eq!(other.uuid.unwrap().to_string(), "00000000-0000-0000-0000-000000000020");

        // Bare leaf must not match nested subsystem.
        assert!(resolve_subsystem_in_root(&db, "/base", "Rules").is_none());

        // Marking exact-case file unreadable falls back to readable case-variant.
        db.set_file_unreadable(FileId(1));
        let fallback =
            resolve_subsystem_in_root(&db, "/base", "Operations.Subsystem.Rules").unwrap();
        assert_eq!(fallback.uuid.unwrap().to_string(), "00000000-0000-0000-0000-000000000030");
    }

    #[test]
    fn subsystem_lookup_handles_edt_canonical_root_and_preserves_full_address() {
        let mut db = crate::RootDatabaseImpl::new_with_salsa_events();
        let mut snap = WorkspaceConfigsSnapshot::from_paths(vec![(None, PathBuf::from("/alias"))]);
        snap.canonical_paths[0] = PathBuf::from("/real");
        db.set_workspace_configs_snapshot(snap);

        let mut file_set = FileSet::default();
        file_set.insert(
            FileId(1),
            VfsPath::new(PathBuf::from("/real/Configuration/Configuration.mdo")),
        );
        file_set.insert(
            FileId(2),
            VfsPath::new(PathBuf::from("/real/Subsystems/Торговля/Subsystems/Цены/Цены.mdo")),
        );
        db.set_source_root(METADATA_SOURCE_ROOT, SourceRoot::new_metadata(file_set));
        db.set_file_text(FileId(1), "");
        db.set_file_text(
            FileId(2),
            r#"<mdclass:Subsystem xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Цены</name></mdclass:Subsystem>"#,
        );

        db.salsa_events_reset();
        let found = resolve_subsystem_in_root(&db, "/alias", "Торговля.Subsystem.Цены").unwrap();
        assert_eq!(found.name(), "Цены");
        assert_eq!(found.address(), "Торговля.Subsystem.Цены");
        assert_eq!(found.parent.as_deref(), Some("Торговля"));
        assert_eq!(
            db.salsa_family_churn("metadata_snapshot_dir_index_query")
                .map(|(exec, _)| exec)
                .unwrap_or(0),
            0
        );
        assert_eq!(
            db.salsa_family_churn("resolve_vfs_path_ci_scan_query")
                .map(|(exec, _)| exec)
                .unwrap_or(0),
            0
        );
    }

    #[test]
    fn subsystem_lookup_matches_greek_final_sigma_case_variant() {
        let mut db = crate::RootDatabaseImpl::new();
        let snap = WorkspaceConfigsSnapshot::from_paths(vec![(None, PathBuf::from("/base"))]);
        db.set_workspace_configs_snapshot(snap);

        let mut file_set = FileSet::default();
        file_set.insert(FileId(1), VfsPath::new(PathBuf::from("/base/Subsystems/ΟΔΟΣ.xml")));
        db.set_source_root(METADATA_SOURCE_ROOT, SourceRoot::new_metadata(file_set));
        db.set_file_text(FileId(1), &subsystem_xml("ΟΔΟΣ", 1));

        let found = resolve_subsystem_in_root(&db, "/base", "οδοσ").unwrap();
        assert_eq!(found.name(), "ΟΔΟΣ");
    }

    #[cfg(unix)]
    #[test]
    fn score_subsystem_rel_path_rejects_non_utf8_segments() {
        use std::os::unix::ffi::OsStrExt;
        let path = Path::new(std::ffi::OsStr::from_bytes(
            b"Subsystems/\xff/Subsystems/\xfe/Subsystems/Rules.xml",
        ));
        assert!(score_subsystem_rel_path(path, &["Subsystems", "Rules"]).is_none());
        assert!(classify_subsystem_rel_path(path).is_none());
    }
}
