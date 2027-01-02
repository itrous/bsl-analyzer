use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::{
    active_file_in_root, config_index, find_common_module_by_path, find_http_service_by_path,
    find_integration_service_by_path, find_web_service_by_path, get_module_type_from_uri,
    heap_estimate, inspection, parse_module_path, resolve_http_service,
    resolve_integration_service, resolve_register, resolve_web_service, service_object_name,
    MetadataListingInput, ModuleCollection, WorkspaceConfigsInput,
};

#[salsa::tracked(heap_size = heap_estimate::edt_owner_children_heap, returns(clone))]
fn parse_edt_owner_children_query<'db>(
    db: &'db dyn base_db::SourceDatabase,
    owner_file: base_db::FileIdInput<'db>,
) -> Option<Arc<bsl_metadata::xml_parser::EdtOwnerChildren>> {
    let fid = owner_file.file_id(db);
    let path = db.try_source_root_input(base_db::METADATA_SOURCE_ROOT).and_then(|root| {
        root.root(db).file_set().path_for_file(&fid).map(|p| p.as_path().to_path_buf())
    });
    let text = match path.as_deref() {
        Some(path) => read_tracked_metadata_file(db, fid, path, true).ok()?,
        None => {
            if db.file_is_unread(fid) {
                return None;
            }
            db.file_text_ref(fid).to_string()
        }
    };
    bsl_metadata::xml_parser::parse_edt_owner_children_xml(&text).ok().map(Arc::new)
}

fn resolve_edt_owner_children(
    db: &dyn crate::RootDatabase,
    listing: MetadataListingInput,
    file_path: &Path,
    collection: &str,
    object_name: &str,
) -> Option<Arc<bsl_metadata::xml_parser::EdtOwnerChildren>> {
    let expected_owner_dir = file_path.parent()?.parent()?.parent()?;
    let mdo_type = bsl_metadata::module_path::collection_directory(collection).or_else(|| {
        db.external_root_of_path(file_path).map(|(_, _, kind)| kind.mdo_type()).or_else(|| {
            bsl_metadata::external_object::external_collection_kind(collection)
                .map(bsl_metadata::ExternalObjectKind::mdo_type)
        })
    })?;
    let object_name = stdx::unicode::normalize_nfc(object_name);
    let owner_file = config_index(db, listing).lookup(mdo_type, &object_name)?.main;
    let meta_root = db.try_source_root_input(base_db::METADATA_SOURCE_ROOT)?;
    let owner_path = meta_root.root(db).file_set().path_for_file(&owner_file)?.as_path();
    let owner_dir = owner_path.parent()?;
    // Only reuse the indexed owner when its descriptor sits in this module's actual
    // owner directory (never hijack a nested/archived duplicate like `archive/Catalogs/C`).
    // In snapshot-only mode, compare strictly through the captured snapshot symlink aliases
    // so live symlink retargeting after capture cannot rebind an existing snapshot.
    let same_dir = if owner_dir == expected_owner_dir {
        true
    } else if db.metadata_snapshot_only() {
        let index = metadata_snapshot_dir_index_query(db, meta_root);
        index.map_to_snapshot(expected_owner_dir).as_ref() == owner_dir
    } else {
        owner_dir
            .canonicalize()
            .ok()
            .zip(expected_owner_dir.canonicalize().ok())
            .is_some_and(|(a, b)| a == b)
    };
    if !same_dir {
        return None;
    }
    parse_edt_owner_children_query(db, base_db::FileIdInput::new(db, owner_file))
}

/// Pre-indexed directory tree over `METADATA_SOURCE_ROOT` + ordinary form binary
/// fingerprints, memoised in Salsa once per snapshot revision so every form/command
/// probe is O(1) instead of scanning the entire `FileSet`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SnapshotDirIndex {
    pub(crate) children: rustc_hash::FxHashMap<PathBuf, Vec<std::ffi::OsString>>,
    pub(crate) dirs: rustc_hash::FxHashSet<PathBuf>,
    binaries: rustc_hash::FxHashSet<PathBuf>,
    /// Canonical target -> logical symlinked directory or file pairs (longest prefix first)
    /// so modules and metadata registered under a physical canonical path still match
    /// entries enrolled through a symlinked directory or file.
    symlink_aliases: Vec<(PathBuf, PathBuf)>,
}

