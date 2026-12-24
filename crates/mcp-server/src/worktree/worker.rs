//! Serialized publication of the two event streams. No backend, journal token
//! or search index survives the end of the connection.

use std::{
    collections::HashSet,
    io,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::Receiver,
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use bsl_search::worktree::{WorktreeSearchIndex, WorktreeSearchSession, WorktreeVectorError};
use ide_host_core::{DiskFileState, WorkspaceBackend, WorkspaceSnapshot, WorktreeBackend};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use project_model::WorktreeRootReader;

use super::{
    graph::SessionGraph, lock_recover, pool, Control, DiagnosticsState, Publication, SessionFiles,
    SessionIndex, Ticket,
};
use crate::SharedState;

/// An ignored file (a log, an editor backup) is outside every session input:
/// delivering its event would publish a new generation and cancel paid work.
fn relevant_event_path(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => {
            project_model::file_role(path) != project_model::FileRole::Ignored
        }
        // Directories and vanished paths may have carried source files away; only
        // an existing ignored regular file is known to be outside session inputs.
        _ => true,
    }
}

/// Per-directory watcher overhead accounted against the broker memory pool.
/// On Windows, notify 9 allocates a 64 KiB `ReadDirectoryChangesW` buffer per watched
/// directory in addition to the path and control structures.
#[cfg(windows)]
const WATCH_DIR_OVERHEAD_BYTES: usize = 65_536 + 1024;
#[cfg(not(windows))]
const WATCH_DIR_OVERHEAD_BYTES: usize = 1024;

/// On macOS (FSEvents) and Windows (ReadDirectoryChangesW), a native recursive watch
/// covers an entire subtree with a single OS root without following symlinks into other
/// trees, avoiding the per-process FSEvents root limit (`RLIMIT_NOFILE / 12` in notify 9)
/// and per-directory 64 KiB Windows buffers. On Linux (inotify), register each permitted
/// directory non-recursively through the pinned replacement reader.
const NATIVE_RECURSIVE_WATCH: bool = cfg!(any(target_os = "macos", windows));

/// Checks only the raw event path (not the target of a leaf symlink) so events inside an
/// excluded directory are ignored under native recursive watches while atomically replacing
/// a non-excluded file with a symlink into an exclusion still reaches refresh and tombstones
/// the previous file.
fn path_excluded_in_worktree(control: &Control, path: &Path) -> bool {
    let exclusions = control.view.project.source_exclusions();
    if exclusions.is_excluded(path) {
        return true;
    }
    control.view.replacements.iter().any(|root| {
        root.relative_path(path).is_some_and(|rel| exclusions.is_excluded(&root.original.join(rel)))
    })
}

