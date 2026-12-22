//! Saved, session-local workspace inputs built from a published owner snapshot.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base_db::{SourceDatabase, SourceRoot, SourceRootId, BSL_SOURCE_ROOT, METADATA_SOURCE_ROOT};
use ide_db::metadata::{MetadataListingSnapshot, WorkspaceConfigsSnapshot};
use project_model::WorktreeProject;
use vfs::{FileId, FileSet, Vfs, VfsPath};

use crate::{
    AnalysisHost, DiskFileState, PublishedChange, SourceBatchChange, SourceBatchEffects,
    WorkspaceBackend, WorkspaceCatalog, WorkspaceSnapshot,
};

mod disk;
#[cfg(test)]
mod tests;

/// Builds and updates the saved disk view of one connection. The caller serializes
/// writes and retires a failed candidate before accepting another reader.
pub struct WorktreeBackend;

impl WorktreeBackend {
    /// Estimate an independent editor or saved storage before allocating its input maps.
    pub fn storage_estimate(catalog: &WorkspaceCatalog) -> usize {
        let (count, path_storage) = catalog.path_allocation();
        STORAGE_BYTES
            .saturating_add(count.saturating_mul(FILE_BYTES))
            .saturating_add(path_storage.saturating_mul(PATH_COPIES))
    }

    /// Pin the root directories admitted to this private catalog before serving
    /// any request. Reseeding with the same catalog verifies and reuses the
    /// original directory handles even if the previous storage has been dropped.
    pub fn pin(
        catalog: &WorkspaceCatalog,
        view: &WorktreeProject,
    ) -> io::Result<Arc<dyn base_db::DiskFileOpener>> {
        Ok(catalog.worktree_roots(view)?)
    }

    /// Seed independent Salsa inputs. Supply a fresh private catalog for admission.
    /// On journal overflow, reuse the session's catalog under the publication lock
    /// to preserve open-document IDs, then publish with `publish_full_rebuild_from`.
    /// `reserve` requests an absolute byte estimate for this candidate; when two
    /// generations coexist the caller also accounts for the previous generation.
    pub fn prepare(
        base: &WorkspaceSnapshot,
        view: &WorktreeProject,
        catalog: WorkspaceCatalog,
        mut reserve: impl FnMut(usize) -> io::Result<()>,
        mut cancelled: impl FnMut() -> bool,
    ) -> io::Result<WorkspaceBackend> {
        check(view, &mut cancelled)?;
        let mut budget = Budget::new(&catalog, &mut reserve)?;
        let sources = catalog.worktree_roots(view)?;
        let mut backend = WorkspaceBackend::with_catalog(AnalysisHost::default(), catalog);
        let db = backend.database_mut();
        db.set_source_root(METADATA_SOURCE_ROOT, SourceRoot::new_metadata(FileSet::default()));
        // Preserve the owner's spelling for unchanged metadata listing keys, even
        // when that host registered a symlinked root under its declared name.
        let mut configs = if base.configs.paths.is_empty() {
            WorkspaceConfigsSnapshot::from_project(&view.project).canonicalized()
        } else {
            base.configs.clone()
        };
        for ((_, path), canonical) in configs.paths.iter_mut().zip(&mut configs.canonical_paths) {
            if let Some(root) = view.replacements.iter().find(|r| r.covers_original(canonical)) {
                path.clone_from(&root.canonical);
                canonical.clone_from(&root.canonical);
            }
        }
        configs.fingerprint = Some(view.project.compilation_fingerprint());
        configs.source_exclusions = view.project.source_exclusions().clone();
        db.set_workspace_configs_snapshot(configs);
        db.use_prepared_metadata_inputs();
        db.set_disk_file_opener(sources.clone());
        backend.worktree = Some(Session {
            sources,
            base_generation: base.generation,
            linked_roots: HashSet::new(),
        });
        apply_shared(&mut backend, view, base, None, &mut budget, &mut cancelled)?;
        let roots = view.replacements.iter().map(|r| r.canonical.clone()).collect::<Vec<_>>();
        disk::refresh(&mut backend, view, &roots, &mut budget, &mut cancelled)?;
        checkpoint(&mut cancelled)?;
        Self::validate_binding(&backend)?;
        backend.publish_full_rebuild();
        Ok(backend)
    }