impl SnapshotDirIndex {
    fn build(
        source_root: &base_db::SourceRoot,
        binaries: &[inspection::OrdinaryFormFingerprint],
        symlink_aliases: &[inspection::MetadataSymlinkAlias],
    ) -> Self {
        let mut index = Self::default();
        let mut register_file = |path: &Path| {
            let mut child = path;
            while let Some(parent) = child.parent() {
                if let Some(name) = child.file_name() {
                    index
                        .children
                        .entry(parent.to_path_buf())
                        .or_default()
                        .push(name.to_os_string());
                }
                if !index.dirs.insert(parent.to_path_buf()) {
                    break;
                }
                child = parent;
            }
        };
        let file_set = source_root.file_set();
        for id in source_root.iter() {
            if let Some(p) = file_set.path_for_file(&id).map(vfs::VfsPath::as_path) {
                register_file(p);
            }
        }
        for (p, _) in binaries {
            index.binaries.insert(p.clone());
            register_file(p);
        }
        for names in index.children.values_mut() {
            names.sort();
            names.dedup();
        }
        index.symlink_aliases = symlink_aliases.to_vec();
        index
    }

    pub(crate) fn map_to_snapshot<'a>(&self, path: &'a Path) -> std::borrow::Cow<'a, Path> {
        if self.dirs.contains(path) || self.binaries.contains(path) {
            return std::borrow::Cow::Borrowed(path);
        }
        for (canon, logical) in &self.symlink_aliases {
            if let Ok(rel) = path.strip_prefix(canon) {
                return std::borrow::Cow::Owned(if rel.as_os_str().is_empty() {
                    logical.clone()
                } else {
                    logical.join(rel)
                });
            }
        }
        std::borrow::Cow::Borrowed(path)
    }

    pub(super) fn estimated_heap_size(&self) -> usize {
        self.children
            .iter()
            .map(|(dir, names)| dir.capacity() + names.iter().map(|n| n.capacity()).sum::<usize>())
            .sum::<usize>()
            + self.dirs.iter().map(|p| p.capacity()).sum::<usize>()
            + self.binaries.iter().map(|p| p.capacity()).sum::<usize>()
            + self.symlink_aliases.iter().map(|(c, l)| c.capacity() + l.capacity()).sum::<usize>()
    }
}

#[salsa::tracked(lru = 8, heap_size = heap_estimate::snapshot_dir_index_heap, returns(clone))]
pub(crate) fn metadata_snapshot_dir_index_query(
    db: &dyn crate::RootDatabase,
    meta_root: base_db::SourceRootInput,
) -> Arc<SnapshotDirIndex> {
    let source_root = meta_root.root(db);
    let fingerprints =
        inspection::OrdinaryFormFingerprintsInput::try_get(db).map(|input| input.values(db));
    let aliases =
        inspection::MetadataSymlinkAliasesInput::try_get(db).map(|input| input.values(db));
    Arc::new(SnapshotDirIndex::build(
        source_root,
        fingerprints.as_deref().map_or(&[], Vec::as_slice),
        aliases.as_deref().map_or(&[], Vec::as_slice),
    ))
}

pub(super) struct SnapshotDirTree<'a> {
    pub(super) source_root: &'a base_db::SourceRoot,
    pub(super) index: &'a SnapshotDirIndex,
    pub(super) follow_symlink_aliases: bool,
}

impl SnapshotDirTree<'_> {
    pub(super) fn active_file(&self, path: &Path) -> Option<vfs::FileId> {
        active_file_in_root(self.source_root, path)
    }

    fn map_dir<'a>(&self, path: &'a Path) -> std::borrow::Cow<'a, Path> {
        if self.follow_symlink_aliases {
            self.index.map_to_snapshot(path)
        } else {
            std::borrow::Cow::Borrowed(path)
        }
    }

    fn map_path<'a>(&self, path: &'a Path) -> std::borrow::Cow<'a, Path> {
        if self.active_file(path).is_some() {
            return std::borrow::Cow::Borrowed(path);
        }
        self.map_dir(path)
    }
}

