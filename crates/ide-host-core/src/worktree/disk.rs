use std::collections::{BTreeMap, HashSet};
use std::fs;

use bsl_conventions::{DirTree, EntryKind, PathSetTree, TreeEntry};
use ide_db::metadata::RootKind;
use project_model::{file_role, FileRole};

use super::*;
use crate::metadata::is_ordinary_binary;

struct ScopedPathSetTree<'a> {
    inner: PathSetTree,
    root: &'a project_model::WorktreeReplacement,
    exclusions: &'a project_model::ExcludedPaths,
}

impl DirTree for ScopedPathSetTree<'_> {
    fn kind_of(&self, path: &Path) -> Option<EntryKind> {
        self.inner.kind_of(path)
    }

    fn entries(&self, dir: &Path) -> Vec<TreeEntry> {
        self.inner.entries(dir)
    }

    fn child_names(&self, dir: &Path) -> Vec<std::ffi::OsString> {
        self.inner.child_names(dir)
    }

    fn is_excluded(&self, path: &Path) -> bool {
        !self.root.permits_path(path, self.exclusions).unwrap_or(false)
    }
}

pub(super) fn refresh(
    backend: &mut WorkspaceBackend,
    view: &WorktreeProject,
    changed: &[PathBuf],
    budget: &mut Budget<'_>,
    cancelled: &mut impl FnMut() -> bool,
) -> io::Result<Effects> {
    let catalog = backend.catalog();
    let mut effects = Effects::default();
    let sources = session(backend, view)?.sources.clone();
    for (root, reader) in &sources.replacements {
        let mut prefixes = Vec::new();
        let mut marker_touched = false;
        for path in changed {
            if let Some(relative) = root.relative_path(path) {
                let candidate = root.canonical.join(relative);
                if bsl_metadata::source_layout::is_configuration_descriptor_path(&candidate)
                    || bsl_metadata::source_layout::header_candidates_for_root(&root.canonical)
                        .iter()
                        .any(|(header, _)| header.starts_with(&candidate))
                {
                    marker_touched = true;
                }
                prefixes.push(candidate);
            }
        }
        if prefixes.is_empty() {
            continue;
        }
        // An event may arrive under any spelling of a linked directory, or may add/remove
        // a root configuration descriptor that flips colliding EDT BSL filtering for the
        // whole replacement. Reconcile the full replacement root in both cases.
        if marker_touched || session(backend, view)?.linked_roots.contains(&root.canonical) {
            prefixes = vec![root.canonical.clone()];
        }
        let mut linked = false;
        let mut logical_bodies = HashMap::new();
        let mut pending = BTreeMap::new();
        let db = backend.database();
        let previous_forms = db.ordinary_form_fingerprints();
        let mut mark_previous = |path: &Path| {
            if prefixes.iter().any(|prefix| path.starts_with(prefix)) {
                pending.insert(path.to_path_buf(), DiskFileState::Deleted);
            }
        };
        for (path, _) in previous_forms.iter() {
            mark_previous(path);
        }
        for id in [BSL_SOURCE_ROOT, METADATA_SOURCE_ROOT] {
            let set = db.source_root_input(id).root(db);
            for id in set.file_set().iter() {
                mark_previous(set.file_set().path_for_file(&id).unwrap().as_path());
            }
        }
        let mut ancestors = HashSet::new();
        type Entries<'a> = Box<dyn Iterator<Item = io::Result<PathBuf>> + 'a>;
        let mut stack: Vec<(Option<PathBuf>, Entries<'_>)> =
            vec![(None, Box::new(prefixes.iter().cloned().map(Ok)))];
        while let Some((_, entries)) = stack.last_mut() {
            let Some(path) = entries.next() else {
                if let Some((Some(dir), _)) = stack.pop() {
                    ancestors.remove(&dir);
                }
                continue;
            };
            let path = path?;
            checkpoint(cancelled)?;
            if view.project.is_source_excluded(&path)
                || project_model::workspace_walk::path_crosses_a_link_cycle(&path)
            {
                continue;
            }
            match root.permits_path(&path, view.project.source_exclusions()) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    continue;
                }
                Err(err) => return Err(err),
            }
            let metadata = match fs::metadata(&path) {
                Ok(metadata) => metadata,
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    continue;
                }
                Err(err) => return Err(err),
            };
            let canonical = match path.canonicalize() {
                Ok(path) => path,
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    continue;
                }
                Err(err) => return Err(err),
            };
            if canonical != path {
                if !root.permits_path(&canonical, view.project.source_exclusions())? {
                    return Err(io::Error::other("worktree source moved during enumeration"));
                }
                linked = true;
                budget.extend(&path)?;
            }
            if metadata.is_dir() {
                if ancestors.insert(canonical.clone()) {
                    let entries = match reader.read_dir(&path) {
                        Ok(entries) => entries,
                        Err(err)
                            if matches!(
                                err.kind(),
                                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                            ) =>
                        {
                            ancestors.remove(&canonical);
                            continue;
                        }
                        Err(err) => return Err(err),
                    };
                    stack.push((
                        Some(canonical),
                        Box::new(entries.map(move |name| Ok(path.join(name?)))),
                    ));
                }
                continue;
            }
            if !metadata.is_file()
                || file_role(&path) == FileRole::Ignored
                || file_role(&canonical) != file_role(&path)
            {
                continue;
            }
            let path = if project_model::is_bsl_source_path(&path) && path != canonical {
                logical_bodies.insert(path, canonical.clone());
                canonical
            } else {
                path
            };
            if pending.get(&path).is_some_and(|s| *s != DiskFileState::Deleted) {
                continue;
            }
            if catalog.file_id(&path).is_none() {
                budget.extend(&path)?;
            }
            let state = if is_ordinary_binary(&path)
                || bsl_metadata::source_layout::is_binary_metadata_path(&path)
            {
                DiskFileState::Readable { revision: 0 }
            } else {
                match base_db::read_disk_revision_with(|| reader.open(&path)) {
                    Ok((revision, _)) => DiskFileState::Readable { revision },
                    Err(error) if error.kind() == io::ErrorKind::NotFound => DiskFileState::Deleted,
                    Err(error)
                        if error.kind() == io::ErrorKind::InvalidData
                            && reader.open(&path).ok().is_some_and(|mut f| {
                                let mut h = [0u8; 8];
                                std::io::Read::read_exact(&mut f, &mut h).is_ok()
                                    && bsl_metadata::source_layout::is_protected_module_bytes(&h)
                            }) =>
                    {
                        DiskFileState::ProtectedBinary
                    }
                    Err(_) => DiskFileState::Unreadable,
                }
            };
            pending.insert(path, state);
        }
        let full = prefixes.contains(&root.canonical);
        let session = backend.worktree.as_mut().expect("worktree source reader");
        if linked {
            session.linked_roots.insert(root.canonical.clone());
        } else if full {
            session.linked_roots.remove(&root.canonical);
        }
        let colliding_edt = project_model::source_set::CollidingEdtFilter::new_in_scope(
            std::slice::from_ref(&root.canonical),
            view.project.source_exclusions(),
        );
        let mut metadata_paths: Vec<_> = logical_bodies.keys().cloned().collect();
        let mut bsl = Vec::new();
        let mut xml = Vec::new();
        let mut binaries: HashSet<_> =
            previous_forms.iter().map(|(path, _)| path.clone()).collect();
        for (path, state) in pending {
            checkpoint(cancelled)?;
            if state != DiskFileState::Deleted
                && !root.permits_path(&path, view.project.source_exclusions())?
            {
                return Err(io::Error::other("worktree source changed binding during preparation"));
            }
            if is_ordinary_binary(&path)
                || bsl_metadata::source_layout::is_binary_metadata_path(&path)
            {
                if is_ordinary_binary(&path) {
                    if state == DiskFileState::Deleted {
                        binaries.remove(&path);
                    } else {
                        binaries.insert(path.clone());
                    }
                }
                metadata_paths.push(path);
                continue;
            }
            let batch = match file_role(&path) {
                FileRole::MetadataWatched => {
                    metadata_paths.push(path.clone());
                    &mut xml
                }
                FileRole::Source => {
                    if colliding_edt.is_colliding(&path) {
                        if let Some(id) = catalog.file_id(&path) {
                            bsl.push(SourceBatchChange::Remove { file_id: id });
                        }
                        continue;
                    }
                    if project_model::is_substrate_listed_body_path(&path) {
                        metadata_paths.push(path.clone());
                    }
                    &mut bsl
                }
                FileRole::Ignored => continue,
            };
            if state == DiskFileState::Deleted {
                if let Some(id) = catalog.file_id(&path) {
                    batch.push(SourceBatchChange::Remove { file_id: id });
                }
            } else {
                let id = catalog.intern_path(path.clone());
                batch.push(upsert(id, &path, state));
            }
        }
        effects.merge(apply_batch(backend, BSL_SOURCE_ROOT, bsl, cancelled)?);
        let xml_changes = apply_batch(backend, METADATA_SOURCE_ROOT, xml, cancelled)?;
        let xml_changed = !xml_changes.changed_file_ids.is_empty();
        effects.merge(xml_changes);
        let touches_common_modules = prefixes.iter().any(|p| {
            p.strip_prefix(&root.canonical).is_ok_and(|rel| {
                rel.components()
                    .next()
                    .is_some_and(|c| c.as_os_str().eq_ignore_ascii_case("CommonModules"))
            })
        });
        if !metadata_paths.is_empty()
            || prefixes.contains(&root.canonical)
            || touches_common_modules
        {
            let db = backend.database_mut();
            let mut paths: Vec<_> = logical_bodies.keys().cloned().collect();
            for id in [BSL_SOURCE_ROOT, METADATA_SOURCE_ROOT] {
                let source = db.source_root_input(id).root(db);
                for id in source.file_set().iter() {
                    let path = source.file_set().path_for_file(&id).unwrap().as_path();
                    if path.starts_with(&root.canonical)
                        && root.permits_path(path, view.project.source_exclusions())?
                    {
                        paths.push(path.to_path_buf());
                    }
                }
            }
            paths.extend(binaries.iter().filter(|p| p.starts_with(&root.canonical)).cloned());
            let tree = ScopedPathSetTree {
                inner: PathSetTree::from_files(paths),
                root,
                exclusions: view.project.source_exclusions(),
            };
            let structure_changed = crate::metadata::refresh_metadata_roots(
                db,
                &catalog,
                &metadata_paths,
                &[(root.canonical.clone(), RootKind::Extension)],
                &tree,
                Some(&logical_bodies),
                Some(&binaries),
            );
            if xml_changed || structure_changed {
                effects.metadata = true;
                db.bump_config_for_paths(
                    metadata_paths
                        .iter()
                        .filter(|p| project_model::is_metadata_path(p))
                        .map(|p| p.as_path()),
                );
                effects.paths.extend(metadata_paths);
            }
        }
    }
    Ok(effects)
}