    /// Verify that the session's pinned physical directories still back their
    /// declared paths. Also check this before serving an already cached answer.
    pub fn validate_binding(backend: &WorkspaceBackend) -> io::Result<()> {
        let sources = backend
            .worktree
            .as_ref()
            .ok_or_else(|| io::Error::other("expected a worktree backend"))?;
        sources.sources.validate_binding()
    }

    /// Apply watcher events in the replacement roots. A changed directory
    /// reconciles its descendants. Unreadable traversals abort the publication.
    /// A failed update must be discarded by its writer.
    pub fn refresh(
        backend: &mut WorkspaceBackend,
        view: &WorktreeProject,
        changed: &[PathBuf],
        mut reserve: impl FnMut(usize) -> io::Result<()>,
        mut cancelled: impl FnMut() -> bool,
    ) -> io::Result<Option<PublishedChange>> {
        check(view, &mut cancelled)?;
        let mut budget = Budget::new(&backend.catalog(), &mut reserve)?;
        let effects = disk::refresh(backend, view, changed, &mut budget, &mut cancelled)?;
        check(view, &mut cancelled)?;
        Self::validate_binding(backend)?;
        Ok(effects.publish(backend))
    }

    /// Replay the contiguous owner journal from the last accepted owner token
    /// through `base.generation`, inclusive of the final change.
    /// On a gap or concurrent owner replacement, discard the candidate and reseed.
    pub fn replay(
        backend: &mut WorkspaceBackend,
        view: &WorktreeProject,
        base: &WorkspaceSnapshot,
        changes: &[PublishedChange],
        mut reserve: impl FnMut(usize) -> io::Result<()>,
        mut cancelled: impl FnMut() -> bool,
    ) -> io::Result<Option<PublishedChange>> {
        check(view, &mut cancelled)?;
        let previous = session(backend, view)?.base_generation;
        if changes.is_empty() && base.generation == previous {
            Self::validate_binding(backend)?;
            return Ok(None);
        }
        if changes.first().is_none_or(|first| previous.checked_add(1) != Some(first.generation))
            || changes.last().is_none_or(|last| last.generation != base.generation)
            || changes.windows(2).any(|p| p[0].generation.checked_add(1) != Some(p[1].generation))
        {
            return Err(io::Error::other("owner journal gap; reseed the worktree"));
        }
        let mut budget = Budget::new(&backend.catalog(), &mut reserve)?;
        let effects =
            apply_shared(backend, view, base, Some(changes), &mut budget, &mut cancelled)?;
        check(view, &mut cancelled)?;
        Self::validate_binding(backend)?;
        backend.worktree.as_mut().expect("validated session").base_generation = base.generation;
        Ok(effects.publish(backend))
    }
}

pub(crate) struct Session {
    base_generation: u64,
    sources: Arc<SourceReader>,
    linked_roots: HashSet<PathBuf>,
}

fn session<'a>(backend: &'a WorkspaceBackend, view: &WorktreeProject) -> io::Result<&'a Session> {
    let session =
        backend.worktree.as_ref().ok_or_else(|| io::Error::other("expected a worktree backend"))?;
    if !session.sources.replacements.iter().map(|(root, _)| root).eq(&view.replacements)
        || backend.database().workspace_configs_snapshot().source_exclusions
            != *view.project.source_exclusions()
    {
        return Err(io::Error::other("worktree composition changed; reconnect"));
    }
    Ok(session)
}

pub(crate) struct SourceReader {
    fingerprint: String,
    exclusions: project_model::ExcludedPaths,
    replacements: Vec<(project_model::WorktreeReplacement, project_model::WorktreeRootReader)>,
    common: Vec<project_model::WorktreeRootReader>,
    aliases: Vec<project_model::WorktreeRootReader>,
}