impl bsl_conventions::DirTree for SnapshotDirTree<'_> {
    fn kind_of(&self, path: &Path) -> Option<bsl_conventions::EntryKind> {
        let mapped = self.map_path(path);
        if self.active_file(mapped.as_ref()).is_some()
            || self.index.binaries.contains(mapped.as_ref())
        {
            return Some(bsl_conventions::EntryKind::File);
        }
        if self.index.dirs.contains(mapped.as_ref()) {
            return Some(bsl_conventions::EntryKind::Dir);
        }
        None
    }

    fn child_names(&self, dir: &Path) -> Vec<std::ffi::OsString> {
        let mapped = self.map_dir(dir);
        self.index.children.get(mapped.as_ref()).cloned().unwrap_or_default()
    }

    fn entries(&self, dir: &Path) -> Vec<bsl_conventions::TreeEntry> {
        self.child_names(dir)
            .into_iter()
            .filter_map(|name| {
                let path = dir.join(name);
                let kind = self.kind_of(&path)?;
                Some(bsl_conventions::TreeEntry { path, kind })
            })
            .collect()
    }
}

/// Check whether a managed form's dialog file exists, using the frozen metadata
/// snapshot in prepared worktrees/snapshots and `ScopedFs` otherwise.
pub(crate) fn managed_form_dialog_exists(db: &dyn crate::RootDatabase, module_path: &Path) -> bool {
    if db.metadata_snapshot_only() {
        if let Some(meta_root) = db.try_source_root_input(base_db::METADATA_SOURCE_ROOT) {
            let index = metadata_snapshot_dir_index_query(db, meta_root);
            let tree = SnapshotDirTree {
                source_root: meta_root.root(db),
                index: &index,
                follow_symlink_aliases: true,
            };
            return bsl_metadata::source_layout::managed_form_dialog_exists_in(module_path, &tree);
        }
    }
    let exclusions = WorkspaceConfigsInput::try_get(db)
        .map(|input| input.snapshot(db).source_exclusions.clone())
        .unwrap_or_default();
    let scoped = bsl_metadata::ScopedFs::new(&exclusions);
    bsl_metadata::source_layout::managed_form_dialog_exists_in(module_path, &scoped)
}

/// Read a metadata file enrolled in `METADATA_SOURCE_ROOT` without panicking if the
/// live file on disk became unreadable (e.g. invalid UTF-8) before the watcher refreshed.
///
/// When `verify_disk_revision` is `true` (used by Salsa queries keyed only on `FileIdInput`,
/// like `parse_edt_owner_children_query`), a live disk mismatch against the recorded
/// `file_revision` unwinds `PendingWrite` just like `file_text_ref`. When `false` (used by
/// form/command dialog reads under `module_metadata_query`, which is invalidated via
/// `config_root_revision_for_path` on `EditorView::catch_up_deltas` even without a
/// `METADATA_SOURCE_ROOT` revision refresh), pinned snapshots/worktrees/overlays still go
/// through `file_text_ref` while live unpinned reads register the revision dependency and
/// return the current disk text.
fn read_tracked_metadata_file(
    db: &dyn base_db::SourceDatabase,
    fid: vfs::FileId,
    path: &Path,
    verify_disk_revision: bool,
) -> std::io::Result<String> {
    if db.file_is_unread(fid) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("metadata file unreadable: {}", path.display()),
        ));
    }
    // Delegate to `file_text_ref` only when `base-db` is guaranteed not to panic on a
    // disk read error (in-memory overlay, frozen entry for this fid, or pinned opener).
    // `EditorView` installs a `FrozenFileContentSnapshot` with an empty revision table
    // solely for path aliases, so check `revision(fid)` / `open_text(fid)` explicitly.
    let safe_file_text = db.try_file_text_input(fid).is_some()
        || db.disk_file_opener().is_some()
        || db.frozen_file_content_snapshot().is_some_and(|snap| snap.revision(fid).is_some());
    if safe_file_text {
        return Ok(db.file_text_ref(fid).to_string());
    }
    let want = db.try_file_revision_input(fid).map(|rev| rev.revision(db));
    let text = stdx::read_gate::read_to_string(path)?;
    if verify_disk_revision {
        if let Some(want) = want {
            if base_db::content_revision(&text) != want {
                db.note_disk_drift();
                std::panic::resume_unwind(Box::new(salsa::Cancelled::PendingWrite));
            }
        }
    }
    Ok(text)
}

