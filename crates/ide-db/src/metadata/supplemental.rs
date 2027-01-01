//! Lightweight per-root supplemental structure listings (`ReadObject`s and
//! `ExternalDataSource`s for `metadata tree` / `metadata info` and name lookup, plus
//! file-name-listed collections for name lookup) and point-lookup helpers.
//!
//! Kept in its own submodule to avoid growing `metadata.rs` / `database.rs` monoliths and
//! to compute all roots in one O(N) pass over `METADATA_SOURCE_ROOT` without reading
//! per-file `unreadable` flags for unrelated files.

use std::path::Path;
use std::sync::Arc;

use base_db::SourceDatabase as _;
use bsl_metadata::mdo_collections::{self, MdoCollectionInfo};
use bsl_metadata::read_object::ReadObjectKind;
use bsl_metadata::MdoType;
use rustc_hash::FxHashMap;
use stdx::case::CaseExt;

use super::{
    canonicalize_configuration_path, parse_common_module_query, parse_read_object_query,
    parse_subsystem_query, CommonModuleFile, ReadObjectFile, SubsystemFile, WorkspaceConfigsInput,
};

/// One discovered read-object descriptor (`FunctionalOption`, `CommonCommand`, `CommonPicture`)
/// in a config root, derived from `METADATA_SOURCE_ROOT` paths without parsing XML.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ReadObjectEntry {
    pub kind: ReadObjectKind,
    pub name: String,
    pub main: vfs::FileId,
}

/// One discovered external data source descriptor in a config root, derived from
/// `METADATA_SOURCE_ROOT` paths without parsing XML.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ExternalDataSourceEntry {
    pub name: String,
    pub main: vfs::FileId,
}

/// One object of a collection that has no listing but its file names (`StyleItems`,
/// `XDTOPackages`, …).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct CollectionObjectEntry {
    pub collection: &'static MdoCollectionInfo,
    pub name: String,
    pub main: vfs::FileId,
}

/// Supplemental per-root structure listing derived from `METADATA_SOURCE_ROOT` paths without
/// parsing XML: configuration header file, read objects, external data sources and other
/// collections not carried by `MetadataListingInput`.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct RootSupplementalListing {
    pub header_file: Option<vfs::FileId>,
    pub read_objects: Vec<ReadObjectEntry>,
    pub external_data_sources: Vec<ExternalDataSourceEntry>,
    pub collection_objects: Vec<CollectionObjectEntry>,
}

impl RootSupplementalListing {
    /// Every object listed here: its collection, its name and the file that declares it.
    pub fn objects(
        &self,
    ) -> impl Iterator<Item = (&'static MdoCollectionInfo, &str, vfs::FileId)> + '_ {
        let read_objects = self.read_objects.iter().filter_map(|entry| {
            let collection = mdo_collections::by_xml_dir_exact(entry.kind.collection())?;
            Some((collection, entry.name.as_str(), entry.main))
        });
        let sources = mdo_collections::for_mdo_type(MdoType::ExternalDataSource);
        read_objects
            .chain(
                self.external_data_sources
                    .iter()
                    .map(move |entry| (sources, entry.name.as_str(), entry.main)),
            )
            .chain(
                self.collection_objects
                    .iter()
                    .map(|entry| (entry.collection, entry.name.as_str(), entry.main)),
            )
    }
}

fn workspace_supplemental_listings_heap(
    v: &Arc<FxHashMap<String, Arc<RootSupplementalListing>>>,
) -> usize {
    let mut bytes = stdx::heap::map_table_bytes::<String, Arc<RootSupplementalListing>>(v.len());
    for (key, listing) in v.iter() {
        bytes += key.capacity();
        bytes += stdx::heap::vec_bytes::<ReadObjectEntry>(listing.read_objects.capacity());
        bytes += listing.read_objects.iter().map(|e| e.name.capacity()).sum::<usize>();
        bytes += stdx::heap::vec_bytes::<ExternalDataSourceEntry>(
            listing.external_data_sources.capacity(),
        );
        bytes += listing.external_data_sources.iter().map(|e| e.name.capacity()).sum::<usize>();
        bytes +=
            stdx::heap::vec_bytes::<CollectionObjectEntry>(listing.collection_objects.capacity());
        bytes += listing.collection_objects.iter().map(|e| e.name.capacity()).sum::<usize>();
    }
    bytes
}

fn is_supplemental_collection(segment: &str) -> bool {
    ReadObjectKind::parse(segment).is_some()
        || segment.eq_ignore_ascii_case("ExternalDataSources")
        || stdx::case::eq_ignore_case(segment, "ВнешниеИсточникиДанных")
        || mdo_collections::listed_by_file_names(segment).is_some()
}

/// O(1) trailing-component pre-filter so non-header, non-supplemental files skip root matching.
fn may_be_header_or_supplemental(path: &Path) -> bool {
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
            .is_some_and(is_supplemental_collection);
    }
    if bsl_conventions::has_extension(path, bsl_conventions::MDO_EXTENSION) {
        return path
            .parent()
            .and_then(Path::parent)
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .is_some_and(is_supplemental_collection);
    }
    false
}