impl SourceReader {
    pub(crate) fn new(view: &WorktreeProject) -> io::Result<Self> {
        let mut common = Vec::new();
        let exclusions = view.project.source_exclusions();
        for (_, declared, canonical) in
            WorkspaceConfigsSnapshot::from_project(&view.project).prepared_roots()
        {
            if view.replacements.iter().any(|r| r.relative_path(&canonical).is_some()) {
                continue;
            }
            let reader = project_model::WorktreeRootReader::for_shared(&declared, exclusions)?;
            if declared.canonicalize()? != canonical {
                return Err(io::Error::other("shared source root changed binding; reconnect"));
            }
            reader.validate_binding()?;
            common.push(reader);
        }
        // Anonymous projects can have a source root without metadata registration.
        for path in view.project.source_roots() {
            if !common.iter().any(|reader| reader.covers(&path))
                && !view.replacements.iter().any(|r| r.relative_path(&path).is_some())
            {
                common.push(project_model::WorktreeRootReader::for_shared(&path, exclusions)?);
            }
        }
        let roots = view
            .replacements
            .iter()
            .map(|root| {
                let reader =
                    project_model::WorktreeRootReader::new(root, view.project.source_exclusions())?;
                Ok((root.clone(), reader))
            })
            .collect::<io::Result<Vec<_>>>()?;
        // A declared alias does not add a disk input, but retargeting it
        // changes what the client asked to analyze. Never add it as a new
        // way to open files in the underlying source root.
        let aliases = view
            .bindings
            .iter()
            .filter(|root| root.canonical == root.original_canonical)
            .map(|root| project_model::WorktreeRootReader::new(root, exclusions))
            .collect::<io::Result<Vec<_>>>()?;
        Ok(Self {
            aliases,
            replacements: roots,
            common,
            fingerprint: view.project.compilation_fingerprint(),
            exclusions: exclusions.clone(),
        })
    }

    pub(crate) fn validate(&self, view: &WorktreeProject) -> io::Result<()> {
        if self.exclusions != *view.project.source_exclusions()
            || self.fingerprint != view.project.compilation_fingerprint()
            || !self.replacements.iter().map(|(r, _)| r).eq(&view.replacements)
        {
            return Err(io::Error::other("worktree composition changed; reconnect"));
        }
        self.validate_binding()
    }

    fn validate_binding(&self) -> io::Result<()> {
        self.replacements
            .iter()
            .map(|(_, r)| r)
            .chain(&self.common)
            .chain(&self.aliases)
            .try_for_each(|reader| reader.validate_binding())
    }
    fn reader_for(&self, path: &Path) -> io::Result<&project_model::WorktreeRootReader> {
        for (root, reader) in &self.replacements {
            if root.relative_path(path).is_some() {
                return Ok(reader);
            }
            if root.covers_original(path) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "replaced extension is outside the session",
                ));
            }
        }
        self.common
            .iter()
            .find(|reader| reader.covers(path))
            .ok_or_else(|| io::Error::from(io::ErrorKind::PermissionDenied))
    }
}

impl base_db::DiskFileOpener for SourceReader {
    fn validate_binding(&self) -> io::Result<()> {
        SourceReader::validate_binding(self)
    }

    fn open(&self, path: &Path) -> io::Result<std::fs::File> {
        self.reader_for(path)?.open(path)
    }

    fn open_unless_paused(&self, path: &Path) -> io::Result<Option<std::fs::File>> {
        self.reader_for(path)?.open_unless_paused(path)
    }

    fn open_until(
        &self,
        path: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> io::Result<Option<std::fs::File>> {
        self.reader_for(path)?.open_until(path, cancelled)
    }
}

impl crate::VfsWrite for WorkspaceCatalog {
    fn with_write<R>(&self, f: impl FnOnce(&mut Vfs) -> R) -> R {
        self.with_vfs(f)
    }
}

fn check(view: &WorktreeProject, cancelled: &mut impl FnMut() -> bool) -> io::Result<()> {
    checkpoint(cancelled)?;
    view.replacements.iter().try_for_each(|r| r.validate_binding())
}

fn checkpoint(cancelled: &mut impl FnMut() -> bool) -> io::Result<()> {
    if cancelled() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "worktree preparation cancelled"));
    }
    Ok(())
}

// Includes independent Salsa inputs, path maps, transient batches and source-root
// copies. Immutable text and the owner's index are not duplicated by this view.
const STORAGE_BYTES: usize = 1 << 20;
const FILE_BYTES: usize = 1024;
const PATH_COPIES: usize = 8;
fn path_bytes(path: &Path) -> usize {
    FILE_BYTES.saturating_add(path.as_os_str().len().saturating_mul(PATH_COPIES))
}

struct Budget<'a> {
    bytes: usize,
    reserve: &'a mut dyn FnMut(usize) -> io::Result<()>,
}

impl<'a> Budget<'a> {
    fn new(
        catalog: &WorkspaceCatalog,
        reserve: &'a mut dyn FnMut(usize) -> io::Result<()>,
    ) -> io::Result<Self> {
        let bytes = WorktreeBackend::storage_estimate(catalog);
        reserve(bytes)?;
        Ok(Self { bytes, reserve })
    }