fn read_metadata_text_from_db(
    db: &dyn crate::RootDatabase,
    path: &Path,
    snapshot_only: bool,
    snapshot_index: Option<&SnapshotDirIndex>,
) -> std::io::Result<String> {
    if let Some(meta_root) = db.try_source_root_input(base_db::METADATA_SOURCE_ROOT) {
        let file_set = meta_root.root(db).file_set();
        let fid =
            file_set.file_for_path(&vfs::VfsPath::new(path.to_path_buf())).copied().or_else(|| {
                if let Some(index) = snapshot_index {
                    let mapped = index.map_to_snapshot(path);
                    if mapped.as_ref() != path {
                        if let Some(id) = file_set
                            .file_for_path(&vfs::VfsPath::new(mapped.to_path_buf()))
                            .copied()
                        {
                            return Some(id);
                        }
                    }
                }
                if snapshot_only {
                    None
                } else {
                    path.canonicalize()
                        .ok()
                        .and_then(|c| file_set.file_for_path(&vfs::VfsPath::new(c)).copied())
                }
            });
        if let Some(fid) = fid {
            return read_tracked_metadata_file(db, fid, path, false);
        }
        if snapshot_only {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("not in metadata snapshot: {}", path.display()),
            ));
        }
    }
    stdx::read_gate::read_to_string(path)
}

#[allow(clippy::type_complexity, reason = "borrowed reader callbacks, spelled once per signature")]
fn load_form_from_path_with_reader_in(
    file_path: &Path,
    owner: Option<&bsl_metadata::xml_parser::EdtOwnerChildren>,
    tree: &dyn bsl_conventions::DirTree,
    read_text: &mut dyn FnMut(&Path) -> std::io::Result<String>,
    binary_fp: Option<
        &dyn Fn(&Path) -> Option<Option<bsl_metadata::inspection_sources::BinaryFingerprint>>,
    >,
) -> Option<Arc<bsl_metadata::Form>> {
    use bsl_metadata::xml_parser::parse_form_from_bsl_path_with_reader_in;

    tracing::debug!(path = %file_path.display(), "Attempting to load form metadata");

    match parse_form_from_bsl_path_with_reader_in(file_path, owner, tree, read_text, binary_fp) {
        Ok(form) => {
            tracing::debug!(
                form_name = %form.name(),
                form_type = ?form.form_type(),
                event_handlers = form.event_handlers().len(),
                command_handlers = form.command_handlers().len(),
                "Loaded form metadata"
            );
            Some(Arc::new(form))
        }
        Err(e) => {
            tracing::debug!(?e, path = %file_path.display(), "Could not load form metadata");
            None
        }
    }
}

fn load_form_from_path_in(
    file_path: &Path,
    tree: &dyn bsl_conventions::DirTree,
) -> Option<Arc<bsl_metadata::Form>> {
    load_form_from_path_with_reader_in(
        file_path,
        None,
        tree,
        &mut |p| stdx::read_gate::read_to_string(p),
        None,
    )
}

#[cfg(test)]
pub(crate) fn load_form_from_path(file_path: &Path) -> Option<Arc<bsl_metadata::Form>> {
    load_form_from_path_in(file_path, &bsl_conventions::RealFs)
}