/// Strip whichever of `configured` or `canonical` matched with the longest prefix length,
/// staying aligned with `WorkspaceConfigsSnapshot::owner_of_path`.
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

fn push_supplemental_entry(
    target: &mut RootSupplementalListing,
    first: &str,
    stem: &str,
    id: vfs::FileId,
) {
    let name = stdx::unicode::normalize_nfc(stem).into_owned();
    if let Some(kind) = ReadObjectKind::parse(first) {
        target.read_objects.push(ReadObjectEntry { kind, name, main: id });
    } else if first.eq_ignore_ascii_case("ExternalDataSources")
        || stdx::case::eq_ignore_case(first, "ВнешниеИсточникиДанных")
    {
        target.external_data_sources.push(ExternalDataSourceEntry { name, main: id });
    } else if let Some(collection) = mdo_collections::listed_by_file_names(first) {
        target.collection_objects.push(CollectionObjectEntry { collection, name, main: id });
    }
}

/// Scan `METADATA_SOURCE_ROOT` once for all non-external configured roots and collect their
/// supplemental entries by path alone. Detects Designer vs
/// EDT headers in the same pass (zero `resolve_vfs_path_ci` scans), matches root ownership via
/// `WorkspaceConfigsSnapshot::owner_of_path`, and does not read per-file `unreadable` flags.
#[salsa::tracked(heap_size = workspace_supplemental_listings_heap, returns(clone))]
fn workspace_supplemental_listings(
    db: &dyn crate::RootDatabase,
    meta_root: base_db::SourceRootInput,
) -> Arc<FxHashMap<String, Arc<RootSupplementalListing>>> {
    let _span = tracing::info_span!("workspace_supplemental_listings").entered();
    let Some(snapshot) = WorkspaceConfigsInput::try_get(db).map(|input| input.snapshot(db)) else {
        return Arc::new(FxHashMap::default());
    };
    if snapshot.paths.is_empty() {
        return Arc::new(FxHashMap::default());
    }

    #[derive(Default)]
    struct RootAcc {
        designer_header: Option<vfs::FileId>,
        edt_header: Option<vfs::FileId>,
        designer: RootSupplementalListing,
        edt: RootSupplementalListing,
    }

    let mut roots: Vec<RootAcc> = (0..snapshot.paths.len()).map(|_| RootAcc::default()).collect();

    let source = meta_root.root(db);
    let file_set = source.file_set();
    for id in source.iter() {
        let Some(path) = file_set.path_for_file(&id) else {
            continue;
        };
        let as_path = path.as_path();
        if !may_be_header_or_supplemental(as_path) {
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

        let mut comps = relative.iter().filter_map(|part| part.to_str());
        match (comps.next(), comps.next(), comps.next()) {
            (Some(first), None, None)
                if first.eq_ignore_ascii_case(
                    bsl_conventions::ConventionalName::ConfigurationXml.canonical(),
                ) =>
            {
                acc.designer_header.get_or_insert(id);
                continue;
            }
            (Some(first), Some(second), None)
                if first.eq_ignore_ascii_case(
                    bsl_conventions::ConventionalName::Configuration.canonical(),
                ) && second.eq_ignore_ascii_case(
                    bsl_conventions::ConventionalName::ConfigurationMdo.canonical(),
                ) =>
            {
                acc.edt_header.get_or_insert(id);
                continue;
            }
            _ => {}
        }

        let Some(first) = relative.iter().next().and_then(|part| part.to_str()) else {
            continue;
        };
        let Some(stem) = as_path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if bsl_metadata::source_layout::matches_read_object_rel_path(
            relative,
            bsl_metadata::SourceFormat::Designer,
        ) {
            push_supplemental_entry(&mut acc.designer, first, stem, id);
        } else if bsl_metadata::source_layout::matches_read_object_rel_path(
            relative,
            bsl_metadata::SourceFormat::Edt,
        ) {
            push_supplemental_entry(&mut acc.edt, first, stem, id);
        }
    }

    let mut by_root = FxHashMap::with_capacity_and_hasher(snapshot.paths.len(), Default::default());
    for (idx, acc) in roots.into_iter().enumerate() {
        if snapshot.is_external(idx) {
            continue;
        }
        let (header_file, mut chosen) = if let Some(header) = acc.designer_header {
            (Some(header), acc.designer)
        } else if let Some(header) = acc.edt_header {
            (Some(header), acc.edt)
        } else {
            (None, acc.designer)
        };
        chosen.header_file = header_file;
        chosen.read_objects.sort_by(|a, b| {
            (a.kind.english_name(), a.name.fold_lower(), a.main).cmp(&(
                b.kind.english_name(),
                b.name.fold_lower(),
                b.main,
            ))
        });
        chosen.external_data_sources.sort_by(|a, b| {
            (a.name.fold_lower(), &a.name, a.main).cmp(&(b.name.fold_lower(), &b.name, b.main))
        });
        chosen.collection_objects.sort_by(|a, b| {
            (a.collection.xml_dir, a.name.fold_lower(), &a.name, a.main).cmp(&(
                b.collection.xml_dir,
                b.name.fold_lower(),
                &b.name,
                b.main,
            ))
        });
        let key = canonicalize_configuration_path(&snapshot.paths[idx].1.to_string_lossy());
        by_root.insert(key, Arc::new(chosen));
    }
    Arc::new(by_root)
}

fn configuration_header_heap(v: &Option<Arc<bsl_metadata::Configuration>>) -> usize {
    v.as_ref().map_or(0, |cfg| std::mem::size_of_val(cfg.as_ref()))
}

#[salsa::tracked(eviction(policy = sieve, capacity = 128), heap_size = configuration_header_heap, returns(clone))]
fn parse_configuration_header_query(
    db: &dyn base_db::SourceDatabase,
    file: base_db::FileIdInput<'_>,
) -> Option<Arc<bsl_metadata::Configuration>> {
    let main = file.file_id(db);
    if db.file_is_unread(main) {
        return None;
    }
    bsl_metadata::Configuration::from_xml_str(db.file_text_ref(main)).ok().map(Arc::new)
}

fn object_belonging_heap(v: &Option<(String, bsl_metadata::ObjectBelonging)>) -> usize {
    v.as_ref().map_or(0, |(tag, _)| tag.capacity())
}

#[salsa::tracked(eviction(policy = sieve, capacity = 8192), heap_size = object_belonging_heap, returns(clone))]
fn parse_object_belonging_query(
    db: &dyn base_db::SourceDatabase,
    file: base_db::FileIdInput<'_>,
) -> Option<(String, bsl_metadata::ObjectBelonging)> {
    let main = file.file_id(db);
    if db.file_is_unread(main) {
        return None;
    }
    bsl_metadata::xml_parser::parse_object_belonging_from_xml(db.file_text_ref(main))
}

impl crate::RootDatabaseImpl {
    /// Supplemental structure listing ([`RootSupplementalListing`]) for `root`, derived from `METADATA_SOURCE_ROOT` paths without parsing XML.
    pub fn root_supplemental_listing(&self, root: &Path) -> Arc<RootSupplementalListing> {
        let Some(meta_root) = self.try_source_root_input(base_db::METADATA_SOURCE_ROOT) else {
            return Arc::new(RootSupplementalListing::default());
        };
        let key = canonicalize_configuration_path(&root.to_string_lossy());
        let all = workspace_supplemental_listings(self, meta_root);
        all.get(&key).cloned().unwrap_or_else(|| Arc::new(RootSupplementalListing::default()))
    }

    /// Parse one configuration header (`Configuration.xml` or `Configuration.mdo`) directly by
    /// its `METADATA_SOURCE_ROOT` FileId without scanning VFS paths.
    pub fn parse_configuration_header_by_file(
        &self,
        main: vfs::FileId,
    ) -> Option<Arc<bsl_metadata::Configuration>> {
        if self.file_is_unread(main) {
            return None;
        }
        parse_configuration_header_query(self, base_db::FileIdInput::new(self, main))
    }

    /// Resolve `ObjectBelonging` directly from one descriptor file when its root element matches
    /// `expected_tag`, without reading predefined sidecars or common attributes.
    pub fn parse_object_belonging_by_file(
        &self,
        main: vfs::FileId,
        expected_tag: &str,
    ) -> Option<bsl_metadata::ObjectBelonging> {
        if self.file_is_unread(main) {
            return None;
        }
        let (tag, belonging) =
            parse_object_belonging_query(self, base_db::FileIdInput::new(self, main))?;
        (tag == expected_tag).then_some(belonging)
    }

    /// Parse one common module descriptor by its `METADATA_SOURCE_ROOT` FileId.
    pub fn parse_common_module_by_file(
        &self,
        main: vfs::FileId,
    ) -> Option<Arc<bsl_metadata::CommonModule>> {
        if self.file_is_unread(main) {
            return None;
        }
        parse_common_module_query(self, CommonModuleFile::new(self, main))
    }

    /// Parse one subsystem descriptor by its `METADATA_SOURCE_ROOT` FileId.
    pub fn parse_subsystem_by_file(
        &self,
        main: vfs::FileId,
    ) -> Option<Arc<bsl_metadata::Subsystem>> {
        if self.file_is_unread(main) {
            return None;
        }
        parse_subsystem_query(self, SubsystemFile::new(self, main))
    }

    /// Parse one read-object descriptor by kind and `METADATA_SOURCE_ROOT` FileId.
    pub fn parse_read_object_by_file(
        &self,
        kind: ReadObjectKind,
        main: vfs::FileId,
    ) -> Option<Arc<bsl_metadata::read_object::ReadObject>> {
        if self.file_is_unread(main) {
            return None;
        }
        parse_read_object_query(self, ReadObjectFile::new(self, kind, main))
    }

    /// Derive a subsystem's qualified address (`Parent.Subsystem.Child`) from its enrolled path
    /// under `root` without parsing its XML.
    pub fn subsystem_address_for_file(&self, root: &Path, main: vfs::FileId) -> Option<String> {
        let meta_root = self.try_source_root_input(base_db::METADATA_SOURCE_ROOT)?;
        let path = meta_root.root(self).file_set().path_for_file(&main)?;
        let as_path = path.as_path();
        if let Some(addr) = bsl_metadata::subsystem_address_from_path(root, as_path) {
            return Some(addr);
        }
        let snapshot = self.workspace_configs_snapshot();
        snapshot.paths.iter().enumerate().find_map(|(idx, (_, cfg))| {
            (cfg == root).then(|| {
                snapshot
                    .canonical_paths
                    .get(idx)
                    .filter(|p| !p.as_os_str().is_empty())
                    .and_then(|canon| bsl_metadata::subsystem_address_from_path(canon, as_path))
            })?
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::WorkspaceConfigsSnapshot;
    use base_db::{SourceRoot, METADATA_SOURCE_ROOT};
    use std::path::PathBuf;
    use vfs::{file_set::FileSet, FileId, VfsPath};

    #[test]
    fn supplemental_listing_detects_edt_format_via_canonical_root_path() {
        let mut db = crate::RootDatabaseImpl::new();
        let mut snap = WorkspaceConfigsSnapshot::from_paths(vec![(None, PathBuf::from("/alias"))]);
        snap.canonical_paths[0] = PathBuf::from("/real");
        db.set_workspace_configs_snapshot(snap);

        let mut file_set = FileSet::default();
        file_set.insert(
            FileId(1),
            VfsPath::new(PathBuf::from("/real/Configuration/Configuration.mdo")),
        );
        file_set
            .insert(FileId(2), VfsPath::new(PathBuf::from("/real/CommonPictures/Logo/Logo.mdo")));
        db.set_source_root(METADATA_SOURCE_ROOT, SourceRoot::new_metadata(file_set));
        db.set_file_text(FileId(1), "");
        db.set_file_text(FileId(2), "");

        let listing = db.root_supplemental_listing(Path::new("/alias"));
        assert_eq!(listing.read_objects.len(), 1);
        assert_eq!(listing.read_objects[0].kind, ReadObjectKind::CommonPicture);
        assert_eq!(listing.read_objects[0].name, "Logo");
    }

    #[test]
    fn toggling_unrelated_file_unreadable_does_not_recompute_supplemental_listing() {
        let mut db = crate::RootDatabaseImpl::new_with_salsa_events();
        let snap = WorkspaceConfigsSnapshot::from_paths(vec![
            (None, PathBuf::from("/base")),
            (Some("Ext".to_owned()), PathBuf::from("/ext")),
        ]);
        db.set_workspace_configs_snapshot(snap);

        let mut file_set = FileSet::default();
        file_set.insert(FileId(1), VfsPath::new(PathBuf::from("/base/Configuration.xml")));
        file_set.insert(FileId(2), VfsPath::new(PathBuf::from("/base/Catalogs/Items.xml")));
        file_set.insert(FileId(3), VfsPath::new(PathBuf::from("/base/CommonCommands/Open.xml")));
        file_set.insert(FileId(4), VfsPath::new(PathBuf::from("/ext/Configuration.xml")));
        db.set_source_root(METADATA_SOURCE_ROOT, SourceRoot::new_metadata(file_set));
        for id in [FileId(1), FileId(2), FileId(3), FileId(4)] {
            db.set_file_text(id, "");
        }

        let _ = db.root_supplemental_listing(Path::new("/base"));
        let _ = db.root_supplemental_listing(Path::new("/ext"));
        db.salsa_events_reset();

        // Toggling availability of an unrelated Catalog must not invalidate the supplemental scan.
        db.set_file_unreadable(FileId(2));
        let base_listing = db.root_supplemental_listing(Path::new("/base"));
        let _ = db.root_supplemental_listing(Path::new("/ext"));
        assert_eq!(base_listing.read_objects.len(), 1);
        assert_eq!(
            db.salsa_family_churn("workspace_supplemental_listings")
                .map(|(exec, _)| exec)
                .unwrap_or(0),
            0
        );
    }

    #[test]
    fn supplemental_listing_runs_zero_ci_scans_with_external_roots() {
        let mut db = crate::RootDatabaseImpl::new_with_salsa_events();
        let mut snap = WorkspaceConfigsSnapshot::from_paths(vec![
            (None, PathBuf::from("/base")),
            (Some("E1".to_owned()), PathBuf::from("/e1")),
            (Some("E2".to_owned()), PathBuf::from("/e2")),
            (Some("E3".to_owned()), PathBuf::from("/e3")),
        ]);
        snap.canonical_paths = snap.paths.iter().map(|(_, p)| p.clone()).collect();
        snap.kinds[1..].fill(crate::metadata::RootKind::External(
            bsl_metadata::ExternalObjectKind::DataProcessor,
        ));
        db.set_workspace_configs_snapshot(snap);

        let mut file_set = FileSet::default();
        file_set.insert(FileId(1), VfsPath::new(PathBuf::from("/base/Configuration.xml")));
        file_set.insert(FileId(2), VfsPath::new(PathBuf::from("/base/CommonCommands/Open.xml")));
        file_set.insert(FileId(3), VfsPath::new(PathBuf::from("/e1/A.xml")));
        file_set.insert(FileId(4), VfsPath::new(PathBuf::from("/e2/B.xml")));
        file_set.insert(FileId(5), VfsPath::new(PathBuf::from("/e3/C.xml")));
        db.set_source_root(METADATA_SOURCE_ROOT, SourceRoot::new_metadata(file_set));
        for id in [FileId(1), FileId(2), FileId(3), FileId(4), FileId(5)] {
            db.set_file_text(id, "");
        }

        db.salsa_events_reset();
        let listing = db.root_supplemental_listing(Path::new("/base"));
        assert_eq!(listing.read_objects.len(), 1);
        assert_eq!(
            db.salsa_family_churn("resolve_vfs_path_ci_scan_query")
                .map(|(exec, _)| exec)
                .unwrap_or(0),
            0
        );
    }

    #[test]
    fn supplemental_listing_picks_deepest_matching_prefix_over_unmatched_canonical() {
        let mut db = crate::RootDatabaseImpl::new();
        let mut snap = WorkspaceConfigsSnapshot::from_paths(vec![
            (None, PathBuf::from("/ws")),
            (Some("Ext".to_owned()), PathBuf::from("/ws/ext")),
        ]);
        snap.canonical_paths = vec![PathBuf::from("/real/deep/base"), PathBuf::from("/ext")];
        assert_eq!(snap.owner_of_path(Path::new("/ws/ext/CommonCommands/Open.xml")), Some(1));
        db.set_workspace_configs_snapshot(snap);

        let mut file_set = FileSet::default();
        file_set.insert(FileId(1), VfsPath::new(PathBuf::from("/ws/Configuration.xml")));
        file_set.insert(FileId(2), VfsPath::new(PathBuf::from("/ws/ext/Configuration.xml")));
        file_set.insert(FileId(3), VfsPath::new(PathBuf::from("/ws/ext/CommonCommands/Open.xml")));
        db.set_source_root(METADATA_SOURCE_ROOT, SourceRoot::new_metadata(file_set));
        for id in [FileId(1), FileId(2), FileId(3)] {
            db.set_file_text(id, "");
        }

        let ext = db.root_supplemental_listing(Path::new("/ws/ext"));
        assert_eq!(ext.read_objects.len(), 1);
        assert_eq!(ext.read_objects[0].name, "Open");
        assert!(db.root_supplemental_listing(Path::new("/ws")).read_objects.is_empty());
    }
}