    fn extend(&mut self, path: &Path) -> io::Result<()> {
        self.bytes = self.bytes.saturating_add(path_bytes(path));
        (self.reserve)(self.bytes)
    }
}

#[derive(Default)]
struct Effects {
    ids: Vec<FileId>,
    paths: Vec<PathBuf>,
    metadata: bool,
}

impl Effects {
    fn merge(&mut self, effects: SourceBatchEffects) {
        self.ids.extend(effects.changed_file_ids);
        self.paths.extend(effects.affected_paths);
    }

    fn publish(self, backend: &mut WorkspaceBackend) -> Option<PublishedChange> {
        backend.publish_change(self.ids, self.paths, self.metadata)
    }
}

fn apply_batch(
    backend: &mut WorkspaceBackend,
    root: SourceRootId,
    changes: Vec<SourceBatchChange>,
    cancelled: &mut impl FnMut() -> bool,
) -> io::Result<SourceBatchEffects> {
    crate::load::apply_source_batch_cancellable(backend.database_mut(), root, changes, cancelled)
        .ok_or_else(|| io::Error::new(io::ErrorKind::Interrupted, "worktree update cancelled"))
}

fn upsert(id: FileId, path: &Path, state: DiskFileState) -> SourceBatchChange {
    SourceBatchChange::Upsert {
        file_id: id,
        path: VfsPath::from(path),
        source: Some(crate::workspace::source_for_state(state)),
    }
}

fn apply_shared(
    backend: &mut WorkspaceBackend,
    view: &WorktreeProject,
    base: &WorkspaceSnapshot,
    journal: Option<&[PublishedChange]>,
    budget: &mut Budget<'_>,
    cancelled: &mut impl FnMut() -> bool,
) -> io::Result<Effects> {
    let catalog = backend.catalog();
    let mut effects = Effects::default();
    let sources = session(backend, view)?.sources.clone();
    let shared = |path: &Path| {
        sources.common.iter().any(|r| r.covers(path))
            && !view.project.source_exclusions().is_excluded(path)
            && !view
                .replacements
                .iter()
                .any(|r| r.covers_original(path) || r.relative_path(path).is_some())
    };
    let changed = journal
        .iter()
        .flat_map(|changes| changes.iter())
        .flat_map(|change| change.file_ids.iter().copied())
        .collect::<HashSet<_>>();
    let refresh_metadata = journal.is_none_or(|changes| {
        changes.iter().any(|c| {
            c.metadata_changed && (c.paths.is_empty() || c.paths.iter().any(|path| shared(path)))
        })
    });
    let changed_paths: HashSet<_> = journal
        .iter()
        .flat_map(|changes| changes.iter())
        .flat_map(|change| change.paths.iter().map(PathBuf::as_path))
        .collect();
    let include_file = |id, path: &Path| {
        journal.is_none()
            || refresh_metadata
            || changed.contains(&id)
            || changed_paths.contains(path)
    };
    let mut ids = HashMap::new();
    for file in &base.catalog {
        checkpoint(cancelled)?;
        if include_file(file.file_id, &file.path) && shared(&file.path) {
            let id = match catalog.file_id(&file.path) {
                Some(id) => id,
                None => {
                    budget.extend(&file.path)?;
                    catalog.intern_path(file.path.clone())
                }
            };
            ids.insert(file.file_id, id);
        }
    }
    let touched_ids: HashSet<_> = ids.values().copied().collect();
    for root in [BSL_SOURCE_ROOT, METADATA_SOURCE_ROOT] {
        let mut batch = Vec::new();
        let mut present = HashSet::new();
        for file in base.files.iter().filter(|file| file.root_id == root) {
            let Some(&id) = ids.get(&file.file_id) else { continue };
            present.insert(id);
            batch.push(upsert(id, &file.path, file.state));
        }
        if let Some(owner_root) = base.source_roots.iter().find(|r| r.id == root) {
            for id in owner_root.root.file_set().iter() {
                let Some(&local_id) = ids.get(&id) else { continue };
                if present.insert(local_id) {
                    let path =
                        owner_root.root.file_set().path_for_file(&id).expect("member has a path");
                    if project_model::is_bsl_source_path(path.as_path()) {
                        return Err(io::Error::other(
                            "owner published a BSL member without a revision",
                        ));
                    }
                    batch.push(SourceBatchChange::Upsert {
                        file_id: local_id,
                        path: path.clone(),
                        source: None,
                    });
                }
            }
        }
        let db = backend.database();
        let previous = db.source_root_input(root).root(db);
        for id in previous.file_set().iter() {
            let path = previous.file_set().path_for_file(&id).expect("member has a path");
            if (refresh_metadata
                || changed_paths.contains(path.as_path())
                || touched_ids.contains(&id))
                && shared(path.as_path())
                && !present.contains(&id)
            {
                batch.push(SourceBatchChange::Remove { file_id: id });
            }
        }
        effects.merge(apply_batch(backend, root, batch, cancelled)?);
    }

    let db = backend.database_mut();
    base.settings.apply(db);
    if db.workspace_load_complete() != base.metadata_ready {
        db.set_workspace_load_complete(base.metadata_ready);
        effects.metadata = true;
    }
    if refresh_metadata {
        for (root, listing) in &base.metadata {
            checkpoint(cancelled)?;
            if shared(root) {
                let listing = remap_listing(listing, &ids)?;
                db.set_metadata_listing_snapshot(&root.to_string_lossy(), listing);
            }
        }
        let mut forms = db
            .ordinary_form_fingerprints()
            .iter()
            .filter(|(p, _)| !shared(p))
            .cloned()
            .collect::<Vec<_>>();
        forms.extend(base.ordinary_form_fingerprints.iter().filter(|(p, _)| shared(p)).cloned());
        forms.sort_by(|a, b| a.0.cmp(&b.0));
        db.set_ordinary_form_fingerprints(Arc::new(forms));
        let mut symlink_aliases = db
            .metadata_symlink_aliases()
            .iter()
            .filter(|(_, logical)| !shared(logical))
            .cloned()
            .collect::<Vec<_>>();
        symlink_aliases.extend(
            base.metadata_symlink_aliases.iter().filter(|(_, logical)| shared(logical)).cloned(),
        );
        symlink_aliases.sort_by(|a, b| {
            b.0.components().count().cmp(&a.0.components().count()).then(a.0.cmp(&b.0))
        });
        symlink_aliases.dedup();
        db.set_metadata_symlink_aliases(Arc::new(symlink_aliases));
        let paths: Vec<_> = journal
            .iter()
            .flat_map(|changes| changes.iter())
            .filter(|c| c.metadata_changed)
            .flat_map(|c| c.paths.iter())
            .filter(|p| shared(p) && project_model::is_metadata_path(p))
            .collect();
        db.bump_config_for_paths(paths.iter().map(|p| p.as_path()));
        effects.paths.extend(paths.into_iter().cloned());
        effects.metadata = true;
    }
    Ok(effects)
}