fn load_form_for_db(
    db: &dyn crate::RootDatabase,
    file_path: &Path,
    owner: Option<&bsl_metadata::xml_parser::EdtOwnerChildren>,
    scoped: &dyn bsl_conventions::DirTree,
) -> Option<Arc<bsl_metadata::Form>> {
    let snapshot_only = db.metadata_snapshot_only();
    let fingerprints =
        inspection::OrdinaryFormFingerprintsInput::try_get(db).map(|input| input.values(db));
    let meta_root = db.try_source_root_input(base_db::METADATA_SOURCE_ROOT);
    let snapshot_index = snapshot_only
        .then_some(meta_root)
        .flatten()
        .map(|mr| (mr, metadata_snapshot_dir_index_query(db, mr)));
    let snapshot_tree = snapshot_index.as_ref().map(|(mr, index)| SnapshotDirTree {
        source_root: mr.root(db),
        index,
        follow_symlink_aliases: true,
    });
    let active_tree: &dyn bsl_conventions::DirTree = match &snapshot_tree {
        Some(tree) => tree,
        None => scoped,
    };
    let index_ref = snapshot_index.as_ref().map(|(_, idx)| idx.as_ref());
    let lookup_fp = |binary_path: &Path| {
        let fps = fingerprints.as_deref()?;
        let find_exact = |target: &Path| {
            fps.binary_search_by(|(p, _)| p.as_path().cmp(target))
                .ok()
                .map(|idx| fps[idx].1.clone())
        };
        if let Some(found) = find_exact(binary_path) {
            return Some(found);
        }
        if let Some(index) = index_ref {
            let mapped = index.map_to_snapshot(binary_path);
            if mapped.as_ref() != binary_path {
                if let Some(found) = find_exact(mapped.as_ref()) {
                    return Some(found);
                }
            }
        }
        if snapshot_only {
            return Some(None);
        }
        fps.iter()
            .find(|(p, _)| {
                stdx::case::eq_ignore_case(&p.to_string_lossy(), &binary_path.to_string_lossy())
            })
            .map(|(_, fp)| fp.clone())
    };
    load_form_from_path_with_reader_in(
        file_path,
        owner,
        active_tree,
        &mut |p| read_metadata_text_from_db(db, p, snapshot_only, index_ref),
        fingerprints.is_some().then_some(
            &lookup_fp
                as &dyn Fn(
                    &Path,
                )
                    -> Option<Option<bsl_metadata::inspection_sources::BinaryFingerprint>>,
        ),
    )
}

fn load_command_for_db(
    db: &dyn crate::RootDatabase,
    file_path: &Path,
    owner: Option<&bsl_metadata::xml_parser::EdtOwnerChildren>,
    scoped: &dyn bsl_conventions::DirTree,
) -> Option<Arc<bsl_metadata::Command>> {
    let snapshot_only = db.metadata_snapshot_only();
    let meta_root = db.try_source_root_input(base_db::METADATA_SOURCE_ROOT);
    let snapshot_index = snapshot_only
        .then_some(meta_root)
        .flatten()
        .map(|mr| (mr, metadata_snapshot_dir_index_query(db, mr)));
    let snapshot_tree = snapshot_index.as_ref().map(|(mr, index)| SnapshotDirTree {
        source_root: mr.root(db),
        index,
        follow_symlink_aliases: true,
    });
    let active_tree: &dyn bsl_conventions::DirTree = match &snapshot_tree {
        Some(tree) => tree,
        None => scoped,
    };
    let index_ref = snapshot_index.as_ref().map(|(_, idx)| idx.as_ref());
    bsl_metadata::xml_parser::parse_command_from_bsl_path_with_reader_in(
        file_path,
        owner,
        active_tree,
        &mut |p| read_metadata_text_from_db(db, p, snapshot_only, index_ref),
    )
    .ok()
    .map(Arc::new)
}