/// Register only permitted directories reachable from the pinned replacement descriptors.
///
/// The reservation is held inside the event callback so pool accounting stays live until
/// the watcher's background thread and in-flight buffers have actually stopped (including
/// Windows' asynchronous `ReadDirectoryChangesWatcher::drop`).
fn watch(control: &Arc<Control>, charge: pool::Reservation) -> io::Result<RecommendedWatcher> {
    let reservation = Arc::new(Mutex::new(charge));
    let hold_reservation = Arc::clone(&reservation);
    let sink = control.clone();
    let mut watcher = RecommendedWatcher::new(
        move |event: notify::Result<notify::Event>| {
            let _hold = &hold_reservation;
            match event {
                Ok(event) if event.need_rescan() || event.paths.is_empty() => sink.rescan(),
                Ok(event) if matches!(event.kind, EventKind::Access(_)) => {}
                Ok(event) => {
                    for path in event.paths {
                        if relevant_event_path(&path) && !path_excluded_in_worktree(&sink, &path) {
                            sink.send(path);
                        }
                    }
                }
                Err(_) => sink.rescan(),
            }
        },
        crate::change_hub::watcher_config(),
    )
    .map_err(io::Error::other)?;
    let mut bytes = 0usize;
    for root in &control.view.replacements {
        let exclusions = control.view.project.source_exclusions();
        let reader = WorktreeRootReader::new(root, exclusions)?;
        let mut pending = vec![root.canonical.clone()];
        let mut seen = HashSet::new();
        while let Some(path) = pending.pop() {
            if control.stopped() {
                return Err(interrupted());
            }
            if exclusions.is_excluded_resolved(&path)
                || project_model::workspace_walk::path_crosses_a_link_cycle(&path)
                || !root.permits_path(&path, exclusions)?
            {
                continue;
            }
            // The parent is already watched. A directory can be removed between
            // discovery and registration without invalidating the entire session.
            let physical = match path.canonicalize() {
                Ok(path) => path,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if !seen.insert(physical) {
                continue;
            }
            let mode = if NATIVE_RECURSIVE_WATCH {
                RecursiveMode::Recursive
            } else {
                RecursiveMode::NonRecursive
            };
            bytes = bytes.saturating_add(WATCH_DIR_OVERHEAD_BYTES + path.as_os_str().len() * 4);
            lock_recover(&reservation).grow(bytes)?;
            if let Err(error) = watcher.watch(&path, mode) {
                if !path.try_exists()? {
                    continue;
                }
                return Err(io::Error::other(error));
            }
            if mode == RecursiveMode::Recursive {
                continue;
            }
            let entries = match reader.read_dir(&path) {
                Ok(entries) => entries,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            for name in entries {
                let child = path.join(name?);
                if child.is_dir() {
                    // Reserve the path while it is queued, before visiting a wide tree.
                    bytes = bytes
                        .saturating_add(size_of::<std::path::PathBuf>() + child.as_os_str().len());
                    lock_recover(&reservation).grow(bytes)?;
                    pending.push(child);
                }
            }
        }
        reader.validate_binding()?;
    }
    lock_recover(&reservation).resize(bytes)?;
    Ok(watcher)
}

fn interrupted() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "worktree inputs moved")
}

struct Builder<'a> {
    control: &'a Arc<Control>,
    disk: &'a DiagnosticsState,
    owner: SharedState,
    ticket: &'a mut Ticket,
    search: Option<WorktreeSearchSession>,
    watcher: Option<RecommendedWatcher>,
}

pub(super) fn run(
    control: &Arc<Control>,
    disk: &DiagnosticsState,
    ticket: &mut Ticket,
    owner: SharedState,
    mcp: bool,
    events: Receiver<()>,
) -> io::Result<()> {
    let cancel_control = Arc::clone(control);
    let _cancel_gate = stdx::read_gate::with_thread_cancel(move || cancel_control.stopped());
    let search = mcp
        .then(|| {
            WorktreeSearchSession::with_request_timeout(
                ticket.budget,
                ticket.storage.pool.max_request_time(),
            )
        })
        .transpose()
        .map_err(io::Error::other)?;
    let drain = ticket.storage.pool.owner_drain(&owner)?;
    let mut worker = Builder { control, disk, owner, ticket, search, watcher: None };
    let mut last_drain = Instant::now();
    let mut next_retry = Instant::now();
    let reconcile = disk.worktree_reconcile_interval();
    let mut next_reconcile = Instant::now().checked_add(reconcile);
    let mut pause = None;
    while !control.stopped() {
        let reconcile_due = next_reconcile.is_some_and(|at| Instant::now() >= at);
        if reconcile_due && worker.replacement_sources_changed() {
            // File events can be missed (a write through a hard link or another
            // host on a network volume); only a real difference fences requests.
            control.rescan();
        }
        if last_drain.elapsed() >= Duration::from_millis(500) {
            if let Err(std::sync::mpsc::TrySendError::Disconnected(_)) = drain.try_send(()) {
                return Err(io::Error::other("workspace change monitoring stopped"));
            }
            worker.ticket.opener.validate_binding()?;
            last_drain = Instant::now();
        }
        match worker.owner.diagnostics().worktree_generation()? {
            Some(generation) if !control.owner.disk_gate().is_frozen() => {
                let (base, published, index) = {
                    let p = lock_recover(&control.published);
                    (p.base, p.sequence, p.index.clone())
                };
                if generation != base
                    || published != control.sequence.load(Ordering::Acquire)
                    || worker.profile_changed(index.as_deref())
                {
                    drop(index);
                    let before = control.pool.completed_vectors();
                    // Salsa unwinds a deferred read whose revision moved.
                    // Retry the entire publication just like a raced file read.
                    let update =
                        salsa::Cancelled::catch(std::panic::AssertUnwindSafe(|| worker.update()))
                            .unwrap_or_else(|_| Err(interrupted()));
                    match update {
                        Ok(()) => pause = None,
                        Err(e) if e.kind() == io::ErrorKind::OutOfMemory && pause.is_none() => {
                            // The failed attempt has released all disk locks and
                            // permits. Reconcile from scratch after the batch.
                            pause = Some(
                                control
                                    .pool
                                    .pause_vectors(before, || control.stopped())
                                    .ok_or(e)?,
                            );
                            control.rescan();
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                            control.rescan();
                        }
                        Err(e) => return Err(e),
                    }
                } else if let Some(index) = index {
                    if Instant::now() >= next_retry {
                        worker.start_vectors(index)?;
                        next_retry = Instant::now() + Duration::from_millis(300);
                    }
                }
            }
            _ if worker.owner.diagnostics().try_invalid_configuration().is_some() => {
                // The owner freezes publications on an invalid config: keep the last-good
                // publication addressable instead of leaving queued events unmatched.
                let (sequence, _) = control.take_pending();
                lock_recover(&control.published).sequence = sequence;
            }
            _ => {}
        }
        if reconcile_due {
            // Pace from the completed pass so a slow full scan cannot starve the
            // vector scheduler's otherwise-reachable branch on every iteration.
            next_reconcile = Instant::now().checked_add(reconcile);
        }
        let _ = events.recv_timeout(Duration::from_millis(100));
    }
    Ok(())
}