fn remap_listing(
    listing: &MetadataListingSnapshot,
    ids: &HashMap<FileId, FileId>,
) -> io::Result<MetadataListingSnapshot> {
    let map = |id: FileId| {
        ids.get(&id).copied().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "shared metadata references a file outside the published view",
            )
        })
    };
    // Keep an owner's immutable listing allocation when all its identities already
    // agree. Only families containing a displaced ID need a private copy.
    macro_rules! family {
        ($name:ident $(, $optional:ident)*) => {{
            let mut rows = Arc::clone(&listing.$name);
            if rows.iter().any(|row| ids.get(&row.main) != Some(&row.main)
                $(|| row.$optional.is_some_and(|id| ids.get(&id) != Some(&id)))*)
            {
                for row in Arc::make_mut(&mut rows) {
                    row.main = map(row.main)?;
                    $(row.$optional = row.$optional.map(map).transpose()?;)*
                }
            }
            rows
        }};
    }
    Ok(MetadataListingSnapshot {
        entries: family!(entries, predefined),
        defined_types: family!(defined_types),
        common_modules: family!(common_modules, module_file, unread_module_file),
        roles: family!(roles, rights),
        http_services: family!(http_services, module_file),
        web_services: family!(web_services, module_file),
        integration_services: family!(integration_services, module_file),
        scheduled_jobs: family!(scheduled_jobs),
        event_subscriptions: family!(event_subscriptions),
        subsystems: family!(subsystems),
        common_attributes: family!(common_attributes),
        document_journals: Arc::clone(&listing.document_journals),
        document_journals_incomplete: listing.document_journals_incomplete,
    })
}