pub(crate) fn source_module_metadata(
    db: &dyn crate::RootDatabase,
    file_id: vfs::FileId,
    file_path: &Path,
    listing: MetadataListingInput,
) -> hir::ModuleMetadata {
    use bsl_metadata::ModuleType;
    let exclusions = WorkspaceConfigsInput::try_get(db)
        .map(|input| input.snapshot(db).source_exclusions.clone())
        .unwrap_or_default();
    let scoped = bsl_metadata::ScopedFs::new(&exclusions);
    let uri = file_path.to_string_lossy();
    let module_type = get_module_type_from_uri(&uri).unwrap_or(ModuleType::Unknown);
    let mut metadata = hir::ModuleMetadata::unknown(module_type);
    let path_info = parse_module_path(&uri);
    match metadata.module_type {
        ModuleType::CommonModule => {
            metadata.common_module = db.common_module_for_file_id(file_id);
            metadata.execution_context =
                metadata.common_module.as_deref().map(hir::compute_execution_context);
        }
        ModuleType::FormModule => {
            let normalized = uri.replace('\\', "/");
            let owner = match bsl_metadata::module_path::parse_form_module_path(&normalized) {
                Some(bsl_metadata::module_path::FormModulePath::Object {
                    collection,
                    object_name,
                    ..
                }) => resolve_edt_owner_children(db, listing, file_path, collection, object_name),
                _ => None,
            };
            metadata.form = load_form_for_db(db, file_path, owner.as_deref(), &scoped);
        }
        ModuleType::ManagerModule
        | ModuleType::ObjectModule
        | ModuleType::RecordSetModule
        | ModuleType::ValueManagerModule => {
            if let Some(info) = path_info {
                if let (Some(kind), Some(name)) = (info.mdo_type, info.name) {
                    if kind.is_register() {
                        metadata.register = resolve_register(db, listing, kind, name.clone())
                            .filter(|register| stdx::case::eq_ignore_case(register.name(), &name));
                    } else {
                        metadata.mdo = db.source_metadata_object(file_id, kind, &name);
                    }
                }
            }
        }
        ModuleType::HTTPServiceModule
        | ModuleType::WebServiceModule
        | ModuleType::IntegrationServiceModule => {
            let path = uri.replace('\\', "/");
            let collection = match metadata.module_type {
                ModuleType::HTTPServiceModule => ModuleCollection::HttpServices,
                ModuleType::WebServiceModule => ModuleCollection::WebServices,
                _ => ModuleCollection::IntegrationServices,
            };
            if let Some(name) = service_object_name(&path, collection) {
                let name = stdx::unicode::normalize_nfc(name).into_owned();
                match metadata.module_type {
                    ModuleType::HTTPServiceModule => {
                        metadata.http_service = resolve_http_service(db, listing, name);
                    }
                    ModuleType::WebServiceModule => {
                        metadata.web_service = resolve_web_service(db, listing, name);
                    }
                    _ => {
                        metadata.integration_service =
                            resolve_integration_service(db, listing, name);
                    }
                }
            }
        }
        ModuleType::CommandModule => {
            let normalized = uri.replace('\\', "/");
            let owner = match bsl_metadata::module_path::parse_command_module_path(&normalized) {
                Some(bsl_metadata::module_path::CommandModulePath::Object {
                    collection,
                    object_name,
                    ..
                }) => resolve_edt_owner_children(db, listing, file_path, collection, object_name),
                _ => None,
            };
            metadata.command = load_command_for_db(db, file_path, owner.as_deref(), &scoped);
        }
        _ => {}
    }
    if metadata.module_type == ModuleType::ObjectModule {
        if let Some((root, canonical, kind)) = db.external_root_of_path(file_path) {
            // Bind only when `file_path` is the `ObjectModule.bsl` belonging to the active
            // external object descriptor (matching directory + layout), so stray
            // `ObjectModule.bsl` files in parallel collections or inactive layouts never bind.
            let active_descriptor: Option<PathBuf> = listing
                .entries(db)
                .iter()
                .find(|entry| entry.kind == kind.mdo_type())
                .and_then(|entry| {
                    let meta_root = db.try_source_root_input(base_db::METADATA_SOURCE_ROOT)?;
                    meta_root
                        .root(db)
                        .file_set()
                        .path_for_file(&entry.main)
                        .map(|p| p.as_path().to_path_buf())
                })
                .or_else(|| {
                    db.try_source_root_input(base_db::METADATA_SOURCE_ROOT)
                        .is_none()
                        .then(|| bsl_metadata::external_object::external_object_xml(&root, &scoped))
                        .flatten()
                });
            metadata.mdo = if let Some(ref desc) = active_descriptor {
                let matches =
                    bsl_metadata::external_object::external_object_module_matches_descriptor_with(
                        file_path,
                        desc,
                        |actual, expected| {
                            if actual == expected {
                                true
                            } else if db.metadata_snapshot_only() {
                                db.try_source_root_input(base_db::METADATA_SOURCE_ROOT).is_some_and(
                                    |meta_root| {
                                        let index =
                                            metadata_snapshot_dir_index_query(db, meta_root);
                                        index.map_to_snapshot(actual).as_ref() == expected
                                    },
                                )
                            } else {
                                actual
                                    .canonicalize()
                                    .ok()
                                    .zip(expected.canonicalize().ok())
                                    .is_some_and(|(a, b)| a == b)
                            }
                        },
                    );
                if matches {
                    desc.file_stem().and_then(|s| s.to_str()).and_then(|name| {
                        db.source_metadata_object(
                            file_id,
                            kind.mdo_type(),
                            &stdx::unicode::normalize_nfc(name),
                        )
                    })
                } else {
                    None
                }
            } else {
                bsl_metadata::external_object::external_object_owner_name_candidates(
                    file_path, &root, &canonical, kind, None,
                )
                .into_iter()
                .find_map(|name| {
                    db.source_metadata_object(
                        file_id,
                        kind.mdo_type(),
                        &stdx::unicode::normalize_nfc(name),
                    )
                })
            };
        }
    }
    metadata
}