impl Builder<'_> {
    // A busy engine is distinct from an explicitly removed provider. Contention
    // must not discard compatible paid vectors or rebuild the view.
    fn embedder(&self) -> Result<Option<bsl_search::Embedder>, ()> {
        if self.ticket.budget.is_none() {
            return Ok(None);
        }
        let guard = self.owner.search_engine().try_snapshot().ok_or(())?;
        Ok(guard.as_ref().and_then(|engine| engine.embedder_clone()))
    }

    fn replacement_sources_changed(&self) -> bool {
        use std::collections::HashMap;
        if self.control.stopped()
            || self.ticket.view.replacements.iter().any(|root| {
                stdx::read_gate::is_paused_tree(&root.declared)
                    || stdx::read_gate::is_paused_tree(&root.canonical)
            })
        {
            return false;
        }
        let Ok(snapshot) = self.disk.workspace_snapshot() else { return false };
        let Some(opener) = snapshot.disk_file_opener() else { return false };
        let forms: HashMap<_, _> = snapshot.ordinary_form_fingerprints.iter().cloned().collect();
        let mut expected = HashMap::new();
        for file in &snapshot.files {
            if self.control.stopped() {
                return false;
            }
            if file.root_id != base_db::BSL_SOURCE_ROOT
                && file.root_id != base_db::METADATA_SOURCE_ROOT
            {
                continue;
            }
            if !self
                .ticket
                .view
                .replacements
                .iter()
                .any(|root| root.relative_path(&file.path).is_some())
            {
                continue;
            }
            expected.insert(file.path.clone(), file.state);
            match file.state {
                DiskFileState::Readable { revision: 0 } => {
                    let current = bsl_metadata::inspection_sources::binary_fingerprint_with(
                        &file.path,
                        &bsl_conventions::RealFs,
                        |path| opener.open(path),
                    )
                    .ok();
                    if self.control.stopped() {
                        return false;
                    }
                    if !file.path.exists() || forms.get(&file.path).cloned().flatten() != current {
                        return true;
                    }
                }
                DiskFileState::Readable { revision } => {
                    match base_db::read_disk_revision_with(|| opener.open(&file.path)) {
                        Ok((actual, _)) if actual == revision => {}
                        _ if self.control.stopped() => return false,
                        _ => return true,
                    }
                }
                DiskFileState::Unreadable | DiskFileState::ProtectedBinary => {
                    match base_db::read_disk_revision_with(|| opener.open(&file.path)) {
                        Ok(_) => return true,
                        Err(_) if self.control.stopped() => return false,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => return true,
                        Err(error) => {
                            let is_protected = error.kind() == io::ErrorKind::InvalidData
                                && opener.open(&file.path).ok().is_some_and(|mut f| {
                                    let mut h = [0u8; 8];
                                    std::io::Read::read_exact(&mut f, &mut h).is_ok()
                                        && bsl_metadata::source_layout::is_protected_module_bytes(
                                            &h,
                                        )
                                });
                            if is_protected != (file.state == DiskFileState::ProtectedBinary) {
                                return true;
                            }
                        }
                    }
                }
                DiskFileState::Deleted => {}
            }
        }
        for (path, stored) in &forms {
            if self.control.stopped() {
                return false;
            }
            if !self.ticket.view.replacements.iter().any(|root| root.relative_path(path).is_some())
            {
                continue;
            }
            let current = bsl_metadata::inspection_sources::binary_fingerprint_with(
                path,
                &bsl_conventions::RealFs,
                |path| opener.open(path),
            )
            .ok();
            if self.control.stopped() {
                return false;
            }
            if !path.exists() || current != *stored {
                return true;
            }
            expected.insert(path.clone(), DiskFileState::Readable { revision: 0 });
        }
        let exclusions = self.ticket.view.project.source_exclusions();
        for root in &self.ticket.view.replacements {
            let Ok(reader) = WorktreeRootReader::new(root, exclusions) else { return true };
            let mut stack = vec![root.canonical.clone()];
            let mut seen = HashSet::new();
            while let Some(dir) = stack.pop() {
                if !seen.insert(dir.clone()) {
                    continue;
                }
                let Ok(entries) = reader.read_dir(&dir) else { return true };
                for entry in entries {
                    let Ok(name) = entry else { return true };
                    let path = dir.join(name);
                    if project_model::workspace_walk::path_crosses_a_link_cycle(&path) {
                        continue;
                    }
                    if exclusions.is_excluded_resolved(&path) {
                        continue;
                    }
                    let Ok(meta) = std::fs::symlink_metadata(&path) else { return true };
                    if meta.is_dir() {
                        stack.push(path);
                        continue;
                    }
                    if !meta.is_file() && !meta.file_type().is_symlink() {
                        continue;
                    }
                    if !matches!(root.permits_path(&path, exclusions), Ok(true)) {
                        continue;
                    }
                    let canonical = path.canonicalize().ok();
                    if expected.contains_key(&path)
                        || canonical.as_ref().is_some_and(|path| expected.contains_key(path))
                    {
                        continue;
                    }
                    let role_path = canonical.as_deref().unwrap_or(&path);
                    if project_model::file_role(role_path) != project_model::FileRole::Ignored {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn embedding_batch_size(&self) -> Option<usize> {
        self.ticket.budget?;
        let engine = self.owner.search_engine().try_snapshot()?;
        engine.as_ref().map(|engine| engine.embedding_batch_size())
    }

    fn profile_changed(&self, index: Option<&SessionIndex>) -> bool {
        let Some(index) = index else { return false };
        match self.embedder() {
            Ok(Some(current)) => !index.search.accepts_query_profile(&current),
            Ok(None) => index.search.query_embedder().is_some(),
            Err(()) => false,
        }
    }

    fn update(&mut self) -> io::Result<()> {
        let control = self.control;
        let cancelled = || control.stopped();
        let pool = self.ticket.storage.pool.clone();
        let _permit = pool.acquire(cancelled)?;
        let (sequence, pending) = control.take_pending();
        let mut full = pending.full;
        let mut changed = pending.paths;
        self.ticket.opener.validate_binding()?;
        changed.sort();
        changed.dedup();
        let tracked = self.disk.workspace_snapshot().ok();
        let missing_replaces_sources = changed.iter().any(|path| {
            !path.exists()
                && (control
                    .view
                    .replacements
                    .iter()
                    .any(|root| path == &root.declared || path == &root.canonical)
                    || tracked.as_ref().is_some_and(|snapshot| {
                        snapshot.files.iter().any(|file| file.path.starts_with(path))
                    }))
        });
        if self.watcher.is_none()
            || full
            || changed.iter().any(|path| path.is_dir())
            || missing_replaces_sources
        {
            // Release the previous watcher before creating the replacement so FSEvents
            // roots (capped at RLIMIT_NOFILE / 12 in notify 9) do not overlap; mark
            // `full` so edits during the brief gap are refreshed below.
            if self.watcher.take().is_some() {
                full = true;
            }
            let charge = pool.reserve(0)?;
            self.watcher = Some(watch(control, charge)?);
        }
        let (previous_base, previous, prior) = {
            let p = lock_recover(&control.published);
            (p.base, p.generation, p.index.clone())
        };
        let _base_read = control.owner.disk_gate().try_read().map_err(|_| interrupted())?;
        // Snapshot vectors contain independent path copies. Reserve their
        // working set before cloning the catalog, including on journal replay.
        let _snapshot =
            pool.reserve(WorktreeBackend::storage_estimate(&control.owner.catalog()))?;
        let publication = self
            .owner
            .diagnostics()
            .try_worktree_publication(previous_base)
            .ok_or_else(interrupted)?;
        let base = publication.snapshot;
        let project = publication.project;
        let shared_holes: Vec<String> = publication
            .holes
            .into_iter()
            .filter(|path| {
                !control.view.replacements.iter().any(|root| root.covers_original(Path::new(path)))
            })
            .collect();
        let bindings: Vec<_> = control
            .view
            .bindings
            .iter()
            .map(|binding| (binding.name.clone(), binding.declared.clone()))
            .collect();
        let fresh_view = project.with_worktree_extensions(&bindings).map_err(io::Error::other)?;
        let resident_project = fresh_view.project;
        self.ticket.cache.verify_project(&project)?;
        let excluded = self.ticket.cache.exclusions(&project.root);
        let (roots, rejected) = crate::project::workspace_roots(&resident_project, &excluded);
        if !rejected.is_empty() {
            return Err(io::Error::other("ambiguous roots for worktree sources"));
        }
        let guard = self
            .disk
            .disk_gate
            .begin_write(Duration::from_secs(5), &cancelled)
            .map_err(|_| interrupted())?;
        let saved = self.disk.take_worktree_backend();
        let changes = publication.changes;
        let view = &control.view;
        let mut reserve =
            |bytes: usize| self.ticket.storage.grow(pool::INITIAL.saturating_add(bytes));
        let mut backend = match (saved, changes) {
            (Some(mut backend), Some(changes)) => {
                WorktreeBackend::replay(
                    &mut backend,
                    view,
                    &base,
                    &changes,
                    &mut reserve,
                    cancelled,
                )?;
                if full {
                    changed = view.replacements.iter().map(|r| r.canonical.clone()).collect();
                }
                if !changed.is_empty() {
                    WorktreeBackend::refresh(
                        &mut backend,
                        view,
                        &changed,
                        &mut reserve,
                        cancelled,
                    )?;
                }
                backend
            }
            (old, _) => {
                // All session readers drained. Drop this storage before reusing its
                // reservation, preserving only the document path interner.
                drop(old);
                let mut backend = WorktreeBackend::prepare(
                    &base,
                    view,
                    self.disk.catalog.clone(),
                    &mut reserve,
                    cancelled,
                )?;
                if previous != 0 {
                    backend.publish_full_rebuild_from(previous);
                }
                backend
            }
        };
        if cancelled() || control.base_generation() != Some(base.generation) {
            return Err(interrupted());
        }
        let mut current = backend.snapshot();
        if previous == current.generation && previous_base != base.generation {
            // Moving the masked base changes which shared hits are valid even if
            // none of the session's semantic inputs changed.
            backend.publish_full_rebuild_from(previous);
            current = backend.snapshot();
        }
        let reuse_index = current.generation == previous
            && previous_base == base.generation
            && prior.as_ref().is_some_and(|index| !self.profile_changed(Some(index)));
        let index = if let Some(search) = &self.search {
            if reuse_index {
                prior
            } else {
                let (shared, _) = crate::project::workspace_roots(&project, &excluded);
                let files =
                    IndexInputs { base: &base, current: &current, roots: roots.clone(), shared };
                Some(self.index(&backend, files, search, prior.as_deref(), shared_holes.len())?)
            }
        } else {
            None
        };
        WorktreeBackend::validate_binding(&backend)?;
        if control.base_generation() != Some(base.generation)
            || cancelled()
            || sequence != control.sequence.load(Ordering::Acquire)
        {
            return Err(interrupted());
        }
        self.ticket.storage.resize(
            pool::INITIAL.saturating_add(WorktreeBackend::storage_estimate(&self.disk.catalog)),
        )?;
        self.disk.publish_worktree(backend, &current, roots, resident_project, shared_holes);
        let mut published = lock_recover(&control.published);
        if cancelled() {
            return Err(interrupted());
        }
        *published = Publication {
            sequence,
            generation: current.generation,
            base: base.generation,
            index,
            failed: None,
        };
        drop(published);
        guard.finish();
        crate::workspace_handle::notify_generation(self.disk, current.generation);
        tracing::debug!(
            session = self.ticket.id,
            base = base.generation,
            generation = current.generation,
            reserved_bytes = pool.used(),
            "published worktree disk view"
        );
        Ok(())
    }

    fn index(
        &self,
        backend: &WorkspaceBackend,
        input: IndexInputs<'_>,
        search: &WorktreeSearchSession,
        previous: Option<&SessionIndex>,
        shared_unreadable: usize,
    ) -> io::Result<Arc<SessionIndex>> {
        let generation = input.current.generation;
        let topology = crate::graph::scan::topology_u64(&input.current.configs);
        let mut charge = self.ticket.storage.pool.reserve(
            input.current.files.len().saturating_mul(384).saturating_add(search.estimated_bytes()),
        )?;
        let cancelled = || self.control.stopped();
        let mut files = SessionFiles::build(
            self.ticket.view.clone(),
            input.base,
            input.current,
            input.shared,
            input.roots,
            &mut charge,
            &cancelled,
        )?;
        files.add_unreadable(shared_unreadable);
        let search = search
            .prepare_cancellable(
                files.modules.iter().map(|(key, text)| (key.clone(), text.as_ref())),
                // A busy shared engine cannot invalidate paid vectors. Reuse the
                // profile for preparation and check the live profile on every send.
                self.embedder()
                    .unwrap_or_else(|_| previous.and_then(|i| i.search.query_embedder())),
                previous.map(|index| index.search.as_ref()),
                cancelled,
            )
            .map_err(io::Error::other)?;
        let graph = SessionGraph::build(self.ticket.id, generation, &files, backend, cancelled)?;
        charge.resize(
            files
                .estimated_bytes()
                .saturating_add(search.estimated_bytes())
                .saturating_add(graph.estimated_bytes()),
        )?;
        Ok(Arc::new(SessionIndex {
            session_id: self.ticket.id,
            generation,
            topology,
            files,
            graph,
            search,
            shared_search_db: Some(self.ticket.cache.search_db_path()),
            _charge: charge,
            vectors: Mutex::default(),
            embedding: AtomicBool::new(false),
        }))
    }

    fn start_vectors(&self, index: Arc<SessionIndex>) -> io::Result<()> {
        if self.ticket.budget.is_none()
            || index.embedding.load(Ordering::Acquire)
            || !matches!(
                index.search.status().reason,
                Some(WorktreeVectorError::Pending | WorktreeVectorError::MemoryLimit)
            )
        {
            return Ok(());
        }
        let Some(batch_size) = self.embedding_batch_size() else { return Ok(()) };
        let pool = &self.ticket.storage.pool;
        let Some(permit) = pool.try_vector() else { return Ok(()) };
        let Ok(reservation) = pool.reserve(index.search.vector_reserve_bytes()) else {
            index.search.defer_for_memory();
            return Ok(());
        };
        let control = Arc::downgrade(self.control);
        let live = self.control.owners.enter();
        let owner = self.owner.clone();
        let publication = Arc::downgrade(&index);
        let search = Arc::downgrade(&index.search);
        let before = index.search.estimated_bytes();
        index.embedding.store(true, Ordering::Release);
        let spawned =
            std::thread::Builder::new().name("bsl-worktree-embed".into()).spawn(move || {
                let _live = live;
                let _permit = permit;
                let cancel_embed = control.clone();
                let _cancel_gate = stdx::read_gate::with_thread_cancel(move || {
                    cancel_embed.upgrade().is_none_or(|c| c.stopped())
                });
                // Even if the generation has already retired, release the
                // temporary HTTP charge before waking a waiting publisher.
                let mut retained = reservation;
                let _ =
                    WorktreeSearchIndex::embed_pending_with_batch(&search, batch_size, |sources| {
                        use crate::workspace_lease::LeaseOperationOutcome;
                        let control = control.upgrade().ok_or(WorktreeVectorError::Cancelled)?;
                        let current =
                            publication.upgrade().ok_or(WorktreeVectorError::Cancelled)?;
                        if control.stopped() {
                            return Err(WorktreeVectorError::Cancelled);
                        }
                        let p = lock_recover(&control.published);
                        if !p
                            .index
                            .as_ref()
                            .is_some_and(|published| Arc::ptr_eq(published, &current))
                        {
                            return Err(WorktreeVectorError::Cancelled);
                        }
                        let base = p.base;
                        drop(p);
                        if sources.iter().any(|key| !current.files.saved_input_matches(key)) {
                            control.rescan();
                            return Err(WorktreeVectorError::Cancelled);
                        }
                        if control.owner.disk_gate().is_frozen() {
                            return Err(WorktreeVectorError::Busy);
                        }
                        if control.owner.try_ready_generation().ok_or(WorktreeVectorError::Busy)?
                            != base
                        {
                            return Err(WorktreeVectorError::Cancelled);
                        }
                        control.validate_binding().map_err(|_| WorktreeVectorError::Cancelled)?;
                        let lease = owner.workspace_lease();
                        if !lease.is_managed()
                            || lease.is_superseded()
                            || lease.coordination_failed()
                            || lease.is_released()
                            || !lease.scope_matches_project()
                        {
                            return Err(WorktreeVectorError::OwnerLost);
                        }
                        match lease
                            .publish_short(&mut (), |_| Ok::<_, std::convert::Infallible>(()))
                        {
                            LeaseOperationOutcome::Applied(()) => {}
                            LeaseOperationOutcome::TransientRefusal => {
                                return Err(WorktreeVectorError::Busy)
                            }
                            LeaseOperationOutcome::Superseded
                            | LeaseOperationOutcome::Released
                            | LeaseOperationOutcome::OperationError(_) => {
                                return Err(WorktreeVectorError::OwnerLost)
                            }
                        }
                        let engines = owner
                            .search_engine()
                            .try_snapshot()
                            .ok_or(WorktreeVectorError::Busy)?;
                        let Some(embedder) =
                            engines.as_ref().and_then(|engine| engine.embedder_clone())
                        else {
                            return Err(WorktreeVectorError::ProviderUnavailable);
                        };
                        if !current.search.accepts_query_profile(&embedder) {
                            return Err(WorktreeVectorError::Cancelled);
                        }
                        if !lock_recover(&control.published)
                            .index
                            .as_ref()
                            .is_some_and(|published| Arc::ptr_eq(published, &current))
                        {
                            return Err(WorktreeVectorError::Cancelled);
                        }
                        Ok(())
                    });
                if let Some(index) = publication.upgrade() {
                    let _ = retained.resize(index.search.estimated_bytes().saturating_sub(before));
                    *lock_recover(&index.vectors) = Some(retained);
                    index.embedding.store(false, Ordering::Release);
                }
            });
        if spawned.is_err() {
            index.search.defer_for_memory();
            index.embedding.store(false, Ordering::Release);
        }
        Ok(())
    }
}

struct IndexInputs<'a> {
    base: &'a WorkspaceSnapshot,
    current: &'a WorkspaceSnapshot,
    roots: bsl_search::WorkspaceRoots,
    shared: bsl_search::WorkspaceRoots,
}

#[cfg(test)]
mod tests {
    use super::relevant_event_path;

    #[test]
    fn ignored_events_do_not_invalidate_a_session() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let log = dir.path().join("build.log");
        std::fs::write(&log, "log").unwrap();
        assert!(!relevant_event_path(&log));
        let module = dir.path().join("Module.bsl");
        std::fs::write(&module, "Procedure P()\nEndProcedure").unwrap();
        assert!(relevant_event_path(&module));
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        assert!(relevant_event_path(&sub));
        std::fs::remove_file(&log).unwrap();
        assert!(relevant_event_path(&log), "a vanished path may be a moved directory");
    }
}