/// Whether `file_path` sits inside an undeclared nested configuration root strictly
/// under its registered workspace root (carrying its own descriptor marker and therefore
/// never enrolled in the parent root's `METADATA_SOURCE_ROOT` listing).
fn file_in_undeclared_nested_config(
    db: &dyn crate::RootDatabase,
    file_path: &Path,
    tree: &dyn bsl_conventions::DirTree,
) -> bool {
    let Some(configs) = WorkspaceConfigsInput::try_get(db).map(|input| input.snapshot(db)) else {
        return false;
    };
    let Some(idx) = configs.owner_of_path(file_path) else {
        return false;
    };
    let configured = &configs.paths[idx].1;
    let canonical = &configs.canonical_paths[idx];
    let mut current = file_path.parent();
    while let Some(dir) = current {
        if dir == configured || dir == canonical {
            break;
        }
        if (dir.starts_with(configured) || dir.starts_with(canonical))
            && bsl_metadata::source_layout::is_configuration_root_dir_in(dir, tree)
        {
            return true;
        }
        current = dir.parent();
    }
    false
}

/// Build module metadata from a loaded `Configuration`, keeping form/command reads
/// inside the database's snapshot boundary when `db.metadata_snapshot_only()` is set.
pub(crate) fn build_module_metadata_for_db(
    db: &dyn crate::RootDatabase,
    file_path: &Path,
    configuration: Option<&bsl_metadata::Configuration>,
    scoped: &dyn bsl_conventions::DirTree,
) -> hir::ModuleMetadata {
    if !db.metadata_snapshot_only() {
        return build_module_metadata_in(file_path, configuration, scoped);
    }
    let uri = file_path.to_string_lossy().to_string();
    let module_type = get_module_type_from_uri(&uri).unwrap_or(bsl_metadata::ModuleType::Unknown);
    if matches!(
        module_type,
        bsl_metadata::ModuleType::FormModule | bsl_metadata::ModuleType::CommandModule
    ) {
        if !db.is_frozen_snapshot()
            && configuration.is_some()
            && file_in_undeclared_nested_config(db, file_path, scoped)
        {
            return build_module_metadata_in(file_path, configuration, scoped);
        }
        let mut metadata = hir::ModuleMetadata::unknown(module_type);
        match module_type {
            bsl_metadata::ModuleType::FormModule => {
                metadata.form = load_form_for_db(db, file_path, None, scoped);
            }
            bsl_metadata::ModuleType::CommandModule => {
                metadata.command = load_command_for_db(db, file_path, None, scoped);
            }
            _ => {}
        }
        return metadata;
    }
    build_module_metadata_in(file_path, configuration, scoped)
}

pub fn build_module_metadata(
    file_path: &Path,
    configuration: Option<&bsl_metadata::Configuration>,
) -> hir::ModuleMetadata {
    build_module_metadata_in(file_path, configuration, &bsl_conventions::RealFs)
}

pub fn build_module_metadata_in(
    file_path: &Path,
    configuration: Option<&bsl_metadata::Configuration>,
    tree: &dyn bsl_conventions::DirTree,
) -> hir::ModuleMetadata {
    let uri = file_path.to_string_lossy().to_string();

    let path_info = parse_module_path(&uri);

    let module_type = get_module_type_from_uri(&uri).unwrap_or(bsl_metadata::ModuleType::Unknown);

    tracing::debug!(uri = %uri, module_type = ?module_type, "build_module_metadata");

    let mut execution_context = hir::default_execution_context(module_type);
    let mut common_module = None;
    let mut mdo = None;
    let mut register = None;
    let mut form = None;
    let mut http_service = None;
    let mut web_service = None;
    let mut integration_service = None;
    let mut command = None;

    if let Some(config) = configuration {
        match module_type {
            bsl_metadata::ModuleType::CommonModule => {
                if let Some(cm) = find_common_module_by_path(config, file_path) {
                    execution_context = Some(hir::compute_execution_context(&cm));
                    common_module = Some(Arc::new(cm));
                }
            }
            // A constant's value-manager module has the same owner as its manager
            // module: classifying it without loading that owner would leave the
            // diagnostics it was classified FOR without the metadata they read.
            bsl_metadata::ModuleType::ManagerModule
            | bsl_metadata::ModuleType::ObjectModule
            | bsl_metadata::ModuleType::RecordSetModule
            | bsl_metadata::ModuleType::ValueManagerModule => {
                if let Some(ref info) = path_info {
                    if let (Some(mdo_type), Some(ref name)) = (info.mdo_type, &info.name) {
                        if mdo_type.is_register() {
                            if let Some(reg) = config.find_register_by_type_and_name(mdo_type, name)
                            {
                                register = Some(Arc::new(reg.clone()));
                            }
                        } else {
                            if let Some(obj) = config.find_metadata_object(mdo_type, name) {
                                mdo = Some(Arc::new(obj.clone()));
                            }
                        }
                    }
                }
            }
            bsl_metadata::ModuleType::FormModule => {
                form = load_form_from_path_in(file_path, tree);
            }
            bsl_metadata::ModuleType::HTTPServiceModule => {
                http_service = find_http_service_by_path(config, file_path);
            }
            bsl_metadata::ModuleType::WebServiceModule => {
                web_service = find_web_service_by_path(config, file_path);
            }
            bsl_metadata::ModuleType::IntegrationServiceModule => {
                integration_service = find_integration_service_by_path(config, file_path);
            }
            // The command itself, never the object it hangs off: a command owns
            // its support record the way a form does.
            bsl_metadata::ModuleType::CommandModule => {
                command = load_command_from_path_in(file_path, tree);
            }
            _ => {}
        }
    }

    if module_type == bsl_metadata::ModuleType::FormModule && form.is_none() {
        form = load_form_from_path_in(file_path, tree);
    }

    hir::ModuleMetadata {
        module_type,
        execution_context,
        common_module,
        mdo,
        register,
        form,
        http_service,
        web_service,
        integration_service,
        command,
    }
}

/// The owner of an object module inside an external root, by the export's own
/// layout: `<root>/<Name>/Ext/ObjectModule.bsl` names the object, and the root's
/// kind names its type. The path carries no collection segment, so the
/// collection-based owner lookup finds nothing here — and it must not be trusted
/// even when the root directory happens to be spelled like a collection: an
/// export placed under a `DataProcessors/` folder would otherwise borrow a
/// same-named INTERNAL object's metadata from the base. Form modules keep their
/// owner through the form's main attribute, as every form does.
pub fn attach_external_owner(
    metadata: &mut hir::ModuleMetadata,
    file_path: &Path,
    root: &Path,
    canonical_root: &Path,
    kind: bsl_metadata::ExternalObjectKind,
    configuration: &bsl_metadata::Configuration,
    tree: &dyn bsl_conventions::DirTree,
) {
    if metadata.module_type != bsl_metadata::ModuleType::ObjectModule {
        return;
    }
    metadata.mdo = if let Some(desc) =
        bsl_metadata::external_object::external_object_xml(root, tree)
    {
        if bsl_metadata::external_object::external_object_module_matches_descriptor(
            file_path, &desc,
        ) {
            desc.file_stem()
                .and_then(|s| s.to_str())
                .and_then(|name| {
                    configuration
                        .find_metadata_object(kind.mdo_type(), &stdx::unicode::normalize_nfc(name))
                })
                .map(|object| Arc::new(object.clone()))
        } else {
            None
        }
    } else {
        bsl_metadata::external_object::external_object_owner_name_candidates(
            file_path,
            root,
            canonical_root,
            kind,
            None,
        )
        .into_iter()
        .find_map(|name| {
            configuration.find_metadata_object(kind.mdo_type(), &stdx::unicode::normalize_nfc(name))
        })
        .map(|object| Arc::new(object.clone()))
    };
}

fn load_command_from_path_in(
    file_path: &Path,
    tree: &dyn bsl_conventions::DirTree,
) -> Option<Arc<bsl_metadata::Command>> {
    use bsl_metadata::xml_parser::parse_command_from_bsl_path_in;

    match parse_command_from_bsl_path_in(file_path, tree) {
        Ok(command) => {
            tracing::debug!(
                command_name = %command.name(),
                "Loaded command metadata"
            );
            Some(Arc::new(command))
        }
        Err(e) => {
            tracing::debug!(?e, path = %file_path.display(), "Could not load command metadata");
            None
        }
    }
}
