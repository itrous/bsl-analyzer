use std::{
    cell::RefCell,
    fs,
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, OnceLock,
    },
    time::{Duration, Instant},
};

use crossbeam_channel::{
    bounded, select, unbounded, Receiver, RecvTimeoutError, Sender, TrySendError,
};
use notify::{Config, EventKind, EventKindMask, RecommendedWatcher, RecursiveMode, Watcher};
use paths::{AbsPath, AbsPathBuf, Utf8PathBuf};
use rustc_hash::{FxHashMap, FxHashSet};
use stdx::read_gate::{self, Wait};
use vfs::loader::{self, LoadingProgress};
use walkdir::WalkDir;

const LOADED_CHUNK_BYTES: usize = 64 * 1024 * 1024;

const WATCH_ONLY_CHUNK_PATHS: usize = 4096;

/// How often a loader that holds deferred paths looks at the pause gate when nothing else
/// wakes it. Only ever armed while something is deferred, so an idle loader still blocks.
const RESUME_POLL: Duration = Duration::from_millis(250);

/// Env override for the directory-scan reader pool size (see [`reader_count`]).
const READERS_ENV: &str = "BSL_VFS_READERS";

/// Bound on paths queued to the reader pool. A path is a cheap `AbsPathBuf`; a
/// generous queue keeps readers fed past short walk stalls without unbounded
/// memory. The loader drains a result whenever this fills (backpressure).
const READER_PATHS_BOUND: usize = 512;

/// Bound on read results buffered back from the pool. Each is `(path, bytes)`;
/// at ~57 KB average that caps in-flight read memory at ~15 MB plus outliers,
/// on top of the single 64 MB chunk buffer the loader accumulates.
const READER_RESULTS_BOUND: usize = 256;

/// Number of reader threads for a directory scan: `available_parallelism`
/// clamped to `[2, 8]`, overridable via `BSL_VFS_READERS`. These are dedicated
/// `std`/`stdx` threads, never the global rayon pool — a pool thread parked on
/// the bounded loader channel is a work-stealing deadlock window (see the
/// comment in `NotifyActor::run`).
fn reader_count() -> usize {
    static CACHED: OnceLock<usize> = OnceLock::new();
    *CACHED.get_or_init(|| {
        if let Ok(raw) = std::env::var(READERS_ENV) {
            match raw.parse::<usize>() {
                Ok(parsed) => {
                    let clamped = parsed.clamp(1, 32);
                    tracing::info!(readers = clamped, raw = %raw, "Resolved BSL_VFS_READERS");
                    return clamped;
                }
                Err(_) => tracing::warn!(
                    raw = %raw,
                    "BSL_VFS_READERS is not a valid usize; falling back to default",
                ),
            }
        }
        std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).clamp(2, 8)
    })
}

#[derive(Debug)]
pub struct NotifyHandle {
    sender: Sender<Message>,
    shutdown: Arc<AtomicBool>,
    _thread: stdx::thread::JoinHandle,
}

impl Drop for NotifyHandle {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
    }
}

#[derive(Debug)]
enum Message {
    Config(loader::Config),
    Invalidate(AbsPathBuf),
    WatchOnlyFiles(Vec<AbsPathBuf>),
}

impl loader::Handle for NotifyHandle {
    fn spawn(sender: loader::Sender) -> NotifyHandle {
        let shutdown = Arc::new(AtomicBool::new(false));
        let actor = NotifyActor::new(sender, Arc::clone(&shutdown));
        let (sender, receiver) = unbounded::<Message>();
        let thread = stdx::thread::Builder::new(stdx::thread::ThreadIntent::Worker, "VfsLoader")
            .spawn(move || actor.run(receiver))
            .expect("failed to spawn thread");
        NotifyHandle { sender, shutdown, _thread: thread }
    }

    fn set_config(&mut self, config: loader::Config) {
        self.sender.send(Message::Config(config)).unwrap();
    }

    fn set_watch_only_files(&mut self, files: Vec<AbsPathBuf>) {
        self.sender.send(Message::WatchOnlyFiles(files)).unwrap();
    }

    fn invalidate(&mut self, path: AbsPathBuf) {
        self.sender.send(Message::Invalidate(path)).unwrap();
    }

    fn load_sync(&mut self, path: &AbsPath) -> Option<Vec<u8>> {
        read_blocking(path, &|| self.shutdown.load(Ordering::Relaxed))
    }
}

type NotifyEvent = notify::Result<notify::Event>;

/// A live watcher together with the registrations standing on it. One value because
/// they share a fate: a registration exists only for as long as the watcher holding
/// it, so a dropped watcher must take every record with it.
struct WatchState {
    watcher: RecommendedWatcher,
    registered: std::collections::BTreeMap<PathBuf, RecursiveMode>,
    /// Canonical target recorded when each path was watched on macOS, so retargeting a
    /// symlink can still unwatch the previous canonical FSEvents key and events reported
    /// under one alias spelling can be mapped back to sibling watched spellings.
    #[cfg(target_os = "macos")]
    canonical_at_watch: FxHashMap<PathBuf, PathBuf>,
    /// Ancestor directories watched recursively on macOS after consolidating sibling
    /// watches to stay within `notify 9`'s `RLIMIT_NOFILE / 12` FSEvents path budget.
    #[cfg(target_os = "macos")]
    consolidated_roots: FxHashSet<PathBuf>,
}

#[cfg(target_os = "macos")]
enum WatchRecordResult {
    Watched(Vec<PathBuf>),
    BudgetExhausted(Vec<PathBuf>),
    Gone,
    Failed,
}

impl WatchState {
    fn new(watcher: RecommendedWatcher) -> Self {
        Self {
            watcher,
            registered: std::collections::BTreeMap::new(),
            #[cfg(target_os = "macos")]
            canonical_at_watch: FxHashMap::default(),
            #[cfg(target_os = "macos")]
            consolidated_roots: FxHashSet::default(),
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn watch_and_record(&mut self, target: PathBuf, mode: RecursiveMode) {
        match self.watcher.watch(&target, mode) {
            Ok(()) => {
                self.registered.insert(target, mode);
            }
            Err(err) => {
                log_notify_error::<()>(Err(err));
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn watch_and_record(
        &mut self,
        target: PathBuf,
        mode: RecursiveMode,
        has_exclusion_below: impl Fn(&Path) -> bool,
        log_budget_error: bool,
    ) -> WatchRecordResult {
        if mode == RecursiveMode::NonRecursive {
            if let Ok(canon) = fs::canonicalize(&target) {
                // `notify 9` keys FSEvents watches by canonical path and replaces
                // `is_recursive` on re-watch; avoid downgrading a co-canonical recursive
                // watch via a *different* non-recursive sibling alias (`other != &target`).
                // Self-downgrade (`other == &target`) must still reach the backend so a
                // newly narrowed root stops watching excluded subtrees.
                let already_recursive = self.canonical_at_watch.iter().any(|(other, c)| {
                    other != &target
                        && c == &canon
                        && self.registered.get(other) == Some(&RecursiveMode::Recursive)
                        && fs::canonicalize(other).ok().as_deref() == Some(canon.as_path())
                });
                if already_recursive {
                    self.canonical_at_watch.insert(target.clone(), canon);
                    self.registered.insert(target, mode);
                    return WatchRecordResult::Watched(Vec::new());
                }
            }
        }
        match self.watcher.watch(&target, mode) {
            Ok(()) => {
                if let Ok(canon) = fs::canonicalize(&target) {
                    self.canonical_at_watch.insert(target.clone(), canon);
                }
                self.registered.insert(target, mode);
                WatchRecordResult::Watched(Vec::new())
            }
            Err(err) if matches!(err.kind, notify::ErrorKind::MaxFilesWatch) => {
                match self.consolidate_macos_watch(&target, mode, has_exclusion_below) {
                    Ok(displaced) => WatchRecordResult::Watched(displaced),
                    Err(displaced) => {
                        if log_budget_error {
                            log_notify_error::<()>(Err(err));
                        }
                        WatchRecordResult::BudgetExhausted(displaced)
                    }
                }
            }
            Err(err) => {
                // `notify 9`'s FSEvents backend reports `ErrorKind::PathNotFound` for
                // `!path.exists()`, which conflates `NotFound` with `PermissionDenied`.
                // Probe disk directly so only a provably absent path counts as `Gone`.
                if fs::metadata(&target)
                    .is_err_and(|io_err| io_err.kind() == std::io::ErrorKind::NotFound)
                {
                    WatchRecordResult::Gone
                } else {
                    if log_budget_error {
                        log_notify_error::<()>(Err(err));
                    }
                    WatchRecordResult::Failed
                }
            }
        }
    }

    /// Collapse sibling macOS FSEvents watches under their deepest safe common ancestor
    /// when `notify 9`'s `fsevents_path_budget` (`RLIMIT_NOFILE / 12`) refuses another
    /// root. Skips ancestors with hard exclusions below them, only consolidates children
    /// reached without traversing symlinks and without live sibling aliases (so alias
    /// spellings are never lost), and returns any lower-level displaced children not
    /// covered by the eventually watched ancestor.
    #[cfg(target_os = "macos")]
    fn consolidate_macos_watch(
        &mut self,
        target: &Path,
        mode: RecursiveMode,
        has_exclusion_below: impl Fn(&Path) -> bool,
    ) -> Result<Vec<PathBuf>, Vec<PathBuf>> {
        let Ok(target_canon) = fs::canonicalize(target) else { return Err(Vec::new()) };
        let mut candidate = target.parent();
        let mut removed_children: Vec<PathBuf> = Vec::new();
        while let Some(ancestor) = candidate {
            if !ancestor.is_dir() || has_exclusion_below(ancestor) {
                candidate = ancestor.parent();
                continue;
            }
            let Ok(ancestor_canon) = fs::canonicalize(ancestor) else {
                candidate = ancestor.parent();
                continue;
            };
            let target_covered_by_ancestor = target
                .strip_prefix(ancestor)
                .ok()
                .is_some_and(|rel| ancestor_canon.join(rel) == target_canon);
            if target_covered_by_ancestor && self.consolidated_roots.contains(ancestor) {
                removed_children.retain(|p| {
                    !p.strip_prefix(ancestor).ok().is_some_and(|rel| {
                        fs::canonicalize(p).ok().is_some_and(|c| ancestor_canon.join(rel) == c)
                    })
                });
                return Ok(removed_children);
            }
            let children: Vec<PathBuf> = self
                .registered
                .range::<Path, _>((std::ops::Bound::Included(ancestor), std::ops::Bound::Unbounded))
                .take_while(|(p, _)| p.starts_with(ancestor))
                .filter(|(p, _)| {
                    p.strip_prefix(ancestor).ok().is_some_and(|rel| {
                        self.canonical_at_watch.get(*p).is_some_and(|c| {
                            ancestor_canon.join(rel) == *c
                                && !self
                                    .canonical_at_watch
                                    .iter()
                                    .any(|(other, other_c)| other != *p && other_c == c)
                        })
                    })
                })
                .map(|(p, _)| p.clone())
                .collect();
            let enough_slots =
                if target_covered_by_ancestor { !children.is_empty() } else { children.len() >= 2 };
            if enough_slots {
                for child in &children {
                    let _ = self.unwatch_macos_entry(child);
                    self.registered.remove(child);
                    self.consolidated_roots.remove(child);
                    removed_children.push(child.clone());
                }
                if self.watcher.watch(ancestor, RecursiveMode::Recursive).is_ok() {
                    self.canonical_at_watch.insert(ancestor.to_path_buf(), ancestor_canon.clone());
                    self.registered.insert(ancestor.to_path_buf(), RecursiveMode::Recursive);
                    self.consolidated_roots.insert(ancestor.to_path_buf());
                    // Drop any displaced children actually covered by `ancestor`; retain any
                    // displaced from a lower symlinked ancestor so the caller re-queues them.
                    removed_children.retain(|p| {
                        !p.strip_prefix(ancestor).ok().is_some_and(|rel| {
                            fs::canonicalize(p).ok().is_some_and(|c| ancestor_canon.join(rel) == c)
                        })
                    });
                    if target_covered_by_ancestor {
                        return Ok(removed_children);
                    }
                    // Freed slots by consolidating real-path siblings; retry watching the
                    // symlink target directly so its alias spelling stays intact.
                    if self.watcher.watch(target, mode).is_ok() {
                        self.canonical_at_watch.insert(target.to_path_buf(), target_canon);
                        self.registered.insert(target.to_path_buf(), mode);
                        return Ok(removed_children);
                    }
                    return Err(removed_children);
                }
            }
            candidate = ancestor.parent();
        }
        Err(removed_children)
    }

    #[cfg(target_os = "macos")]
    fn unwatch_macos_entry(&mut self, target: &Path) -> notify::Result<()> {
        let Some(old_canon) = self.canonical_at_watch.remove(target) else {
            if !self.registered.contains_key(target) {
                return Ok(());
            }
            return self.watcher.unwatch(target);
        };
        // Checked BEFORE unwatching: if another live registration shares this
        // canonical FSEvents key, unwatching `target` (even after deletion, via
        // `reported_path`) would strip the surviving alias. Re-anchor FSEvents on the
        // surviving spelling instead, preferring a Recursive peer if one exists.
        let mut stale_peers = Vec::new();
        let mut live_survivor: Option<(PathBuf, RecursiveMode)> = None;
        for (p, canon) in &self.canonical_at_watch {
            if canon == &old_canon {
                if fs::canonicalize(p).ok().as_deref() == Some(old_canon.as_path()) {
                    let mode =
                        self.registered.get(p).copied().unwrap_or(RecursiveMode::NonRecursive);
                    if live_survivor.as_ref().is_none_or(|(_, prev)| {
                        *prev != RecursiveMode::Recursive && mode == RecursiveMode::Recursive
                    }) {
                        live_survivor = Some((p.clone(), mode));
                    }
                } else {
                    stale_peers.push(p.clone());
                }
            }
        }
        if let Some((survivor, mode)) = live_survivor {
            let _ = self.watcher.watch(&survivor, mode);
            return Ok(());
        }
        for stale in stale_peers {
            self.canonical_at_watch.remove(&stale);
            self.registered.remove(&stale);
        }
        if fs::symlink_metadata(target).is_ok()
            && fs::canonicalize(target).ok().as_deref() != Some(old_canon.as_path())
        {
            // Avoid calling `unwatch(target)` while `target` resolves elsewhere, and
            // avoid calling `unwatch(&old_canon)` if `old_canon` itself now resolves
            // to another live directory (e.g. a symlink replacing the old directory).
            let old_canon_repointed =
                fs::canonicalize(&old_canon).is_ok_and(|resolved| resolved != old_canon);
            if !old_canon_repointed {
                return self.watcher.unwatch(&old_canon);
            }
            return Ok(());
        }
        self.watcher.unwatch(target)
    }

    fn unwatch_and_remove(&mut self, target: &Path) {
        #[cfg(target_os = "macos")]
        let result = self.unwatch_macos_entry(target);
        #[cfg(not(target_os = "macos"))]
        let result = self.watcher.unwatch(target);
        log_notify_error(result);
        self.registered.remove(target);
        #[cfg(target_os = "macos")]
        self.consolidated_roots.remove(target);
    }
}

struct NotifyActor {
    sender: loader::Sender,
    shutdown: Arc<AtomicBool>,
    watched_file_entries: FxHashSet<AbsPathBuf>,
    watched_only_file_entries: FxHashSet<AbsPathBuf>,
    /// Case-insensitive filename index keyed by parent directory so `is_watched_only_file`
    /// stays O(1) with zero allocation on miss for ordinary `.bsl` events.
    watched_only_ci_by_parent: FxHashMap<PathBuf, Vec<String>>,
    /// Explicitly configured sibling search parent directories watched non-recursively
    /// for newly created or moved EDT sibling projects.
    watched_only_dirs: FxHashSet<AbsPathBuf>,
    /// Exact watch-only manifest paths discovered dynamically for newly appeared
    /// sibling directories under `watched_only_dirs` so stepwise creation
    /// (`mkdir ext` → `mkdir DT-INF` → `write PROJECT.PMF`) is observed without
    /// recursive walks.
    dynamic_watch_only_entries: RefCell<FxHashSet<AbsPathBuf>>,
    dynamic_watch_only_ci_by_parent: RefCell<FxHashMap<PathBuf, Vec<String>>>,
    dynamic_watch_only_dirs: RefCell<FxHashSet<AbsPathBuf>>,
    watched_dir_entries: Vec<loader::Directories>,
    /// Behind a `RefCell` because registration happens from inside the scan, where
    /// the actor is borrowed immutably by the closures reporting progress — and
    /// registering as the scan reaches each path is the whole point: a path
    /// registered afterwards is blind to everything written in between.
    watcher: Option<(RefCell<WatchState>, Receiver<NotifyEvent>)>,
    /// Paths from file-system events whose content the pause gate refused to read. Re-routed
    /// through the same classification as a live event once their root is open again, so the
    /// consumer converges without a restart. Behind `RefCell` for the same reason as `watcher`:
    /// the directory scan that defers runs with the actor borrowed immutably.
    deferred_events: RefCell<FxHashSet<AbsPathBuf>>,
    /// Subtree removals refused while paused. Kept apart from the deduplicated event set:
    /// a later creation of the same path re-enters as an appeared directory, and both the
    /// removal of the old subtree and the scan of the new one must still be delivered.
    deferred_removed_subtrees: RefCell<FxHashSet<AbsPathBuf>>,
    /// Deferred event paths that named an appeared directory (`Create`/`Rename`), whose
    /// moved-in contents must be scanned when the pause lifts.
    deferred_appeared: RefCell<FxHashSet<AbsPathBuf>>,
    /// Paths of explicit `invalidate` requests refused the same way; read as asked, with no
    /// classification, once open.
    deferred_invalidations: RefCell<FxHashSet<AbsPathBuf>>,
    /// Source roots registered on this actor's behalf for the active config.
    owned_roots: RefCell<FxHashSet<AbsPathBuf>>,
    /// Logical watch paths refused on macOS with `ErrorKind::MaxFilesWatch` when no
    /// local consolidation could free slots. Stored as logical paths (not resolved parent
    /// directories or old modes) so retry re-evaluates `watch_target` and exclusions fresh.
    #[cfg(target_os = "macos")]
    pending_budget_paths: RefCell<FxHashSet<PathBuf>>,
    #[cfg(target_os = "macos")]
    budget_retry_delay: std::cell::Cell<Duration>,
    #[cfg(target_os = "macos")]
    budget_retry_at: std::cell::Cell<Option<Instant>>,
}

#[derive(Debug)]
enum Event {
    Message(Message),
    NotifyEvent(NotifyEvent),
    /// A poll of the pause gate while paths are deferred; carries no work of its own.
    Idle,
}

/// What a single path from a filesystem event should produce, derived from the
/// path's current on-disk state plus the watch configuration. A REMOVED path
/// (no longer stat-able) is still classified by path so its deletion is
/// delivered instead of being silently dropped.
#[derive(Debug, PartialEq, Eq)]
enum EventPathAction {
    /// Not watched, or an irrelevant directory event — ignore.
    Ignore,
    /// A directory under a watched root appeared — start watching it.
    WatchDir,
    /// A watched content file that exists — (re)load its bytes.
    LoadContent,
    /// A watched watch-only file changed (exists or removed) — signal only.
    WatchOnly,
    /// A watched content file was removed — deliver as a deletion.
    Delete,
    /// A path under a watched root was removed but is not a watched file — most
    /// likely a removed directory whose subtree must be expanded by the consumer
    /// (the loader cannot enumerate children that no longer exist on disk).
    DeleteSubtree,
}

/// The events the loader asks for. The default set also reports every file and directory
/// being opened on Linux, so loading a workspace would report itself.
fn watcher_config() -> Config {
    Config::default().with_event_kinds(EventKindMask::CORE | EventKindMask::ACCESS_CLOSE)
}

impl NotifyActor {
    fn new(sender: loader::Sender, shutdown: Arc<AtomicBool>) -> NotifyActor {
        NotifyActor {
            sender,
            shutdown,
            watched_dir_entries: Vec::new(),
            watched_file_entries: FxHashSet::default(),
            watched_only_file_entries: FxHashSet::default(),
            watched_only_ci_by_parent: FxHashMap::default(),
            watched_only_dirs: FxHashSet::default(),
            dynamic_watch_only_entries: RefCell::default(),
            dynamic_watch_only_ci_by_parent: RefCell::default(),
            dynamic_watch_only_dirs: RefCell::default(),
            watcher: None,
            deferred_events: RefCell::default(),
            deferred_removed_subtrees: RefCell::default(),
            deferred_appeared: RefCell::default(),
            deferred_invalidations: RefCell::default(),
            owned_roots: RefCell::default(),
            #[cfg(target_os = "macos")]
            pending_budget_paths: RefCell::default(),
            #[cfg(target_os = "macos")]
            budget_retry_delay: std::cell::Cell::new(RESUME_POLL),
            #[cfg(target_os = "macos")]
            budget_retry_at: std::cell::Cell::new(None),
        }
    }

    fn deferred_pending(&self) -> bool {
        !self.deferred_events.borrow().is_empty()
            || !self.deferred_removed_subtrees.borrow().is_empty()
            || !self.deferred_invalidations.borrow().is_empty()
    }

    #[cfg(target_os = "macos")]
    fn queue_pending_macos_path(&self, path: PathBuf) {
        self.pending_budget_paths.borrow_mut().insert(path);
        if self.budget_retry_at.get().is_none() {
            self.budget_retry_at.set(Some(Instant::now() + self.budget_retry_delay.get()));
        }
    }

    #[cfg(target_os = "macos")]
    fn queue_pending_macos_dir(&self, dir: &Path) {
        for file in self
            .watched_file_entries
            .iter()
            .chain(&self.watched_only_file_entries)
            .chain(self.dynamic_watch_only_entries.borrow().iter())
        {
            let p: &Path = file.as_ref();
            if p.starts_with(dir) {
                self.queue_pending_macos_path(p.to_path_buf());
            }
        }
        for wdir in
            self.watched_only_dirs.iter().chain(self.dynamic_watch_only_dirs.borrow().iter())
        {
            let p: &Path = wdir.as_ref();
            if p.starts_with(dir) {
                self.queue_pending_macos_path(p.to_path_buf());
            }
        }
        for entry in &self.watched_dir_entries {
            for inc in &entry.include {
                let p: &Path = inc.as_ref();
                if p.starts_with(dir) {
                    self.queue_pending_macos_path(p.to_path_buf());
                }
            }
        }
        if self.logical_path_is_requested(dir) {
            self.queue_pending_macos_path(dir.to_path_buf());
        }
    }

    #[cfg(target_os = "macos")]
    fn logical_path_is_requested(&self, path: &Path) -> bool {
        if self.is_hard_excluded(path) {
            return false;
        }
        let Some(abs) = Utf8PathBuf::from_path_buf(path.to_path_buf())
            .ok()
            .and_then(|p| AbsPathBuf::try_from(p).ok())
        else {
            return false;
        };
        self.watched_file_entries.contains(&abs)
            || self.watched_only_file_entries.contains(&abs)
            || self.dynamic_watch_only_entries.borrow().contains(&abs)
            || self.watched_only_dirs.contains(&abs)
            || self.dynamic_watch_only_dirs.borrow().contains(&abs)
            || self.takes_dir(&abs)
            || !self.include_roots_below(&abs).is_empty()
    }

    #[cfg(target_os = "macos")]
    fn retry_pending_macos_watches(&self) {
        if self.pending_budget_paths.borrow().is_empty() {
            self.budget_retry_at.set(None);
            self.budget_retry_delay.set(RESUME_POLL);
            return;
        }
        let mut pending: Vec<PathBuf> = self.pending_budget_paths.borrow_mut().drain().collect();
        // Process deepest paths first so a recovered child branch clears from
        // `pending_budget_paths` before its parent decides whether a full `RemovedRecursive`
        // reconciliation is safe.
        pending.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
        let mut recovered: Vec<PathBuf> = Vec::new();
        for path in pending {
            if !self.logical_path_is_requested(&path) {
                continue;
            }
            let ok = self.watch_visiting_inner(&path, &mut FxHashSet::default(), false);
            if ok && !self.pending_budget_paths.borrow().contains(&path) {
                recovered.push(path);
            }
        }
        for path in recovered {
            self.reconcile_recovered_macos_path(&path);
        }
        if self.pending_budget_paths.borrow().is_empty() {
            self.budget_retry_delay.set(RESUME_POLL);
            self.budget_retry_at.set(None);
        } else {
            let next_delay = (self.budget_retry_delay.get() * 2).min(Duration::from_secs(5));
            self.budget_retry_delay.set(next_delay);
            self.budget_retry_at.set(Some(Instant::now() + next_delay));
        }
    }

    /// Reconcile a logical path whose macOS watch just succeeded after a `MaxFilesWatch`
    /// blind window, reporting deletions as well as additions/edits.
    #[cfg(target_os = "macos")]
    fn reconcile_recovered_macos_path(&self, path: &Path) {
        let Some(abs) = Utf8PathBuf::from_path_buf(path.to_path_buf())
            .ok()
            .and_then(|p| AbsPathBuf::try_from(p).ok())
        else {
            return;
        };
        if self.watched_file_entries.contains(&abs) {
            self.invalidate_path(abs);
            return;
        }
        if self.watched_only_file_entries.contains(&abs)
            || self.dynamic_watch_only_entries.borrow().contains(&abs)
        {
            if read_gate::is_paused(path) {
                self.deferred_events.borrow_mut().insert(abs);
            } else {
                self.send(loader::Message::WatchOnly { files: vec![abs] });
            }
            return;
        }
        if self.watched_only_dirs.contains(&abs)
            || self.dynamic_watch_only_dirs.borrow().contains(&abs)
        {
            match fs::metadata(path) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    if read_gate::is_paused(path) {
                        // Keep dynamic entries intact until resume and defer the directory,
                        // nested dynamic watch-only dirs, and tracked markers so `flush_deferred`
                        // still prunes and emits `WatchOnly` even if `path` is recreated empty
                        // before resume.
                        let mut deferred = self.deferred_events.borrow_mut();
                        deferred.insert(abs);
                        for d in self.dynamic_watch_only_dirs.borrow().iter() {
                            if abs_as_path(d.as_path()).starts_with(path) {
                                deferred.insert(d.clone());
                            }
                        }
                        for f in self
                            .watched_only_file_entries
                            .iter()
                            .chain(self.dynamic_watch_only_entries.borrow().iter())
                        {
                            if abs_as_path(f.as_path()).starts_with(path) {
                                deferred.insert(f.clone());
                            }
                        }
                    } else {
                        self.process_event_paths(vec![path.to_path_buf()], false);
                    }
                    return;
                }
                Err(_) => {
                    // Transient access error (e.g. `PermissionDenied`): keep tracked
                    // entries intact and retry once the directory becomes readable again.
                    self.queue_pending_macos_path(path.to_path_buf());
                    return;
                }
                Ok(_) => {}
            }
            let mut probe_paths: Vec<PathBuf> = Vec::new();
            let mut had_unreadable_child = false;
            match fs::read_dir(path) {
                Ok(entries) => {
                    for entry in entries.flatten() {
                        let child = entry.path();
                        match fs::metadata(&child) {
                            Ok(_) => probe_paths.push(child),
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                                probe_paths.push(child);
                            }
                            Err(_) => {
                                // Unreadable child (e.g. parent has `0400` without execute):
                                // do not pass it to `process_event_paths` where `!exists()`
                                // would prune live dynamic entries; retry later instead.
                                had_unreadable_child = true;
                            }
                        }
                    }
                }
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                    self.queue_pending_macos_path(path.to_path_buf());
                    return;
                }
                Err(_) => {}
            }
            if had_unreadable_child {
                self.queue_pending_macos_path(path.to_path_buf());
            }
            if !probe_paths.is_empty() {
                self.process_event_paths(probe_paths, true);
            }
            let mut ready: Vec<AbsPathBuf> = Vec::new();
            for file in self
                .watched_only_file_entries
                .iter()
                .chain(self.dynamic_watch_only_entries.borrow().iter())
                .filter(|f| abs_as_path(f.as_path()).starts_with(path))
            {
                if read_gate::is_paused(abs_as_path(file.as_path())) {
                    self.deferred_events.borrow_mut().insert(file.clone());
                } else {
                    ready.push(file.clone());
                }
            }
            if !ready.is_empty() {
                self.send(loader::Message::WatchOnly { files: ready });
            }
            return;
        }
        if self.takes_dir(&abs) || !self.include_roots_below(&abs).is_empty() {
            let has_pending_child =
                self.pending_budget_paths.borrow().iter().any(|p| p != path && p.starts_with(path));
            if read_gate::is_paused(path) {
                if !has_pending_child {
                    self.deferred_removed_subtrees.borrow_mut().insert(abs.clone());
                }
                self.deferred_events.borrow_mut().insert(abs.clone());
                self.deferred_appeared.borrow_mut().insert(abs);
                if has_pending_child {
                    self.queue_pending_macos_path(path.to_path_buf());
                }
            } else if has_pending_child {
                // A child branch under `path` is currently unreadable/pending: scan the
                // accessible files now without emitting `RemovedRecursive` (which would
                // evict loaded files inside the unreadable branch), and retry full
                // reconciliation once all child branches clear.
                self.scan_appeared_dir(&abs);
                self.queue_pending_macos_path(path.to_path_buf());
            } else {
                // Clear any files deleted during the unwatched window, then re-scan all
                // files currently present on disk.
                self.send(loader::Message::RemovedRecursive { paths: vec![abs.clone()] });
                self.scan_appeared_dir(&abs);
            }
        }
    }

    /// Whether a fresh event path is an ancestor of, or equal to, a still-deferred path, or
    /// (for a directory-appearance event that will walk its whole subtree) a descendant of
    /// one. Ancestor checks walk the event's own path so a long stream of unrelated events
    /// stays O(path depth); the descendant check only runs for appearance events.
    fn deferred_affects(&self, paths: &[&Path], include_descendants: bool) -> bool {
        fn set_contains(set: &RefCell<FxHashSet<AbsPathBuf>>, path: &Path) -> bool {
            let Ok(utf8) = Utf8PathBuf::from_path_buf(path.to_path_buf()) else { return false };
            let Ok(abs) = AbsPathBuf::try_from(utf8) else { return false };
            set.borrow().contains(abs.as_path())
        }
        let sets = [
            &self.deferred_events,
            &self.deferred_removed_subtrees,
            &self.deferred_appeared,
            &self.deferred_invalidations,
        ];
        paths.iter().any(|path| {
            if path.ancestors().any(|ancestor| sets.iter().any(|set| set_contains(set, ancestor))) {
                return true;
            }
            include_descendants
                && sets.iter().any(|set| {
                    set.borrow().iter().any(|pending| {
                        let pending_path: &Path = pending.as_ref();
                        pending_path.starts_with(path)
                    })
                })
        })
    }

    fn next_event(&self, receiver: &Receiver<Message>) -> Option<Event> {
        // A timeout exists only while something is deferred or awaiting macOS FSEvents
        // budget backoff: an idle loader keeps blocking rather than ticking.
        let poll = self.deferred_pending().then_some(RESUME_POLL);
        #[cfg(target_os = "macos")]
        let poll = self.budget_retry_at.get().map_or(poll, |at| {
            let rem = at.saturating_duration_since(Instant::now());
            Some(poll.map_or(rem, |d| d.min(rem)))
        });
        let Some((_, watcher_receiver)) = &self.watcher else {
            return match poll {
                None => receiver.recv().ok().map(Event::Message),
                Some(timeout) => match receiver.recv_timeout(timeout) {
                    Ok(message) => Some(Event::Message(message)),
                    Err(RecvTimeoutError::Timeout) => Some(Event::Idle),
                    Err(RecvTimeoutError::Disconnected) => None,
                },
            };
        };

        match poll {
            None => select! {
                recv(receiver) -> it => it.ok().map(Event::Message),
                recv(watcher_receiver) -> it => Some(Event::NotifyEvent(it.unwrap())),
            },
            Some(timeout) => select! {
                recv(receiver) -> it => it.ok().map(Event::Message),
                recv(watcher_receiver) -> it => Some(Event::NotifyEvent(it.unwrap())),
                default(timeout) => Some(Event::Idle),
            },
        }
    }

    /// Whether the pause gate lets this config's roots be read; waits for it otherwise.
    /// `false` when the loader was shut down while waiting.
    fn wait_for_open_gate(&self, config: &loader::Config) -> bool {
        let cancelled = || self.shutdown.load(Ordering::Relaxed);
        for entry in &config.load {
            let paths: Vec<&AbsPathBuf> = match entry {
                loader::Entry::Files(files)
                | loader::Entry::WatchOnlyFiles(files)
                | loader::Entry::WatchOnlyDirs(files) => files.iter().collect(),
                loader::Entry::Directories(dirs) => dirs.include.iter().collect(),
            };
            for path in paths {
                let path: &Path = path.as_ref();
                if read_gate::wait_until_open(path, &cancelled) == Wait::Cancelled {
                    return false;
                }
            }
        }
        true
    }

    /// Re-read what the gate held back, for every root that is open again.
    fn flush_deferred(&self) {
        if !self.deferred_pending() {
            return;
        }
        let events = take_open(&self.deferred_events);
        let removed = take_open(&self.deferred_removed_subtrees);
        let invalidations = take_open(&self.deferred_invalidations);
        let (appeared, plain): (Vec<_>, Vec<_>) = {
            let mut flags = self.deferred_appeared.borrow_mut();
            events.into_iter().partition(|path| flags.remove(path))
        };
        if !removed.is_empty() {
            let removed_set: FxHashSet<_> = removed.iter().cloned().collect();
            for chunk in removed.chunks(WATCH_ONLY_CHUNK_PATHS) {
                self.send(loader::Message::RemovedRecursive { paths: chunk.to_vec() });
            }
            let plain: Vec<_> =
                plain.into_iter().filter(|path| !removed_set.contains(path)).collect();
            if !appeared.is_empty() {
                self.process_event_paths(
                    appeared.into_iter().map(AbsPathBuf::into).collect(),
                    true,
                );
            }
            if !plain.is_empty() {
                self.process_event_paths(plain.into_iter().map(AbsPathBuf::into).collect(), false);
            }
            for path in invalidations {
                self.invalidate_path(path);
            }
            return;
        }
        if !appeared.is_empty() {
            self.process_event_paths(appeared.into_iter().map(AbsPathBuf::into).collect(), true);
        }
        if !plain.is_empty() {
            self.process_event_paths(plain.into_iter().map(AbsPathBuf::into).collect(), false);
        }
        for path in invalidations {
            self.invalidate_path(path);
        }
    }

    fn invalidate_path(&self, path: AbsPathBuf) {
        match read_or_defer(path.as_path()) {
            Gated::Done(contents) => {
                self.send(loader::Message::Changed { files: vec![(path, contents)] });
            }
            Gated::Deferred => {
                self.deferred_invalidations.borrow_mut().insert(path);
            }
        }
    }

    fn run(mut self, inbox: Receiver<Message>) {
        let mut last_deferred_check = Instant::now();
        while let Some(event) = self.next_event(&inbox) {
            tracing::debug!(?event, "vfs-notify event");
            // Events keep the receiver busy, so an inactivity timeout would never fire under
            // a continuous stream. Check on elapsed time for non-Idle events; Idle runs once
            // in its match arm below.
            if !matches!(event, Event::Idle) {
                if self.deferred_pending() && last_deferred_check.elapsed() >= RESUME_POLL {
                    self.flush_deferred();
                    last_deferred_check = Instant::now();
                }
                #[cfg(target_os = "macos")]
                if self.budget_retry_at.get().is_some_and(|at| Instant::now() >= at) {
                    self.retry_pending_macos_watches();
                }
            }
            match event {
                Event::Idle => {
                    if self.deferred_pending() {
                        self.flush_deferred();
                        last_deferred_check = Instant::now();
                    }
                    #[cfg(target_os = "macos")]
                    if self.budget_retry_at.get().is_some_and(|at| Instant::now() >= at) {
                        self.retry_pending_macos_watches();
                    }
                }
                Event::Message(msg) => match msg {
                    Message::Config(config) => {
                        // The watcher SURVIVES a reconfiguration. One arrives here when
                        // the project configuration or its `extends` parent is edited;
                        // a baseline write no longer does, its new object names come as
                        // `Message::WatchOnlyFiles`. Taking the watcher down to build a
                        // new one leaves the whole tree unobserved until the
                        // registrations are placed again. On
                        // FSEvents the cost is not even confined to that gap: `watch`
                        // does not extend a running stream, it rebuilds one starting
                        // from "now", so whatever happened during the swap is reported
                        // to nobody, ever.
                        if config.watch.is_empty() {
                            // Nothing is to be observed after this config, so there is
                            // no coverage to lose by dropping the watcher.
                            self.watcher = None;
                        } else if self.watcher.is_none() {
                            let (watcher_sender, watcher_receiver) = unbounded();
                            let watcher = log_notify_error(RecommendedWatcher::new(
                                move |event| {
                                    _ = watcher_sender.send(event);
                                },
                                watcher_config(),
                            ));
                            self.watcher = watcher.map(|it| {
                                let state = WatchState::new(it);
                                (RefCell::new(state), watcher_receiver)
                            });
                        }

                        let config_version = config.version;

                        let desired_roots: FxHashSet<AbsPathBuf> = config
                            .load
                            .iter()
                            .filter_map(|entry| match entry {
                                loader::Entry::Directories(dirs) => Some(dirs.include.iter()),
                                _ => None,
                            })
                            .flatten()
                            .cloned()
                            .collect();
                        {
                            let mut owned = self.owned_roots.borrow_mut();
                            let stale: Vec<AbsPathBuf> =
                                owned.difference(&desired_roots).cloned().collect();
                            for root in stale {
                                read_gate::release_owned("vfs-notify", abs_as_path(root.as_path()));
                                owned.remove(&root);
                            }
                            let added: Vec<AbsPathBuf> =
                                desired_roots.difference(&owned).cloned().collect();
                            for root in added {
                                read_gate::register_owned(
                                    "vfs-notify",
                                    abs_as_path(root.as_path()),
                                );
                                owned.insert(root);
                            }
                        }

                        // A scan reads the whole tree, so it does not start under a pause:
                        // the event it was configured for is not lost, it is held until the
                        // roots are open. Events queue meanwhile, and read nothing either.
                        if !self.wait_for_open_gate(&config) {
                            continue;
                        }

                        // Filled BEFORE the load pass instead of from its outcome:
                        // `watch_target` reads these sets to decide what to register for
                        // a path, and the pass now registers each path as it reaches it.
                        self.watched_dir_entries.clear();
                        self.watched_file_entries.clear();
                        self.watched_only_file_entries.clear();
                        self.watched_only_dirs.clear();
                        self.watched_only_ci_by_parent.clear();
                        self.dynamic_watch_only_entries.borrow_mut().clear();
                        self.dynamic_watch_only_ci_by_parent.borrow_mut().clear();
                        self.dynamic_watch_only_dirs.borrow_mut().clear();
                        #[cfg(target_os = "macos")]
                        {
                            self.pending_budget_paths.borrow_mut().clear();
                            self.budget_retry_delay.set(RESUME_POLL);
                            self.budget_retry_at.set(None);
                        }
                        for (i, entry) in config.load.iter().enumerate() {
                            if !config.watch.contains(&i) {
                                continue;
                            }
                            match entry {
                                loader::Entry::Files(files) => {
                                    self.watched_file_entries.extend(files.iter().cloned())
                                }
                                loader::Entry::WatchOnlyFiles(files) => {
                                    for file in files {
                                        self.watched_only_file_entries.insert(file.clone());
                                        insert_ci_parent_index(
                                            &mut self.watched_only_ci_by_parent,
                                            file,
                                        );
                                    }
                                }
                                loader::Entry::WatchOnlyDirs(dirs) => {
                                    self.watched_only_dirs.extend(dirs.iter().cloned())
                                }
                                loader::Entry::Directories(dirs) => {
                                    self.watched_dir_entries.push(dirs.clone())
                                }
                            }
                        }

                        self.release_watches_no_longer_requested();

                        self.send(loader::Message::Progress {
                            n_total: 0,
                            n_done: LoadingProgress::Scanning,
                            config_version,
                            dir: None,
                        });

                        if self.shutdown.load(Ordering::Relaxed) {
                            continue;
                        }

                        let count_start = Instant::now();
                        let n_total: usize = config
                            .load
                            .iter()
                            .map(|e| Self::count_files_in_entry(e, self.shutdown.as_ref()))
                            .sum();
                        if self.shutdown.load(Ordering::Relaxed) {
                            tracing::debug!("count pass aborted by shutdown latch");
                            continue;
                        }
                        tracing::info!(
                            n_total,
                            elapsed_ms = count_start.elapsed().as_millis() as u64,
                            "vfs: count pass complete",
                        );

                        self.send(loader::Message::Progress {
                            n_total,
                            n_done: LoadingProgress::Started,
                            config_version,
                            dir: None,
                        });

                        let processed = AtomicUsize::new(0);
                        let last_reported = AtomicUsize::new(0);
                        const PROGRESS_BATCH_SIZE: usize = 50;

                        let load_start = Instant::now();
                        let shutdown: &AtomicBool = self.shutdown.as_ref();
                        // Entries load sequentially on this dedicated thread, NOT
                        // on the global rayon pool. These loads block on the
                        // bounded loader channel (backpressure against the
                        // consumer's event loop), and a pool thread parked in such
                        // a send is a deadlock window: a rayon wait elsewhere in
                        // the process (e.g. the metadata loader's scope inside a
                        // Salsa query) can steal the load task and park a thread
                        // whose db clone that same event loop is waiting on. There
                        // are only one or two entries (the workspace walk plus
                        // config files), so entry-level parallelism bought nothing.
                        for (i, entry) in config.load.into_iter().enumerate() {
                            if shutdown.load(Ordering::Relaxed) {
                                break;
                            }
                            let do_watch = config.watch.contains(&i);
                            Self::load_entry(
                                |path| self.watch(path),
                                entry,
                                do_watch,
                                |file| {
                                    self.send(loader::Message::Progress {
                                        n_total,
                                        n_done: LoadingProgress::Progress(
                                            processed.load(std::sync::atomic::Ordering::Relaxed),
                                        ),
                                        dir: Some(file),
                                        config_version,
                                    });
                                },
                                || {
                                    let current = processed
                                        .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                                        + 1;
                                    let last =
                                        last_reported.load(std::sync::atomic::Ordering::Relaxed);

                                    if (current - last >= PROGRESS_BATCH_SIZE || current == n_total)
                                        && last_reported
                                            .compare_exchange(
                                                last,
                                                current,
                                                std::sync::atomic::Ordering::AcqRel,
                                                std::sync::atomic::Ordering::Relaxed,
                                            )
                                            .is_ok()
                                    {
                                        self.send(loader::Message::Progress {
                                            n_total,
                                            n_done: LoadingProgress::Progress(current),
                                            config_version,
                                            dir: None,
                                        });
                                    }
                                },
                                |files| self.send(loader::Message::Loaded { files }),
                                LOADED_CHUNK_BYTES,
                                |files| self.send(loader::Message::WatchOnly { files }),
                                WATCH_ONLY_CHUNK_PATHS,
                                shutdown,
                            );
                        }

                        tracing::info!(
                            n_total,
                            elapsed_ms = load_start.elapsed().as_millis() as u64,
                            watch_targets = self
                                .watcher
                                .as_ref()
                                .map_or(0, |(state, _)| state.borrow().registered.len()),
                            "vfs: parallel read pass complete, sending LoadingProgress::Finished",
                        );
                        // LAST. The consumer reads this as "the tree is observed from
                        // here on", and a write landing before the registrations are in
                        // place produces no event at all — not a late one.
                        self.send(loader::Message::Progress {
                            n_total,
                            n_done: LoadingProgress::Finished,
                            config_version,
                            dir: None,
                        });
                    }
                    Message::Invalidate(path) => {
                        let plain: &Path = abs_as_path(path.as_path());
                        if self.deferred_pending()
                            && !read_gate::is_paused(plain)
                            && self.deferred_affects(&[plain], false)
                        {
                            self.flush_deferred();
                        }
                        self.invalidate_path(path);
                    }
                    Message::WatchOnlyFiles(files) => self.set_watch_only_files(files),
                },
                Event::NotifyEvent(event) => {
                    if let Some(event) = log_notify_error(event) {
                        if matches!(
                            event.kind,
                            EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
                        ) {
                            if matches!(
                                event.kind,
                                EventKind::Modify(notify::event::ModifyKind::Name(_))
                                    | EventKind::Remove(_)
                            ) {
                                self.rearm_replaced_symlink_watches(&event.paths);
                            }
                            let appeared = matches!(
                                event.kind,
                                EventKind::Create(_)
                                    | EventKind::Modify(notify::event::ModifyKind::Name(_))
                            );
                            self.process_event_paths(event.paths, appeared);
                        }
                    }
                }
            }
        }
        for root in self.owned_roots.borrow().iter() {
            read_gate::release_owned("vfs-notify", abs_as_path(root.as_path()));
        }
    }

    /// On macOS, `notify 9`'s FSEvents backend keys watches by canonical path and reports
    /// events using the last watched spelling for that canonical directory. When two
    /// watched spellings (e.g. `real` and `alias -> real`) share one canonical directory,
    /// fan out each event path across all sibling spellings so exact-file watchers on
    /// earlier spellings still match.
    #[cfg(target_os = "macos")]
    fn expand_macos_canonical_aliases(&self, paths: Vec<PathBuf>) -> Vec<PathBuf> {
        let Some((state, _)) = &self.watcher else { return paths };
        let state = state.borrow();
        if state.canonical_at_watch.len() < 2 {
            return paths;
        }
        let mut expanded = Vec::with_capacity(paths.len());
        for path in paths {
            let mut extra = Vec::new();
            for (watched, canon) in &state.canonical_at_watch {
                let matched = path
                    .strip_prefix(watched)
                    .map(|rel| (rel, true))
                    .or_else(|_| path.strip_prefix(canon).map(|rel| (rel, false)));
                if let Ok((rel, matched_watched)) = matched {
                    for (sibling, sibling_canon) in &state.canonical_at_watch {
                        if sibling_canon == canon && (!matched_watched || sibling != watched) {
                            let aliased = sibling.join(rel);
                            if aliased != path && !extra.contains(&aliased) {
                                extra.push(aliased);
                            }
                        }
                    }
                }
            }
            if !expanded.contains(&path) {
                expanded.push(path);
            }
            for aliased in extra {
                if !expanded.contains(&aliased) {
                    expanded.push(aliased);
                }
            }
        }
        expanded
    }

    /// Turn the paths of one file-system event into loader messages. The single place event
    /// paths are read, so a deferred path re-enters here exactly as a live one does.
    fn process_event_paths(&self, paths: Vec<PathBuf>, appeared: bool) {
        #[cfg(target_os = "macos")]
        let paths = self.expand_macos_canonical_aliases(paths);
        if self.deferred_pending() {
            let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
            if refs.iter().any(|path| !read_gate::is_paused(path))
                && self.deferred_affects(&refs, appeared)
            {
                // A removal held during a pause and a fresh creation under that same path
                // must reach the consumer in the opposite order, or the stale removal would
                // delete the directory that now exists.
                self.flush_deferred();
            }
        }
        let mut changed_files: Vec<(AbsPathBuf, Option<Vec<u8>>)> = Vec::new();
        let mut changed_bytes = 0usize;
        let mut watch_only_files: Vec<AbsPathBuf> = Vec::new();
        let mut removed_recursive: Vec<AbsPathBuf> = Vec::new();
        for path in paths {
            let Some(path) =
                Utf8PathBuf::from_path_buf(path).ok().and_then(|p| AbsPathBuf::try_from(p).ok())
            else {
                continue;
            };
            self.release_watch_if_gone(&path);
            match self.classify_event_path(&path) {
                EventPathAction::WatchDir => {
                    let plain: &Path = path.as_ref();
                    if appeared && read_gate::is_paused(plain) {
                        self.deferred_events.borrow_mut().insert(path.clone());
                        self.deferred_appeared.borrow_mut().insert(path);
                        continue;
                    }
                    if self.takes_dir(&path) {
                        self.watch(path.as_ref());
                    } else {
                        for root in self.include_roots_below(&path) {
                            self.watch(root.as_ref());
                        }
                    }
                    // Only a directory that appeared holds files no
                    // event will name; a chmod or touch on one that
                    // stood there all along must not re-read it.
                    if appeared {
                        self.scan_appeared_dir(&path);
                        // An empty priority extension directory (`cfe`, `Расширения`) created
                        // inside an already-watched include root (e.g. flat EDT `root/src/cfe`
                        // or flat Designer `root/cfe`) emits no file events from `scan_appeared_dir`,
                        // yet switches extension auto-discovery priority.
                        let plain: &Path = path.as_ref();
                        let name = plain.file_name().and_then(|n| n.to_str()).unwrap_or("");
                        let is_root_priority_dir = is_priority_container_dir_name(name)
                            && plain.parent().is_some_and(|parent| {
                                self.watched_dir_entries
                                    .iter()
                                    .any(|d| d.include.iter().any(|inc| inc.as_path() == parent))
                                    || ((name.eq_ignore_ascii_case("cfe")
                                        || is_external_container_dir_name(name))
                                        && parent
                                            .file_name()
                                            .and_then(|n| n.to_str())
                                            .is_some_and(|n| n.eq_ignore_ascii_case("src"))
                                        && parent.parent().is_some_and(|gp| {
                                            self.watched_dir_entries.iter().any(|d| {
                                                d.include.iter().any(|inc| inc.as_path() == gp)
                                            })
                                        }))
                            });
                        if is_root_priority_dir {
                            watch_only_files.push(path);
                        }
                    }
                }
                EventPathAction::LoadContent => match read_or_defer(&path) {
                    Gated::Done(contents) => {
                        changed_bytes += contents.as_ref().map_or(0, Vec::len);
                        changed_files.push((path, contents));
                    }
                    Gated::Deferred => {
                        self.deferred_events.borrow_mut().insert(path);
                    }
                },
                EventPathAction::WatchOnly => {
                    let plain: &Path = path.as_ref();
                    if read_gate::is_paused(plain) {
                        self.deferred_events.borrow_mut().insert(path);
                        continue;
                    }
                    watch_only_files.push(path);
                }
                // Deliver the removal as a deletion (`None`
                // contents) so the consumer can tombstone it. Under a source pause the
                // consumer may rescan metadata synchronously; hold it until resume.
                EventPathAction::Delete => {
                    let plain: &Path = path.as_ref();
                    if read_gate::is_paused(plain) {
                        self.deferred_events.borrow_mut().insert(path);
                        continue;
                    }
                    changed_files.push((path, None));
                }
                EventPathAction::DeleteSubtree => {
                    let plain: &Path = path.as_ref();
                    if read_gate::is_paused(plain) {
                        self.deferred_events.borrow_mut().insert(path.clone());
                        self.deferred_removed_subtrees.borrow_mut().insert(path);
                        continue;
                    }
                    let name = plain.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    let is_root_priority_dir = matches!(name, "cfe" | "Расширения")
                        && plain.parent().is_some_and(|parent| {
                            self.watched_dir_entries
                                .iter()
                                .any(|d| d.include.iter().any(|inc| inc.as_path() == parent))
                                || (name == "cfe"
                                    && parent
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .is_some_and(|n| n.eq_ignore_ascii_case("src"))
                                    && parent.parent().is_some_and(|gp| {
                                        self.watched_dir_entries.iter().any(|d| {
                                            d.include.iter().any(|inc| inc.as_path() == gp)
                                        })
                                    }))
                        });
                    if is_root_priority_dir {
                        watch_only_files.push(path.clone());
                    }
                    removed_recursive.push(path);
                }
                EventPathAction::Ignore => {
                    let plain: &Path = path.as_ref();
                    if appeared && plain.is_dir() {
                        if read_gate::is_paused(plain) {
                            self.deferred_events.borrow_mut().insert(path.clone());
                            self.deferred_appeared.borrow_mut().insert(path);
                            continue;
                        }
                        let mut matched_exact = false;
                        let mut to_watch_and_probe: Vec<PathBuf> = Vec::new();
                        let mut to_add_dynamic: Vec<AbsPathBuf> = Vec::new();
                        let mut paused_target = false;
                        for entry in self
                            .watched_only_file_entries
                            .iter()
                            .chain(self.dynamic_watch_only_entries.borrow().iter())
                        {
                            let entry_path: &Path = entry.as_ref();
                            let Some(target_file) =
                                resolve_entry_under_appeared_dir(entry_path, plain)
                            else {
                                continue;
                            };
                            if self.is_hard_excluded(plain) || self.is_hard_excluded(&target_file) {
                                continue;
                            }
                            matched_exact = true;
                            if read_gate::is_paused(&target_file) {
                                paused_target = true;
                                continue;
                            }
                            if target_file != entry_path {
                                if let Some(abs) = Utf8PathBuf::from_path_buf(target_file.clone())
                                    .ok()
                                    .and_then(|p| AbsPathBuf::try_from(p).ok())
                                {
                                    to_add_dynamic.push(abs);
                                }
                            }
                            to_watch_and_probe.push(target_file);
                        }
                        if paused_target {
                            self.deferred_events.borrow_mut().insert(path.clone());
                            self.deferred_appeared.borrow_mut().insert(path.clone());
                        }
                        if !to_add_dynamic.is_empty() {
                            for abs in to_add_dynamic {
                                self.insert_dynamic_watch_only(abs);
                            }
                        }
                        // Arm watches FIRST, then probe `is_file()` so there is no TOCTOU
                        // window between probing an empty directory and arming its watch.
                        for target_file in to_watch_and_probe {
                            self.watch(&target_file);
                            if target_file.is_file() {
                                if let Some(abs) = Utf8PathBuf::from_path_buf(target_file)
                                    .ok()
                                    .and_then(|p| AbsPathBuf::try_from(p).ok())
                                {
                                    watch_only_files.push(abs);
                                }
                            }
                        }
                        // Priority extension directories (`cfe`, `Расширения`, `src/cfe`)
                        // appearing directly under a `WatchOnlyDirs` parent switch auto-discovery
                        // mode between sibling `Base-Project` and priority `cfe` folders — even
                        // when `[source].exclude` names the priority dir (auto_discover_extensions
                        // checks `root.join(parent).is_dir()` first).
                        let name = plain.file_name().and_then(|n| n.to_str()).unwrap_or("");
                        let parent_is_sibling_search_dir = plain.parent().is_some_and(|parent| {
                            self.watched_only_dirs.iter().any(|d| d.as_path() == parent)
                        });
                        let parent_is_any_watched_only_dir = parent_is_sibling_search_dir
                            || plain.parent().is_some_and(|parent| {
                                self.dynamic_watch_only_dirs
                                    .borrow()
                                    .iter()
                                    .any(|d| d.as_path() == parent)
                            });
                        if parent_is_any_watched_only_dir {
                            let is_priority_dir =
                                parent_is_sibling_search_dir && is_priority_ext_dir_name(name);
                            let is_external_container_dir = is_external_container_dir_name(name);
                            if is_priority_dir {
                                watch_only_files.push(path.clone());
                            } else if is_external_container_dir {
                                // Always notify on creation of a conventional external container
                                // (`epf`, `erf`, `src/epf`, `src/erf`), even when excluded:
                                // `auto_discover_externals` picks the first existing directory in
                                // each family before checking exclusions, so an empty excluded
                                // `src/epf` shadows `epf`. Only arm watches and read children
                                // when the directory itself is not excluded.
                                watch_only_files.push(path.clone());
                                if !self.is_hard_excluded(plain) {
                                    self.dynamic_watch_only_dirs.borrow_mut().insert(path.clone());
                                    self.watch(plain);
                                    if let Ok(entries) = std::fs::read_dir(plain) {
                                        for entry in entries.flatten() {
                                            let child = entry.path();
                                            if !child.is_dir() || self.is_hard_excluded(&child) {
                                                continue;
                                            }
                                            let child_name = child
                                                .file_name()
                                                .and_then(|n| n.to_str())
                                                .unwrap_or("");
                                            let is_service = child_name.is_empty()
                                                || child_name.starts_with('.')
                                                || matches!(
                                                    child_name,
                                                    "target" | "node_modules" | "build"
                                                );
                                            if is_service {
                                                continue;
                                            }
                                            if let Some(abs_child) =
                                                Utf8PathBuf::from_path_buf(child.clone())
                                                    .ok()
                                                    .and_then(|p| AbsPathBuf::try_from(p).ok())
                                            {
                                                self.arm_external_project_dir(
                                                    &child,
                                                    &abs_child,
                                                    &mut watch_only_files,
                                                );
                                            }
                                        }
                                    }
                                }
                            } else if name.eq_ignore_ascii_case("src")
                                && !self.is_hard_excluded(plain)
                            {
                                // Watch newly created `<root>/src` non-recursively so a later
                                // `mkdir <root>/src/cfe`, `src/epf`, `src/erf`, or
                                // `<root>/src/ExternalDataProcessors` is observed; probe after
                                // arming to close creation races.
                                self.dynamic_watch_only_dirs.borrow_mut().insert(path.clone());
                                self.watch(plain);
                                let src_cfe = plain.join("cfe");
                                if let Some(abs_src_cfe) =
                                    Utf8PathBuf::from_path_buf(src_cfe.clone())
                                        .ok()
                                        .and_then(|p| AbsPathBuf::try_from(p).ok())
                                {
                                    self.insert_dynamic_watch_only(abs_src_cfe.clone());
                                    self.watch(&src_cfe);
                                    if src_cfe.is_dir() {
                                        watch_only_files.push(abs_src_cfe);
                                    }
                                }
                                for ext_container in ["epf", "erf"] {
                                    let dir = plain.join(ext_container);
                                    if dir.is_dir() {
                                        if let Some(abs_dir) =
                                            Utf8PathBuf::from_path_buf(dir.clone())
                                                .ok()
                                                .and_then(|p| AbsPathBuf::try_from(p).ok())
                                        {
                                            watch_only_files.push(abs_dir.clone());
                                            if !self.is_hard_excluded(&dir) {
                                                self.dynamic_watch_only_dirs
                                                    .borrow_mut()
                                                    .insert(abs_dir);
                                                self.watch(&dir);
                                            }
                                        }
                                    }
                                }
                                self.arm_edt_external_collections_under(
                                    plain,
                                    &mut watch_only_files,
                                );
                            }
                        }
                        // A brand-new child directory created or moved under a priority extension
                        // container (`cfe`/`Расширения` in `watched_only_dirs`): watch & probe
                        // its configuration descriptors so adding `cfe/New/Configuration.xml` or
                        // `cfe/ExtB/src/Configuration/Configuration.mdo` emits WatchOnly live.
                        let parent_is_priority_container = plain.parent().is_some_and(|parent| {
                            self.watched_only_dirs.iter().any(|d| d.as_path() == parent)
                                && parent
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .is_some_and(|n| matches!(n, "cfe" | "Расширения"))
                        });
                        if parent_is_priority_container && !self.is_hard_excluded(plain) {
                            let is_service_dir = name.is_empty()
                                || name.starts_with('.')
                                || matches!(name, "target" | "node_modules" | "build");
                            if !is_service_dir {
                                let src_dir = bsl_conventions::find_child_ci_in(
                                    &bsl_conventions::RealFs,
                                    plain,
                                    "src",
                                )
                                .unwrap_or_else(|| plain.join("src"));
                                for probe_root in [plain.to_path_buf(), src_dir] {
                                    let xml = bsl_conventions::find_child_ci_in(
                                        &bsl_conventions::RealFs,
                                        &probe_root,
                                        bsl_conventions::ConventionalName::ConfigurationXml
                                            .canonical(),
                                    )
                                    .unwrap_or_else(|| {
                                        probe_root.join(
                                            bsl_conventions::ConventionalName::ConfigurationXml
                                                .canonical(),
                                        )
                                    });
                                    let cfg = bsl_conventions::find_child_ci_in(
                                        &bsl_conventions::RealFs,
                                        &probe_root,
                                        bsl_conventions::ConventionalName::Configuration
                                            .canonical(),
                                    )
                                    .unwrap_or_else(|| {
                                        probe_root.join(
                                            bsl_conventions::ConventionalName::Configuration
                                                .canonical(),
                                        )
                                    });
                                    let mdo = bsl_conventions::find_child_ci_in(
                                        &bsl_conventions::RealFs,
                                        &cfg,
                                        bsl_conventions::ConventionalName::ConfigurationMdo
                                            .canonical(),
                                    )
                                    .unwrap_or_else(|| {
                                        cfg.join(
                                            bsl_conventions::ConventionalName::ConfigurationMdo
                                                .canonical(),
                                        )
                                    });
                                    for marker in [xml, mdo] {
                                        if self.is_hard_excluded(&marker) {
                                            continue;
                                        }
                                        if read_gate::is_paused(&marker) {
                                            self.deferred_events.borrow_mut().insert(path.clone());
                                            self.deferred_appeared
                                                .borrow_mut()
                                                .insert(path.clone());
                                            continue;
                                        }
                                        if let Some(abs) =
                                            Utf8PathBuf::from_path_buf(marker.clone())
                                                .ok()
                                                .and_then(|p| AbsPathBuf::try_from(p).ok())
                                        {
                                            self.insert_dynamic_watch_only(abs.clone());
                                            self.watch(&marker);
                                            if marker.is_file() {
                                                watch_only_files.push(abs);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        // A brand-new external project directory created or moved under a watched
                        // external container (`epf`/`erf` in `watched_only_dirs` or
                        // `dynamic_watch_only_dirs`): watch it and its `src/` + external
                        // collections so moving `epf/P` with
                        // `P/src/ExternalDataProcessors/Tool/Tool.mdo` delivers WatchOnly live.
                        let parent_is_external_container = plain.parent().is_some_and(|parent| {
                            (self.watched_only_dirs.iter().any(|d| d.as_path() == parent)
                                || self
                                    .dynamic_watch_only_dirs
                                    .borrow()
                                    .iter()
                                    .any(|d| d.as_path() == parent))
                                && parent
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .is_some_and(is_external_container_dir_name)
                        });
                        if parent_is_external_container
                            && !self.is_hard_excluded(plain)
                            && !name.is_empty()
                            && !name.starts_with('.')
                        {
                            self.arm_external_project_dir(plain, &path, &mut watch_only_files);
                        }
                        // A brand-new object directory created or moved under a watched EDT
                        // external collection (`ExternalDataProcessors`, `ExternalReports`,
                        // `ВнешниеОбработки`, `ВнешниеОтчеты`): arm a dynamic watch on
                        // `<Obj>/<Obj>.mdo` FIRST and probe immediately to close the race.
                        // Metadata object names like `build`/`target` are legal in 1C.
                        let parent_is_external_collection = plain.parent().is_some_and(|parent| {
                            (self.watched_only_dirs.iter().any(|d| d.as_path() == parent)
                                || self
                                    .dynamic_watch_only_dirs
                                    .borrow()
                                    .iter()
                                    .any(|d| d.as_path() == parent))
                                && parent
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .is_some_and(is_external_collection_dir_name)
                        });
                        if parent_is_external_collection
                            && !self.is_hard_excluded(plain)
                            && !name.is_empty()
                            && !name.starts_with('.')
                        {
                            self.arm_edt_external_object_dir(
                                plain,
                                name,
                                &path,
                                &mut watch_only_files,
                            );
                        }
                        // A brand-new object directory (`epf/P/Tool`) appearing beside an
                        // existing Designer `<Name>.xml` (`epf/P/Tool.xml`) inside a watched-only
                        // directory completes a staged Designer external export: emit WatchOnly
                        // for the sibling `.xml` so topology reloads live.
                        if parent_is_any_watched_only_dir
                            && !self.is_hard_excluded(plain)
                            && !name.is_empty()
                            && !name.starts_with('.')
                        {
                            if let Some(parent) = plain.parent() {
                                let names = bsl_conventions::DirTree::child_names(
                                    &bsl_conventions::RealFs,
                                    parent,
                                );
                                if let Some(sibling_xml) =
                                    bsl_conventions::find_listed_child_stem_exact(
                                        parent,
                                        names.iter().map(std::ffi::OsString::as_os_str),
                                        name,
                                        bsl_conventions::XML_EXTENSION,
                                    )
                                {
                                    if sibling_xml.is_file() && !self.is_hard_excluded(&sibling_xml)
                                    {
                                        if let Some(abs_xml) =
                                            Utf8PathBuf::from_path_buf(sibling_xml)
                                                .ok()
                                                .and_then(|p| AbsPathBuf::try_from(p).ok())
                                        {
                                            watch_only_files.push(abs_xml);
                                        }
                                    }
                                }
                            }
                        }
                        // A brand-new EDT external collection directory created under a watched
                        // project/src directory: watch it non-recursively and probe any object
                        // subdirectories that already appeared inside it.
                        if parent_is_any_watched_only_dir
                            && !parent_is_external_collection
                            && is_external_collection_dir_name(name)
                            && !self.is_hard_excluded(plain)
                        {
                            self.dynamic_watch_only_dirs.borrow_mut().insert(path.clone());
                            self.watch(plain);
                            self.arm_edt_external_collection_children(plain, &mut watch_only_files);
                        }
                        // A brand-new sibling directory created or moved under an explicitly
                        // declared sibling search parent (`Entry::WatchOnlyDirs`): arm the
                        // watch FIRST, then probe `DT-INF/PROJECT.PMF` so stepwise creation
                        // (`mkdir ext` → `mkdir DT-INF` → `write PROJECT.PMF`) has no race window.
                        if !matched_exact
                            && !parent_is_priority_container
                            && !parent_is_external_container
                            && !parent_is_external_collection
                            && !self.is_hard_excluded(plain)
                        {
                            let is_service_dir = name.is_empty()
                                || name.starts_with('.')
                                || matches!(name, "target" | "node_modules" | "build");
                            let probed_pmf = if parent_is_sibling_search_dir {
                                probe_edt_project_manifest(plain)
                            } else {
                                None
                            };
                            if parent_is_sibling_search_dir
                                && (!is_service_dir || probed_pmf.is_some())
                            {
                                let pmf = probed_pmf.unwrap_or_else(|| {
                                    let dt_inf = bsl_conventions::find_child_ci_in(
                                        &bsl_conventions::RealFs,
                                        plain,
                                        bsl_conventions::ConventionalName::DtInf.canonical(),
                                    )
                                    .unwrap_or_else(|| {
                                        plain.join(
                                            bsl_conventions::ConventionalName::DtInf.canonical(),
                                        )
                                    });
                                    dt_inf.join(
                                        bsl_conventions::ConventionalName::ProjectPmf.canonical(),
                                    )
                                });
                                if !self.is_hard_excluded(&pmf) {
                                    if read_gate::is_paused(&pmf) {
                                        self.deferred_events.borrow_mut().insert(path.clone());
                                        self.deferred_appeared.borrow_mut().insert(path.clone());
                                    } else if let Some(abs) =
                                        Utf8PathBuf::from_path_buf(pmf.clone())
                                            .ok()
                                            .and_then(|p| AbsPathBuf::try_from(p).ok())
                                    {
                                        self.insert_dynamic_watch_only(abs.clone());
                                        self.watch(&pmf);
                                        // Re-probe AFTER arming the watch to close the TOCTOU
                                        // window if DT-INF/PROJECT.PMF was written during arming.
                                        let live_pmf =
                                            probe_edt_project_manifest(plain).unwrap_or(pmf);
                                        if live_pmf.is_file() {
                                            if let Some(live_abs) =
                                                Utf8PathBuf::from_path_buf(live_pmf)
                                                    .ok()
                                                    .and_then(|p| AbsPathBuf::try_from(p).ok())
                                            {
                                                self.insert_dynamic_watch_only(live_abs.clone());
                                                watch_only_files.push(live_abs);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    } else if !plain.exists() {
                        // A removed or renamed-away directory outside watched source roots may
                        // have contained exact `WatchOnlyFiles` (e.g. renaming `ext/DT-INF` to
                        // `ext/old`, deleting `ext/DT-INF`, or removing priority `cfe` dir):
                        // notify the consumer, re-arm the surviving ancestor watch for still-
                        // configured entries, and prune stale dynamic entries.
                        let still_configured: Vec<AbsPathBuf> = self
                            .watched_only_file_entries
                            .iter()
                            .filter(|entry| {
                                let ep: &Path = entry.as_ref();
                                ep.starts_with(plain)
                            })
                            .cloned()
                            .collect();
                        let mut kept_dynamic = Vec::new();
                        let mut pruned_dynamic = Vec::new();
                        self.dynamic_watch_only_dirs.borrow_mut().retain(|entry| {
                            let ep: &Path = entry.as_ref();
                            !ep.starts_with(plain)
                        });
                        self.dynamic_watch_only_entries.borrow_mut().retain(|entry| {
                            let ep: &Path = entry.as_ref();
                            if ep.starts_with(plain) {
                                // If only an intermediate subdir (e.g. `fix/DT-INF`) was removed
                                // while the sibling dir `fix` itself still stands under a
                                // `watched_only_dirs` parent, keep the dynamic PMF entry and
                                // re-arm `fix` so recreating `fix/DT-INF` is still observed.
                                // Never keep deleted EDT external object `.mdo` entries.
                                let is_pmf_entry =
                                    ep.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                                        bsl_conventions::conventional_of(n)
                                            == Some(bsl_conventions::ConventionalName::ProjectPmf)
                                    });
                                let sibling_survives = is_pmf_entry
                                    && plain.parent().is_some_and(|parent| {
                                        parent.is_dir()
                                            && parent.parent().is_some_and(|gp| {
                                                self.watched_only_dirs
                                                    .iter()
                                                    .any(|d| d.as_path() == gp)
                                            })
                                    });
                                if sibling_survives {
                                    kept_dynamic.push(entry.clone());
                                    true
                                } else {
                                    pruned_dynamic.push(entry.clone());
                                    false
                                }
                            } else {
                                true
                            }
                        });
                        if !pruned_dynamic.is_empty() {
                            self.rebuild_dynamic_ci_index();
                        }
                        for entry in still_configured.iter().chain(&kept_dynamic) {
                            self.watch(entry.as_ref());
                        }
                        let mut affected = still_configured;
                        affected.extend(kept_dynamic);
                        affected.extend(pruned_dynamic);
                        let name = plain.file_name().and_then(|n| n.to_str()).unwrap_or("");
                        let is_removed_priority_dir = is_priority_container_dir_name(name)
                            && plain.parent().is_some_and(|parent| {
                                self.watched_only_dirs.iter().any(|d| d.as_path() == parent)
                                    || self
                                        .dynamic_watch_only_dirs
                                        .borrow()
                                        .iter()
                                        .any(|d| d.as_path() == parent)
                            });
                        if is_removed_priority_dir && !affected.contains(&path) {
                            affected.push(path.clone());
                        }
                        if !affected.is_empty() {
                            if read_gate::is_paused(plain) {
                                self.deferred_events.borrow_mut().insert(path);
                            } else {
                                watch_only_files.extend(affected);
                            }
                        }
                    }
                }
            }
            if changed_bytes >= LOADED_CHUNK_BYTES || changed_files.len() >= WATCH_ONLY_CHUNK_PATHS
            {
                self.send(loader::Message::Changed { files: std::mem::take(&mut changed_files) });
                changed_bytes = 0;
            }
            if watch_only_files.len() >= WATCH_ONLY_CHUNK_PATHS {
                self.send(loader::Message::WatchOnly {
                    files: std::mem::take(&mut watch_only_files),
                });
            }
            if removed_recursive.len() >= WATCH_ONLY_CHUNK_PATHS {
                self.send(loader::Message::RemovedRecursive {
                    paths: std::mem::take(&mut removed_recursive),
                });
            }
        }
        if !changed_files.is_empty() {
            self.send(loader::Message::Changed { files: changed_files });
        }
        if !watch_only_files.is_empty() {
            self.send(loader::Message::WatchOnly { files: watch_only_files });
        }
        if !removed_recursive.is_empty() {
            self.send(loader::Message::RemovedRecursive { paths: removed_recursive });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn load_entry(
        mut watch: impl FnMut(&Path),
        entry: loader::Entry,
        do_watch: bool,
        send_message: impl Fn(AbsPathBuf),
        on_file_loaded: impl Fn(),
        send_loaded: impl Fn(Vec<(AbsPathBuf, Option<Vec<u8>>)>),
        chunk_threshold: usize,
        send_watch_only: impl Fn(Vec<AbsPathBuf>),
        watch_chunk_paths: usize,
        shutdown: &AtomicBool,
    ) {
        let mut loaded_buf: Vec<(AbsPathBuf, Option<Vec<u8>>)> = Vec::new();
        let mut loaded_bytes: usize = 0;
        let mut watch_only_buf: Vec<AbsPathBuf> = Vec::new();

        let mut push_loaded = |file: AbsPathBuf, contents: Option<Vec<u8>>| {
            loaded_bytes += contents.as_ref().map(|c| c.len()).unwrap_or(0);
            loaded_buf.push((file, contents));
            if loaded_bytes >= chunk_threshold {
                send_loaded(std::mem::take(&mut loaded_buf));
                loaded_bytes = 0;
            }
        };

        let mut push_watch_only = |file: AbsPathBuf| {
            watch_only_buf.push(file);
            if watch_only_buf.len() >= watch_chunk_paths {
                send_watch_only(std::mem::take(&mut watch_only_buf));
            }
        };

        match entry {
            loader::Entry::Files(files) => {
                for file in files {
                    if shutdown.load(Ordering::Relaxed) {
                        return;
                    }
                    if do_watch {
                        watch(file.as_ref());
                    }
                    let Some(contents) = read_scan(file.as_path(), shutdown) else { return };
                    on_file_loaded();
                    push_loaded(file, contents);
                }
            }
            loader::Entry::WatchOnlyFiles(files) => {
                for file in files {
                    if shutdown.load(Ordering::Relaxed) {
                        return;
                    }
                    if do_watch {
                        watch(file.as_ref());
                    }
                    on_file_loaded();
                    push_watch_only(file);
                }
            }
            loader::Entry::WatchOnlyDirs(dirs) => {
                for dir in dirs {
                    if shutdown.load(Ordering::Relaxed) {
                        return;
                    }
                    if do_watch {
                        watch(dir.as_ref());
                    }
                }
            }
            loader::Entry::Directories(dirs) => {
                // A scan-owned pool of dedicated reader threads turns the
                // sequential per-file `read` into parallel I/O. The walk stays on
                // this loader thread (it warms dentries and the mixed
                // walk+read pipeline is walk-bound); only the `read` syscalls fan
                // out. The pool is created here and joined before this arm
                // returns, so readers never outlive their scan — a repeat
                // `Message::Config` (processed only after this returns) and a
                // shutdown both leave no stragglers.
                let readers = reader_count();
                let (paths_tx, paths_rx) = bounded::<AbsPathBuf>(READER_PATHS_BOUND);
                let (results_tx, results_rx) =
                    bounded::<(AbsPathBuf, Gated<Option<Vec<u8>>>)>(READER_RESULTS_BOUND);
                let mut handles = Vec::with_capacity(readers);
                for i in 0..readers {
                    let paths_rx = paths_rx.clone();
                    let results_tx = results_tx.clone();
                    let handle = stdx::thread::Builder::new(
                        stdx::thread::ThreadIntent::Worker,
                        format!("VfsReader{i}"),
                    )
                    .spawn(move || {
                        // Read until the loader drops `paths_tx` (scan done) or the
                        // results channel disconnects (loader gone). No other
                        // side effects: the reader never touches the loader
                        // channel, only this private results channel.
                        while let Ok(path) = paths_rx.recv() {
                            // Never waits: a reader parked on a pause could not be joined when
                            // the loader shuts down. A refused file comes back as `Deferred`
                            // and the loader, which does see shutdown, waits for it.
                            let contents = read_or_defer(path.as_path());
                            if results_tx.send((path, contents)).is_err() {
                                break;
                            }
                        }
                    })
                    .expect("failed to spawn vfs reader thread");
                    handles.push(handle);
                }
                // The loader keeps only the producing end of `paths` and the
                // consuming end of `results`; dropping the others lets the
                // channels disconnect once the readers exit, terminating the
                // drain loop below.
                drop(paths_rx);
                drop(results_tx);

                let mut submitted: usize = 0;
                let mut delivered: usize = 0;
                let mut held_back: Vec<AbsPathBuf> = Vec::new();

                'walk: for root in &dirs.include {
                    if shutdown.load(Ordering::Relaxed) {
                        break 'walk;
                    }
                    if dirs.is_hard_excluded(root) {
                        continue;
                    }
                    if do_watch {
                        watch(root.as_ref());
                    }

                    send_message(root.clone());
                    let mut resolved = stdx::path_exclusion::ResolvedDirs::default();
                    let walkdir =
                        WalkDir::new(root).follow_links(true).into_iter().filter_entry(|entry| {
                            if shutdown.load(Ordering::Relaxed) {
                                return false;
                            }
                            let path = entry.path();
                            if !entry.file_type().is_dir() {
                                // A file symlink may point into an exclusion.
                                if entry.path_is_symlink() {
                                    return !dirs.hard_exclude.prunes_walked_dir(
                                        path,
                                        true,
                                        &mut resolved,
                                    );
                                }
                                return !dirs
                                    .hard_exclude
                                    .excludes_walked_file(path, &mut resolved);
                            }

                            if entry.path_is_symlink() && symlink_might_be_cyclic(path) {
                                return false;
                            }

                            dirs.exclude.iter().all(|it| it != path)
                                && (root == path || dirs.include.iter().all(|it| it != path))
                                && !dirs.hard_exclude.prunes_walked_dir(
                                    path,
                                    entry.path_is_symlink(),
                                    &mut resolved,
                                )
                        });

                    let files = walkdir.filter_map(|it| it.ok()).filter_map(|entry| {
                        let depth = entry.depth();
                        let is_dir = entry.file_type().is_dir();
                        let is_file = entry.file_type().is_file();
                        let abs_path = AbsPathBuf::try_from(
                            Utf8PathBuf::from_path_buf(entry.into_path()).ok()?,
                        )
                        .ok()?;
                        if depth < 2 && is_dir {
                            send_message(abs_path.clone());
                        }
                        if !is_file {
                            return None;
                        }
                        let ext = abs_path.extension().unwrap_or_default();
                        if dirs.extensions.iter().any(|it| it.eq_ignore_ascii_case(ext)) {
                            return Some((abs_path, loader::LoadMode::LoadContent));
                        }
                        for rule in &dirs.rules {
                            if rule.extensions.iter().any(|it| it.eq_ignore_ascii_case(ext)) {
                                return Some((abs_path, rule.load_mode));
                            }
                        }
                        None
                    });

                    for (file, mode) in files {
                        if shutdown.load(Ordering::Relaxed) {
                            break 'walk;
                        }
                        match mode {
                            loader::LoadMode::LoadContent => {
                                // Hand the path to the pool. On a full queue, the
                                // loader (not a reader) drains one finished read —
                                // this is the only place `push_loaded` runs, so
                                // the blocking loader-channel send always stays on
                                // this thread, and the in-flight memory is bounded.
                                let mut file = file;
                                loop {
                                    match paths_tx.try_send(file) {
                                        Ok(()) => {
                                            submitted += 1;
                                            break;
                                        }
                                        Err(TrySendError::Full(f)) => {
                                            match results_rx.recv() {
                                                Ok((path, contents)) => {
                                                    delivered += 1;
                                                    match contents {
                                                        Gated::Done(contents) => {
                                                            on_file_loaded();
                                                            push_loaded(path, contents);
                                                        }
                                                        Gated::Deferred => held_back.push(path),
                                                    }
                                                }
                                                // Readers vanished — abandon the
                                                // scan; the drain below joins them.
                                                Err(_) => break 'walk,
                                            }
                                            file = f;
                                        }
                                        Err(TrySendError::Disconnected(_)) => break 'walk,
                                    }
                                }
                            }
                            loader::LoadMode::WatchOnly => {
                                on_file_loaded();
                                push_watch_only(file);
                            }
                        }
                    }
                }

                // Stop submitting and drain every in-flight read. Draining to
                // disconnect (not to a submitted==delivered count) keeps a reader
                // blocked on a full results channel from hanging the join on an
                // aborted scan; once `paths_tx` is dropped the readers finish the
                // queue, emit their last results, and exit.
                drop(paths_tx);
                while let Ok((path, contents)) = results_rx.recv() {
                    delivered += 1;
                    match contents {
                        Gated::Done(contents) => {
                            on_file_loaded();
                            push_loaded(path, contents);
                        }
                        Gated::Deferred => held_back.push(path),
                    }
                }
                debug_assert_eq!(submitted, delivered, "every queued read must be delivered once");
                for handle in handles {
                    let () = handle.join();
                }
                // What a pause held back is read once its root opens, so the scan still
                // delivers every file before it reports itself finished.
                for path in held_back {
                    let Some(contents) = read_scan(path.as_path(), shutdown) else { break };
                    on_file_loaded();
                    push_loaded(path, contents);
                }
            }
        }

        let aborted = shutdown.load(Ordering::Relaxed);
        if !loaded_buf.is_empty() && !aborted {
            send_loaded(loaded_buf);
        }
        if !watch_only_buf.is_empty() && !aborted {
            send_watch_only(watch_only_buf);
        }
    }

    /// Decide what a single changed path should produce, tolerating removals.
    /// Existing paths are routed by their on-disk type; a path that no longer
    /// exists (a removal) is classified by path alone — a watched content file
    /// becomes a [`EventPathAction::Delete`] (so the consumer tombstones it)
    /// rather than being dropped because `fs::metadata` failed.
    ///
    /// Known limitation: a *coalesced* directory removal (where a watch backend
    /// reports only the directory path, not each child) classifies as `Ignore` —
    /// the directory has no extension, so its descendants are not individually
    /// tombstoned. On inotify (Linux) each child file under a recursive watch
    /// emits its own removal event, which IS handled, so this only affects
    /// backends that collapse a subtree delete into one directory event.
    fn insert_dynamic_watch_only(&self, abs: AbsPathBuf) {
        if self.dynamic_watch_only_entries.borrow_mut().insert(abs.clone()) {
            insert_ci_parent_index(&mut self.dynamic_watch_only_ci_by_parent.borrow_mut(), &abs);
        }
    }

    fn arm_external_project_dir(
        &self,
        proj_dir: &Path,
        abs_proj: &AbsPathBuf,
        watch_only_files: &mut Vec<AbsPathBuf>,
    ) {
        self.dynamic_watch_only_dirs.borrow_mut().insert(abs_proj.clone());
        self.watch(proj_dir);
        self.arm_blocking_configuration_dir(proj_dir);
        self.arm_edt_external_collections_under(proj_dir, watch_only_files);
        let probe_direct_xmls = |dir: &Path, out: &mut Vec<AbsPathBuf>| {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let child = entry.path();
                    if bsl_conventions::has_extension(&child, bsl_conventions::XML_EXTENSION)
                        && child.is_file()
                        && !self.is_hard_excluded(&child)
                    {
                        if let Some(abs) = Utf8PathBuf::from_path_buf(child)
                            .ok()
                            .and_then(|p| AbsPathBuf::try_from(p).ok())
                        {
                            out.push(abs);
                        }
                    }
                }
            }
        };
        probe_direct_xmls(proj_dir, watch_only_files);
        if let Some(src_dir) =
            bsl_conventions::find_child_ci_in(&bsl_conventions::RealFs, proj_dir, "src")
                .filter(|p| p.is_dir() && !self.is_hard_excluded(p))
        {
            if let Some(abs_src) = Utf8PathBuf::from_path_buf(src_dir.clone())
                .ok()
                .and_then(|p| AbsPathBuf::try_from(p).ok())
            {
                self.dynamic_watch_only_dirs.borrow_mut().insert(abs_src);
            }
            self.watch(&src_dir);
            self.arm_blocking_configuration_dir(&src_dir);
            self.arm_edt_external_collections_under(&src_dir, watch_only_files);
            probe_direct_xmls(&src_dir, watch_only_files);
        }
    }

    fn arm_blocking_configuration_dir(&self, dir: &Path) {
        let Some(cfg_dir) = bsl_conventions::find_child_ci_in(
            &bsl_conventions::RealFs,
            dir,
            bsl_conventions::ConventionalName::Configuration.canonical(),
        )
        .filter(|p| p.is_dir() && !self.is_hard_excluded(p)) else {
            return;
        };
        if let Some(abs_cfg) = Utf8PathBuf::from_path_buf(cfg_dir.clone())
            .ok()
            .and_then(|p| AbsPathBuf::try_from(p).ok())
        {
            self.dynamic_watch_only_dirs.borrow_mut().insert(abs_cfg);
        }
        self.watch(&cfg_dir);
        let marker = bsl_conventions::find_child_ci_in(
            &bsl_conventions::RealFs,
            &cfg_dir,
            bsl_conventions::ConventionalName::ConfigurationMdo.canonical(),
        )
        .unwrap_or_else(|| {
            cfg_dir.join(bsl_conventions::ConventionalName::ConfigurationMdo.canonical())
        });
        if !self.is_hard_excluded(&marker) {
            if let Some(abs_marker) = Utf8PathBuf::from_path_buf(marker.clone())
                .ok()
                .and_then(|p| AbsPathBuf::try_from(p).ok())
            {
                self.insert_dynamic_watch_only(abs_marker);
                self.watch(&marker);
            }
        }
    }

    fn arm_edt_external_object_dir(
        &self,
        obj_dir: &Path,
        obj_name: &str,
        defer_path: &AbsPathBuf,
        watch_only_files: &mut Vec<AbsPathBuf>,
    ) {
        let names = bsl_conventions::DirTree::child_names(&bsl_conventions::RealFs, obj_dir);
        let marker = bsl_conventions::find_listed_child_stem_exact(
            obj_dir,
            names.iter().map(std::ffi::OsString::as_os_str),
            obj_name,
            bsl_conventions::MDO_EXTENSION,
        )
        .unwrap_or_else(|| obj_dir.join(format!("{obj_name}.{}", bsl_conventions::MDO_EXTENSION)));
        if self.is_hard_excluded(&marker) {
            return;
        }
        if read_gate::is_paused(&marker) {
            self.deferred_events.borrow_mut().insert(defer_path.clone());
            self.deferred_appeared.borrow_mut().insert(defer_path.clone());
            return;
        }
        if let Some(abs) = Utf8PathBuf::from_path_buf(marker.clone())
            .ok()
            .and_then(|p| AbsPathBuf::try_from(p).ok())
        {
            self.insert_dynamic_watch_only(abs.clone());
            self.watch(&marker);
            if marker.is_file() {
                watch_only_files.push(abs);
            }
        }
    }

    fn arm_edt_external_collection_children(
        &self,
        col_dir: &Path,
        watch_only_files: &mut Vec<AbsPathBuf>,
    ) {
        let Ok(entries) = std::fs::read_dir(col_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let obj_dir = entry.path();
            if !obj_dir.is_dir() || self.is_hard_excluded(&obj_dir) {
                continue;
            }
            let Some(obj_name) = obj_dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(abs_obj) = Utf8PathBuf::from_path_buf(obj_dir.clone())
                .ok()
                .and_then(|p| AbsPathBuf::try_from(p).ok())
            else {
                continue;
            };
            self.arm_edt_external_object_dir(&obj_dir, obj_name, &abs_obj, watch_only_files);
        }
    }

    fn arm_edt_external_collections_under(
        &self,
        root_dir: &Path,
        watch_only_files: &mut Vec<AbsPathBuf>,
    ) {
        let Ok(entries) = std::fs::read_dir(root_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let col_dir = entry.path();
            if !col_dir.is_dir() || self.is_hard_excluded(&col_dir) {
                continue;
            }
            let Some(col_name) = col_dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !is_external_collection_dir_name(col_name) {
                continue;
            }
            if let Some(abs_col) = Utf8PathBuf::from_path_buf(col_dir.clone())
                .ok()
                .and_then(|p| AbsPathBuf::try_from(p).ok())
            {
                self.dynamic_watch_only_dirs.borrow_mut().insert(abs_col);
            }
            self.watch(&col_dir);
            self.arm_edt_external_collection_children(&col_dir, watch_only_files);
        }
    }

    fn rebuild_dynamic_ci_index(&self) {
        let mut idx = self.dynamic_watch_only_ci_by_parent.borrow_mut();
        idx.clear();
        for entry in self.dynamic_watch_only_entries.borrow().iter() {
            insert_ci_parent_index(&mut idx, entry);
        }
    }

    fn is_watched_only_file(&self, path: &AbsPathBuf) -> bool {
        if self.watched_only_file_entries.contains(path)
            || self.dynamic_watch_only_entries.borrow().contains(path)
        {
            return true;
        }
        // On case-sensitive filesystems, accept case variants of watched exact files
        // inside the same parent directory in O(1) with zero allocation on miss.
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return false;
        };
        let parent_path: &Path = parent.as_ref();
        if let Some(names) = self.watched_only_ci_by_parent.get(parent_path) {
            if names.iter().any(|n| n.eq_ignore_ascii_case(name)) {
                return true;
            }
        }
        self.dynamic_watch_only_ci_by_parent
            .borrow()
            .get(parent_path)
            .is_some_and(|names| names.iter().any(|n| n.eq_ignore_ascii_case(name)))
    }

    fn classify_event_path(&self, path: &AbsPathBuf) -> EventPathAction {
        if self.is_watched_only_file(path) {
            return EventPathAction::WatchOnly;
        }
        // Symlinks are followed here, as the initial scan follows them (`follow_links`):
        // a `.bsl` reached through a link is loaded at startup, so its later edits must
        // arrive too. Baseline files, the reason the type is inspected at all, are
        // answered by the exact-match check above and never reach this point.
        match fs::metadata(path).or_else(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                Err(error)
            } else {
                fs::symlink_metadata(path)
            }
        }) {
            Ok(meta) => {
                if meta.file_type().is_dir() {
                    // A directory the configuration does not take can still hold an include
                    // root of its own — a source root under a legacy exclude — which the
                    // load walks separately and which must not be lost when the tree
                    // around it appears.
                    if self.takes_dir(path) || !self.include_roots_below(path).is_empty() {
                        return EventPathAction::WatchDir;
                    }
                    return EventPathAction::Ignore;
                }
                if !meta.file_type().is_file() {
                    return EventPathAction::Ignore;
                }
                // A link created under a watched directory may lead into an exclusion.
                let is_link = fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink());
                if is_link && self.is_hard_excluded(path.as_ref()) {
                    return EventPathAction::Ignore;
                }
                match self.classify_watched_path(path) {
                    Some(loader::LoadMode::LoadContent) => EventPathAction::LoadContent,
                    Some(loader::LoadMode::WatchOnly) => EventPathAction::WatchOnly,
                    None => EventPathAction::Ignore,
                }
            }
            // Only an actual absence (`NotFound`) is a removal. A transient stat
            // error (permissions, interrupted, a momentary race) must NOT tombstone
            // an existing file, so anything else is ignored and left as-is.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                match self.classify_watched_path(path) {
                    Some(loader::LoadMode::LoadContent) => EventPathAction::Delete,
                    Some(loader::LoadMode::WatchOnly) => EventPathAction::WatchOnly,
                    // An extension-less path under a watched root that is gone is
                    // most likely a removed directory; hand it to the consumer to
                    // expand into its loaded descendants. (Removed unwatched FILES
                    // have an extension and are ignored — nothing tracks them.)
                    None if path.extension().is_none() && self.within_watched_root(path) => {
                        EventPathAction::DeleteSubtree
                    }
                    None => EventPathAction::Ignore,
                }
            }
            Err(_) => EventPathAction::Ignore,
        }
    }

    /// Whether `path` lies under one of the watched directory roots (used to
    /// recognize a removed directory, which has no extension to classify by).
    fn within_watched_root(&self, path: &AbsPathBuf) -> bool {
        self.watched_dir_entries.iter().any(|dir| dir.contains_dir(path))
    }

    fn classify_watched_path(&self, path: &AbsPathBuf) -> Option<loader::LoadMode> {
        if self.watched_file_entries.contains(path) {
            return Some(loader::LoadMode::LoadContent);
        }
        if self.is_watched_only_file(path) {
            return Some(loader::LoadMode::WatchOnly);
        }
        // A direct `.xml` appearing or disappearing inside a watched-only directory
        // (e.g. a competing `Old.xml` created directly under `epf/P` above normalized
        // `epf/P/src`) must be delivered as `WatchOnly` so topology checks run live.
        let plain: &Path = path.as_ref();
        if bsl_conventions::has_extension(plain, bsl_conventions::XML_EXTENSION)
            && !self.is_hard_excluded(plain)
            && plain.parent().is_some_and(|parent| {
                self.watched_only_dirs.iter().any(|d| d.as_path() == parent)
                    || self.dynamic_watch_only_dirs.borrow().iter().any(|d| d.as_path() == parent)
            })
        {
            return Some(loader::LoadMode::WatchOnly);
        }
        let mut found: Option<loader::LoadMode> = None;
        for dir in &self.watched_dir_entries {
            if let Some(m) = dir.classify_file(path) {
                match m {
                    loader::LoadMode::LoadContent => {
                        return Some(loader::LoadMode::LoadContent);
                    }
                    loader::LoadMode::WatchOnly => {
                        found.get_or_insert(loader::LoadMode::WatchOnly);
                    }
                }
            }
        }
        found
    }

    fn count_files_in_entry(entry: &loader::Entry, cancel: &AtomicBool) -> usize {
        match entry {
            loader::Entry::Files(files) | loader::Entry::WatchOnlyFiles(files) => files.len(),
            loader::Entry::WatchOnlyDirs(_) => 0,
            loader::Entry::Directories(dirs) => {
                let roots: Vec<&std::path::Path> =
                    dirs.include.iter().map(|p| p.as_path().as_ref()).collect();
                let excludes: Vec<&std::path::Path> =
                    dirs.exclude.iter().map(|p| p.as_path().as_ref()).collect();
                let mut extensions: Vec<&str> =
                    dirs.extensions.iter().map(|s| s.as_str()).collect();
                for rule in &dirs.rules {
                    for ext in &rule.extensions {
                        let s = ext.as_str();
                        if !extensions.contains(&s) {
                            extensions.push(s);
                        }
                    }
                }

                stdx::fs::parallel_count_cancellable(
                    &roots,
                    &stdx::fs::WalkConfig {
                        extensions: &extensions,
                        excludes: &excludes,
                        excluded: Some(&dirs.hard_exclude),
                        follow_links: true,
                    },
                    Some(cancel),
                )
            }
        }
    }

    /// What to hand `notify` for `path`, or `None` when it is already covered.
    ///
    /// A single file cannot be watched on its own, so an exactly-listed one is watched
    /// through its directory. That directory must NOT be registered non-recursively when
    /// a recursive watch over it already exists: `notify` replaces the mode of a path it
    /// already watches, so the narrower registration would silently drop events for
    /// every subdirectory — and the baseline lives in the project root by default,
    /// which is exactly such a directory. Events for the file arrive through the
    /// recursive watch anyway; `classify_event_path` recognises it by its own list.
    ///
    /// A directory with a hard exclusion anywhere beneath it — existing or not yet
    /// created — is watched non-recursively: a recursive watch would reach into the
    /// exclusion. [`Self::watch`] then covers its permitted children one by one.
    fn watch_target(&self, path: &Path) -> Option<(std::path::PathBuf, RecursiveMode, bool)> {
        if self.is_hard_excluded(path) {
            return None;
        }
        let covered_by_dir_entry = Utf8PathBuf::from_path_buf(path.to_path_buf())
            .ok()
            .and_then(|dir| AbsPathBuf::try_from(dir).ok())
            .is_some_and(|dir| {
                self.watched_dir_entries.iter().any(|entry| entry.contains_dir(&dir))
            });
        if !covered_by_dir_entry
            && (self.watched_only_dirs.iter().any(|dir| dir.as_path() == path)
                || self.dynamic_watch_only_dirs.borrow().iter().any(|dir| dir.as_path() == path))
        {
            let target = path.ancestors().find(|p| p.is_dir()).unwrap_or(path);
            if self.is_hard_excluded(target) {
                return None;
            }
            let covered = Utf8PathBuf::from_path_buf(target.to_path_buf())
                .ok()
                .and_then(|dir| AbsPathBuf::try_from(dir).ok())
                .is_some_and(|dir| {
                    self.watched_dir_entries.iter().any(|entry| entry.contains_dir(&dir))
                });
            return (!covered).then(|| (target.to_path_buf(), RecursiveMode::NonRecursive, true));
        }
        let exact = self
            .watched_file_entries
            .iter()
            .chain(&self.watched_only_file_entries)
            .any(|entry| entry.as_path() == path)
            || self.dynamic_watch_only_entries.borrow().iter().any(|entry| entry.as_path() == path);
        if !exact {
            return Some((path.to_path_buf(), self.directory_mode(path), false));
        }
        let parent = path.parent().unwrap_or(path);
        // If the exact file's immediate parent does not exist yet (e.g. a sibling's
        // `DT-INF/` or explicit root's `Configuration/`), watch its deepest existing
        // ancestor non-recursively so creating the child directory re-arms without
        // recursively scanning unrelated subtrees.
        let target = parent.ancestors().find(|p| p.is_dir()).unwrap_or(parent);
        if self.is_hard_excluded(target) {
            return None;
        }
        let covered = Utf8PathBuf::from_path_buf(target.to_path_buf())
            .ok()
            .and_then(|parent| AbsPathBuf::try_from(parent).ok())
            .is_some_and(|parent| {
                self.watched_dir_entries.iter().any(|dir| dir.contains_dir(&parent))
            });
        (!covered).then(|| (target.to_path_buf(), RecursiveMode::NonRecursive, true))
    }

    /// Register `path` with the running watcher unless a registration already
    /// standing covers it.
    ///
    /// The skip needs no platform gate, unlike the coverage question the workspace
    /// change hub answers per backend: what is skipped here is a target THIS actor
    /// registered and never released, so the registration is in place on every
    /// backend and re-issuing it can only cost. On FSEvents it costs the tree —
    /// `watch` rebuilds the single stream and starts it from "now".
    ///
    /// A directory narrowed to a non-recursive watch because of an exclusion below it
    /// replaces any recursive registration it had — the one case where a registration
    /// already standing does not answer — and its permitted child directories are
    /// watched in turn, each again recursively unless an exclusion lies below it too.
    /// Only the branches leading to an exclusion are descended; the excluded directory
    /// itself is never listed.
    fn watch(&self, path: &Path) {
        self.watch_visiting(path, &mut FxHashSet::default());
    }

    /// [`Self::watch`], remembering in `visited` the resolved directories a narrowed
    /// descent has entered: a symlink back into one of them — a loop — is not entered
    /// again.
    fn watch_visiting(&self, path: &Path, visited: &mut FxHashSet<PathBuf>) {
        let _ = self.watch_visiting_inner(
            path,
            visited,
            #[cfg(target_os = "macos")]
            true,
        );
    }

    fn watch_visiting_inner(
        &self,
        path: &Path,
        visited: &mut FxHashSet<PathBuf>,
        #[cfg(target_os = "macos")] log_budget_error: bool,
    ) -> bool {
        let Some((target, mode, is_exact_file)) = self.watch_target(path) else {
            return !self.is_hard_excluded(path);
        };
        let Some((state, _)) = &self.watcher else { return false };
        let narrowed = !is_exact_file
            && mode == RecursiveMode::NonRecursive
            && self.has_exclusion_below(&target);
        if narrowed && !visited.insert(fs::canonicalize(&target).unwrap_or_else(|_| target.clone()))
        {
            return true;
        }
        #[cfg(target_os = "macos")]
        let mut outcome: Option<WatchRecordResult> = None;
        {
            let mut state = state.borrow_mut();
            let stands = if narrowed {
                state.registered.get(&target) == Some(&RecursiveMode::NonRecursive)
            } else {
                registration_stands(&state.registered, &target, mode)
            };
            if !stands {
                #[cfg(target_os = "macos")]
                {
                    outcome = Some(state.watch_and_record(
                        target.clone(),
                        mode,
                        |p| self.has_exclusion_below(p),
                        log_budget_error,
                    ));
                }
                #[cfg(not(target_os = "macos"))]
                state.watch_and_record(target.clone(), mode);
            }
        }
        #[cfg(target_os = "macos")]
        let self_ok = match outcome {
            Some(WatchRecordResult::Watched(displaced)) => {
                for dir in displaced {
                    self.queue_pending_macos_dir(&dir);
                }
                true
            }
            Some(WatchRecordResult::Gone) | None => true,
            Some(WatchRecordResult::BudgetExhausted(displaced)) => {
                self.queue_pending_macos_path(path.to_path_buf());
                for dir in displaced {
                    self.queue_pending_macos_dir(&dir);
                }
                false
            }
            Some(WatchRecordResult::Failed) => {
                self.queue_pending_macos_path(path.to_path_buf());
                false
            }
        };
        #[cfg(not(target_os = "macos"))]
        let self_ok = true;
        if narrowed {
            match fs::read_dir(&target) {
                Ok(entries) => {
                    for entry in entries.flatten() {
                        let child = entry.path();
                        if fs::metadata(&child).is_ok_and(|meta| meta.is_dir())
                            && !self.is_hard_excluded(&child)
                        {
                            let _ = self.watch_visiting_inner(
                                &child,
                                visited,
                                #[cfg(target_os = "macos")]
                                log_budget_error,
                            );
                        }
                    }
                }
                Err(err) => {
                    #[cfg(target_os = "macos")]
                    if err.kind() != std::io::ErrorKind::NotFound {
                        self.queue_pending_macos_path(path.to_path_buf());
                    }
                    #[cfg(not(target_os = "macos"))]
                    let _ = err;
                }
            }
        }
        self_ok
    }

    /// Deliver what a directory that just appeared under a watched root already holds.
    ///
    /// A tree created elsewhere and moved in arrives as one event for its top: the files
    /// inside it were never created here, so no event will ever name them. The walk
    /// prunes exactly what the load does — a directory the configuration does not take,
    /// a hard exclusion under any spelling, a link that may lead back into itself, an
    /// include root of its own, which is walked separately as the load walks it — and
    /// classifies each file the way an event for it would be. Delivery is chunked like
    /// the load's and stops with it on shutdown: a moved-in tree can be a whole
    /// configuration.
    fn scan_appeared_dir(&self, dir: &AbsPathBuf) {
        let mut starts = if self.takes_dir(dir) { vec![dir.clone()] } else { Vec::new() };
        for include in self.include_roots_below(dir) {
            if !starts.contains(&include) {
                starts.push(include);
            }
        }
        let mut changed: Vec<(AbsPathBuf, Option<Vec<u8>>)> = Vec::new();
        let mut changed_bytes = 0usize;
        let mut watch_only: Vec<AbsPathBuf> = Vec::new();
        for start in &starts {
            let mut resolved = stdx::path_exclusion::ResolvedDirs::default();
            let walk = WalkDir::new(start).follow_links(true).into_iter().filter_entry(|entry| {
                if self.shutdown.load(Ordering::Relaxed) {
                    return false;
                }
                let path = entry.path();
                if entry.depth() == 0 {
                    return !self.watched_dir_entries.iter().any(|dirs| {
                        dirs.hard_exclude.prunes_walked_dir(
                            path,
                            entry.path_is_symlink(),
                            &mut resolved,
                        )
                    });
                }
                let is_dir = entry.file_type().is_dir();
                if !is_dir && !entry.path_is_symlink() {
                    return !self
                        .watched_dir_entries
                        .iter()
                        .any(|dirs| dirs.hard_exclude.excludes_walked_file(path, &mut resolved));
                }
                if entry.path_is_symlink() && is_dir && symlink_might_be_cyclic(path) {
                    return false;
                }
                let taken = Utf8PathBuf::from_path_buf(path.to_path_buf())
                    .ok()
                    .and_then(|path| AbsPathBuf::try_from(path).ok())
                    .is_some_and(|path| {
                        !is_dir
                            || (!starts.contains(&path)
                                && self.watched_dir_entries.iter().any(|dirs| {
                                    dirs.contains_dir(&path) && !dirs.include.contains(&path)
                                }))
                    });
                taken
                    && !self.watched_dir_entries.iter().any(|dirs| {
                        dirs.hard_exclude.prunes_walked_dir(
                            path,
                            entry.path_is_symlink(),
                            &mut resolved,
                        )
                    })
            });
            for entry in walk.filter_map(Result::ok) {
                if self.shutdown.load(Ordering::Relaxed) {
                    return;
                }
                if !entry.file_type().is_file() {
                    continue;
                }
                let Some(path) = Utf8PathBuf::from_path_buf(entry.into_path())
                    .ok()
                    .and_then(|path| AbsPathBuf::try_from(path).ok())
                else {
                    continue;
                };
                match self.classify_watched_path(&path) {
                    Some(loader::LoadMode::LoadContent) => {
                        let Gated::Done(contents) = read_or_defer(&path) else {
                            self.deferred_events.borrow_mut().insert(path);
                            continue;
                        };
                        changed_bytes += contents.as_ref().map_or(0, Vec::len);
                        changed.push((path, contents));
                        if changed_bytes >= LOADED_CHUNK_BYTES {
                            self.send(loader::Message::Changed {
                                files: std::mem::take(&mut changed),
                            });
                            changed_bytes = 0;
                        }
                    }
                    Some(loader::LoadMode::WatchOnly) => {
                        let plain: &Path = path.as_ref();
                        if read_gate::is_paused(plain) {
                            self.deferred_events.borrow_mut().insert(path);
                            continue;
                        }
                        watch_only.push(path);
                        if watch_only.len() >= WATCH_ONLY_CHUNK_PATHS {
                            self.send(loader::Message::WatchOnly {
                                files: std::mem::take(&mut watch_only),
                            });
                        }
                    }
                    None => {}
                }
            }
        }
        if !changed.is_empty() {
            self.send(loader::Message::Changed { files: changed });
        }
        if !watch_only.is_empty() {
            self.send(loader::Message::WatchOnly { files: watch_only });
        }
    }

    /// Whether the configuration takes the directory at `dir`.
    fn takes_dir(&self, dir: &AbsPathBuf) -> bool {
        self.watched_dir_entries.iter().any(|dirs| dirs.contains_dir(dir))
    }

    /// The include roots strictly below `dir` that are not hard-excluded.
    fn include_roots_below(&self, dir: &AbsPathBuf) -> Vec<AbsPathBuf> {
        let mut roots: Vec<AbsPathBuf> = Vec::new();
        for dirs in &self.watched_dir_entries {
            for include in &dirs.include {
                if include != dir
                    && include.starts_with(dir)
                    && !dirs.is_hard_excluded(include)
                    && !roots.contains(include)
                {
                    roots.push(include.clone());
                }
            }
        }
        roots
    }

    /// The mode a directory under a watched root is registered with.
    fn directory_mode(&self, dir: &Path) -> RecursiveMode {
        if self.has_exclusion_below(dir) {
            RecursiveMode::NonRecursive
        } else {
            RecursiveMode::Recursive
        }
    }

    fn is_hard_excluded(&self, path: &Path) -> bool {
        self.watched_dir_entries.iter().any(|dir| dir.hard_exclude.is_excluded_resolved(path))
    }

    fn has_exclusion_below(&self, dir: &Path) -> bool {
        self.watched_dir_entries
            .iter()
            .any(|dirs| dirs.hard_exclude.has_exclusion_below_resolved(dir))
    }

    /// Give up the registrations at and beneath `path` once it is actually gone.
    ///
    /// The release cannot hang on how the path classifies: a registered target may be a
    /// directory the watched sets name nowhere — the uncovered parent of an
    /// exactly-listed file — and such a path classifies as `Ignore` when it disappears,
    /// so nothing would ever release it and a directory recreated under that name would
    /// look already watched. The disk is asked only when a record is actually held, and
    /// only an outright absence counts: a transient stat error must never drop a live
    /// watch.
    fn release_watch_if_gone(&self, path: &AbsPath) {
        let Some((state, _)) = &self.watcher else { return };
        let target: &Path = path.as_ref();
        if !state.borrow().registered.contains_key(target) {
            return;
        }
        let gone = fs::symlink_metadata(target)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
        if gone {
            let mut state = state.borrow_mut();
            forget_registrations_beneath(&mut state.registered, target);
            #[cfg(target_os = "macos")]
            {
                state.canonical_at_watch.retain(|k, _| !k.starts_with(target));
                state.consolidated_roots.retain(|k| !k.starts_with(target));
            }
        }
    }

    /// Re-arm registered watches at or beneath paths touched by a `Modify(Name)` or
    /// `Remove` event.
    ///
    /// On Linux, notify 9's `MOVED_TO`/`MOVED_FROM`/`DELETE` drops all user watches under
    /// the path prefix (`remove_watch(path, true)`). On Windows, moving an unregistered
    /// ancestor leaves child `ReadDirectoryChangesW` handles alive until unwatched
    /// explicitly. On macOS, retargeting a symlink leaves the previous canonical key in
    /// FSEvents unless unwatched explicitly. Lookup uses `BTreeMap::range` so ordinary
    /// file events with no matching directory registration take O(log N).
    fn rearm_replaced_symlink_watches(&self, paths: &[PathBuf]) {
        let Some((state, _)) = &self.watcher else { return };
        let mut to_rearm: Vec<(PathBuf, RecursiveMode)> = Vec::new();
        {
            let mut state = state.borrow_mut();
            for path in paths {
                let below: Vec<(PathBuf, RecursiveMode)> = state
                    .registered
                    .range::<Path, _>((
                        std::ops::Bound::Included(path.as_path()),
                        std::ops::Bound::Unbounded,
                    ))
                    .take_while(|(target, _)| target.starts_with(path))
                    .map(|(target, &mode)| (target.clone(), mode))
                    .collect();
                if below.is_empty() {
                    continue;
                }
                #[cfg(any(target_os = "linux", target_os = "android"))]
                let ancestor_registered = state.registered.contains_key(path);
                for (target, _) in &below {
                    #[cfg(any(target_os = "linux", target_os = "android"))]
                    if !ancestor_registered {
                        let _ = state.watcher.unwatch(target);
                    }
                    #[cfg(windows)]
                    let _ = state.watcher.unwatch(target);
                    #[cfg(target_os = "macos")]
                    let _ = state.unwatch_macos_entry(target);
                    #[cfg(target_os = "macos")]
                    state.consolidated_roots.remove(target);
                    state.registered.remove(target);
                }
                to_rearm.extend(below);
            }
        }
        to_rearm.sort_by_key(|(path, _)| path.components().count());
        for (target, mode) in to_rearm {
            if !target.is_dir() || self.is_hard_excluded(&target) {
                continue;
            }
            let covered_by_dir_entry = Utf8PathBuf::from_path_buf(target.clone())
                .ok()
                .and_then(|dir| AbsPathBuf::try_from(dir).ok())
                .is_some_and(|dir| self.takes_dir(&dir));
            if covered_by_dir_entry {
                self.watch(&target);
            } else {
                #[cfg(target_os = "macos")]
                let mut outcome: Option<(PathBuf, WatchRecordResult)> = None;
                {
                    let mut state = state.borrow_mut();
                    if !registration_stands(&state.registered, &target, mode) {
                        #[cfg(target_os = "macos")]
                        {
                            let res = state.watch_and_record(
                                target.clone(),
                                mode,
                                |p| self.has_exclusion_below(p),
                                true,
                            );
                            outcome = Some((target, res));
                        }
                        #[cfg(not(target_os = "macos"))]
                        state.watch_and_record(target, mode);
                    }
                }
                #[cfg(target_os = "macos")]
                match outcome {
                    Some((_, WatchRecordResult::Watched(displaced))) => {
                        for d in displaced {
                            self.queue_pending_macos_dir(&d);
                        }
                    }
                    Some((dir, WatchRecordResult::BudgetExhausted(displaced))) => {
                        self.queue_pending_macos_dir(&dir);
                        for d in displaced {
                            self.queue_pending_macos_dir(&d);
                        }
                    }
                    Some((dir, WatchRecordResult::Failed)) => {
                        self.queue_pending_macos_dir(&dir);
                    }
                    Some((_, WatchRecordResult::Gone)) | None => {}
                }
            }
        }
    }

    /// Give up the registrations this configuration no longer asks for.
    ///
    /// A watcher that survives a reconfiguration would otherwise hold every target it
    /// was ever given: on inotify a descriptor per directory of a tree nobody watches
    /// any more, and a wake-up for each of its events. The sweep finds nothing while
    /// the configuration is stable, so the stream rebuild an `unwatch` costs on
    /// FSEvents is paid only when the requested set genuinely shrank, and paid BEFORE
    /// the scan, which then re-reads whatever the rebuild dropped.
    ///
    /// The sweep runs with a full configuration only. [`Self::set_watch_only_files`]
    /// releases nothing: on FSEvents an `unwatch` rebuilds the stream, and only a scan,
    /// which that update does not run, would recover what the rebuild dropped. The
    /// registration of a name the update removed therefore stands until the next
    /// configuration or until its directory disappears.
    fn requested_file_target_dirs(&self) -> FxHashSet<PathBuf> {
        let mut requested_file_targets: FxHashSet<PathBuf> = FxHashSet::default();
        for file in self
            .watched_file_entries
            .iter()
            .chain(&self.watched_only_file_entries)
            .chain(self.dynamic_watch_only_entries.borrow().iter())
        {
            let p: &Path = file.as_ref();
            if self.is_hard_excluded(p) {
                continue;
            }
            let parent = p.parent().unwrap_or(p);
            let target = if parent.is_dir() {
                parent
            } else {
                parent.ancestors().skip(1).find(|a| a.is_dir()).unwrap_or(parent)
            };
            if !self.is_hard_excluded(target) {
                requested_file_targets.insert(target.to_path_buf());
            }
        }
        requested_file_targets
    }

    fn release_watches_no_longer_requested(&self) {
        let Some((state, _)) = &self.watcher else { return };
        // Precompute exact-file target directories ONCE in O(M) instead of scanning all
        // exact files for every registered watch in O(N * M).
        let requested_file_targets = self.requested_file_target_dirs();
        let wants_recursive = |target: &Path| {
            Utf8PathBuf::from_path_buf(target.to_path_buf())
                .ok()
                .and_then(|p| AbsPathBuf::try_from(p).ok())
                .is_some_and(|p| self.watched_dir_entries.iter().any(|dir| dir.contains_dir(&p)))
                && !self.has_exclusion_below(target)
        };
        let stale: Vec<PathBuf> = {
            let state = state.borrow();
            state
                .registered
                .iter()
                .filter(|(target, mode)| {
                    #[cfg(target_os = "macos")]
                    if state.consolidated_roots.contains(*target) {
                        if self.has_exclusion_below(target) {
                            return true;
                        }
                        let covers_any =
                            requested_file_targets.iter().any(|req| req.starts_with(target))
                                || self.watched_dir_entries.iter().any(|dir| {
                                    dir.include
                                        .iter()
                                        .any(|inc| abs_as_path(inc.as_path()).starts_with(target))
                                })
                                || self
                                    .watched_only_dirs
                                    .iter()
                                    .any(|dir| abs_as_path(dir.as_path()).starts_with(target))
                                || self
                                    .dynamic_watch_only_dirs
                                    .borrow()
                                    .iter()
                                    .any(|dir| abs_as_path(dir.as_path()).starts_with(target));
                        return !covers_any;
                    }
                    !self.registration_is_requested_with(target, &requested_file_targets)
                        || (**mode == RecursiveMode::Recursive && !wants_recursive(target))
                })
                .map(|(target, _)| target.clone())
                .collect()
        };
        if stale.is_empty() {
            return;
        }
        let mut state = state.borrow_mut();
        for target in stale {
            state.unwatch_and_remove(&target);
        }
    }

    #[cfg(test)]
    fn registration_is_requested(&self, target: &Path) -> bool {
        let requested_file_targets = self.requested_file_target_dirs();
        self.registration_is_requested_with(target, &requested_file_targets)
    }

    /// Whether the current configuration still asks for a registration on `target`,
    /// given the precomputed set of exact-file target directories.
    fn registration_is_requested_with(
        &self,
        target: &Path,
        requested_file_targets: &FxHashSet<PathBuf>,
    ) -> bool {
        if self.is_hard_excluded(target) {
            return false;
        }
        if requested_file_targets.contains(target) {
            return true;
        }
        let Some(target) = Utf8PathBuf::from_path_buf(target.to_path_buf())
            .ok()
            .and_then(|path| AbsPathBuf::try_from(path).ok())
        else {
            return false;
        };
        self.watched_dir_entries.iter().any(|dir| dir.contains_dir(&target))
            || self.watched_only_dirs.contains(&target)
            || self.dynamic_watch_only_dirs.borrow().contains(&target)
    }

    /// Replace the exact watch-only list, as [`loader::Handle::set_watch_only_files`]
    /// promises: register every listed file, announce only the names the previous list
    /// lacked, and neither scan nor release a registration.
    fn set_watch_only_files(&mut self, files: Vec<AbsPathBuf>) {
        let mut seen = FxHashSet::default();
        let added: Vec<AbsPathBuf> = files
            .iter()
            .filter(|file| !self.watched_only_file_entries.contains(*file) && seen.insert(*file))
            .cloned()
            .collect();
        // Replaced BEFORE watching: `watch_target` reads this set to place an exact file
        // on its parent directory.
        self.watched_only_file_entries = files.iter().cloned().collect();
        self.watched_only_ci_by_parent.clear();
        for file in &files {
            insert_ci_parent_index(&mut self.watched_only_ci_by_parent, file);
        }
        // Every name, not only the new ones: a standing registration is skipped, while
        // one `release_watch_if_gone` forgot is placed again, as a load pass would.
        for file in &files {
            self.watch(file.as_ref());
        }
        if !added.is_empty() {
            self.send(loader::Message::WatchOnly { files: added });
        }
    }

    #[track_caller]
    fn send(&self, msg: loader::Message) {
        if self.shutdown.load(Ordering::Relaxed) {
            return;
        }
        if let Err(crossbeam_channel::SendError(_)) = self.sender.send(msg) {
            tracing::debug!("loader receiver disconnected, aborting vfs scan");
            self.shutdown.store(true, Ordering::Release);
        }
    }
}

/// Probe `<dir>/DT-INF/PROJECT.PMF` case-insensitively without walking any other entry.
fn insert_ci_parent_index(index: &mut FxHashMap<PathBuf, Vec<String>>, file: &AbsPathBuf) {
    if let (Some(parent), Some(name)) = (file.parent(), file.file_name()) {
        let entry = index.entry(AsRef::<Path>::as_ref(parent).to_path_buf()).or_default();
        if !entry.iter().any(|existing| existing.eq_ignore_ascii_case(name)) {
            entry.push(name.to_owned());
        }
    }
}

fn is_external_container_dir_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("epf") || name.eq_ignore_ascii_case("erf")
}

fn is_priority_ext_dir_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("cfe") || stdx::case::eq_ignore_case(name, "Расширения")
}

fn is_priority_container_dir_name(name: &str) -> bool {
    is_priority_ext_dir_name(name) || is_external_container_dir_name(name)
}

fn is_external_collection_dir_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("ExternalDataProcessors")
        || name.eq_ignore_ascii_case("ExternalReports")
        || matches!(
            name.to_lowercase().as_str(),
            "внешниеобработки" | "внешниеотчеты" | "внешниеотчёты" | "внешниеотче\u{0308}ты"
        )
}

fn probe_edt_project_manifest(dir: &Path) -> Option<PathBuf> {
    let dt_inf = bsl_conventions::find_child_ci_in(
        &bsl_conventions::RealFs,
        dir,
        bsl_conventions::ConventionalName::DtInf.canonical(),
    )?;
    if !dt_inf.is_dir() {
        return None;
    }
    let pmf = bsl_conventions::find_child_ci_in(
        &bsl_conventions::RealFs,
        &dt_inf,
        bsl_conventions::ConventionalName::ProjectPmf.canonical(),
    )?;
    pmf.is_file().then_some(pmf)
}

/// If `entry` lies beneath the newly appeared directory `plain` (matching either
/// exact prefix or an ASCII-case-insensitive component at `plain`'s depth, e.g.
/// `ext/SRC` matching `ext/src/Configuration/Configuration.mdo`), walk the remaining
/// suffix components case-insensitively on disk and return the resolved path.
fn resolve_entry_under_appeared_dir(entry: &Path, plain: &Path) -> Option<PathBuf> {
    let tail = if let Ok(rel) = entry.strip_prefix(plain) {
        rel.components().collect::<Vec<_>>()
    } else {
        let plain_parent = plain.parent()?;
        let plain_name = plain.file_name()?.to_str()?;
        let rel = entry.strip_prefix(plain_parent).ok()?;
        let mut comps = rel.components();
        let first = comps.next()?;
        if !first.as_os_str().to_str().is_some_and(|s| s.eq_ignore_ascii_case(plain_name)) {
            return None;
        }
        comps.collect::<Vec<_>>()
    };
    let mut current = plain.to_path_buf();
    for comp in tail {
        let name = comp.as_os_str();
        if current.is_dir() {
            if let Some(name_str) = name.to_str() {
                current =
                    bsl_conventions::find_child_ci_in(&bsl_conventions::RealFs, &current, name_str)
                        .unwrap_or_else(|| current.join(name));
            } else {
                current = current.join(name);
            }
        } else {
            current = current.join(name);
        }
    }
    Some(current)
}

/// Whether an existing registration covers `target` in `mode`.
///
/// Re-registering physically covered descendants adds native directory handles
/// without adding coverage. Preserve raw spelling through a child link: watching
/// its resolved target instead would change the paths consumers receive.
fn registration_stands(
    registered: &std::collections::BTreeMap<PathBuf, RecursiveMode>,
    target: &Path,
    mode: RecursiveMode,
) -> bool {
    match registered.get(target) {
        Some(RecursiveMode::Recursive) => return true,
        Some(RecursiveMode::NonRecursive) if mode == RecursiveMode::NonRecursive => return true,
        _ => {}
    }
    let Ok(canonical_target) = fs::canonicalize(target) else { return false };
    target.ancestors().skip(1).any(|ancestor| {
        registered.get(ancestor) == Some(&RecursiveMode::Recursive)
            && fs::canonicalize(ancestor).is_ok_and(|canonical_ancestor| {
                canonical_ancestor.join(target.strip_prefix(ancestor).unwrap()) == canonical_target
            })
    })
}

/// Drop the records for `path` and everything below it.
///
/// A registration lives on the directory it was placed on: once that directory is
/// gone the backend has released it (inotify drops the descriptor), so a surviving
/// record would make a directory recreated under the same name look already watched
/// and leave it blind for the life of the process.
fn forget_registrations_beneath(
    registered: &mut std::collections::BTreeMap<PathBuf, RecursiveMode>,
    path: &Path,
) {
    let keys: Vec<PathBuf> = registered
        .range::<Path, _>((std::ops::Bound::Included(path), std::ops::Bound::Unbounded))
        .take_while(|(target, _)| target.starts_with(path))
        .map(|(target, _)| target.clone())
        .collect();
    for key in keys {
        registered.remove(&key);
    }
}

/// What the one content read found.
enum Read {
    /// The content, absent for a file that cannot be read.
    Content(Option<Vec<u8>>),
    /// A pause began after the gate's cached answer was taken, and the file was given back
    /// before anything was read: the caller defers or waits, like for any paused path.
    Paused,
}

/// The only place a file's CONTENT is read from disk. Nothing else in this crate may call it:
/// go through [`read_or_defer`], [`read_blocking`] or [`read_scan`], so that every read honours
/// the pause gate (`stdx::read_gate`). It re-checks the pause right after the open, so a read that
/// starts after the signal never holds the file against the writer. A test keeps count of its
/// callers.
fn read_checked(path: &AbsPath) -> Read {
    let plain: &Path = path.as_ref();
    match read_gate::read_unless_paused(plain) {
        Ok(Some(bytes)) => Read::Content(Some(bytes)),
        Ok(None) => Read::Paused,
        Err(_) => Read::Content(None),
    }
}

/// The outcome of a read that the pause gate may refuse.
#[derive(Debug)]
enum Gated<T> {
    Done(T),
    /// The pause is in force for this path; nothing was read.
    Deferred,
}

/// Run `read` unless the pause gate covers `path`. `read` is a parameter so a test can prove
/// that a refused read never reaches the file system.
fn read_through_gate<T>(path: &AbsPath, read: impl FnOnce(&AbsPath) -> T) -> Gated<T> {
    let plain: &Path = path.as_ref();
    if read_gate::is_paused(plain) {
        Gated::Deferred
    } else {
        Gated::Done(read(path))
    }
}

/// For a reader that can record the path and come back to it.
fn read_or_defer(path: &AbsPath) -> Gated<Option<Vec<u8>>> {
    match read_through_gate(path, read_checked) {
        Gated::Done(Read::Content(content)) => Gated::Done(content),
        Gated::Done(Read::Paused) | Gated::Deferred => Gated::Deferred,
    }
}

/// For a reader that cannot defer: waits (bounded by the pause lease) until the path may be
/// read. `None` when `cancelled` fired first, as for an unreadable file.
fn read_blocking(path: &AbsPath, cancelled: &dyn Fn() -> bool) -> Option<Vec<u8>> {
    let plain: &Path = path.as_ref();
    loop {
        if read_gate::wait_until_open(plain, cancelled) == Wait::Cancelled {
            return None;
        }
        if let Read::Content(content) = read_checked(path) {
            return content;
        }
    }
}

/// [`read_blocking`] for a scan: `None` means the loader is shutting down, `Some` carries the
/// content (itself absent for an unreadable file).
fn read_scan(path: &AbsPath, shutdown: &AtomicBool) -> Option<Option<Vec<u8>>> {
    let cancelled = || shutdown.load(Ordering::Relaxed);
    let plain: &Path = path.as_ref();
    loop {
        if read_gate::wait_until_open(plain, &cancelled) == Wait::Cancelled {
            return None;
        }
        if let Read::Content(content) = read_checked(path) {
            return Some(content);
        }
    }
}

/// Remove and return the paths of `set` whose root is not paused any more.
fn abs_as_path(path: &AbsPath) -> &Path {
    <AbsPath as AsRef<Path>>::as_ref(path)
}

fn take_open(set: &RefCell<FxHashSet<AbsPathBuf>>) -> Vec<AbsPathBuf> {
    let mut set = set.borrow_mut();
    let open: Vec<AbsPathBuf> = set
        .iter()
        .filter(|path| {
            let plain: &Path = path.as_ref();
            !read_gate::is_paused(plain)
        })
        .cloned()
        .collect();
    for path in &open {
        set.remove(path);
    }
    open
}

fn log_notify_error<T>(res: notify::Result<T>) -> Option<T> {
    res.map_err(|err| tracing::warn!("notify error: {}", err)).ok()
}

fn symlink_might_be_cyclic(path: &Path) -> bool {
    let Ok(destination) = std::fs::read_link(path) else {
        return false;
    };

    let is_relative_parent =
        destination.components().all(|c| matches!(c, Component::CurDir | Component::ParentDir));

    is_relative_parent || path.starts_with(destination)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;
    use stdx::path_exclusion::ExcludedPaths;
    use vfs::loader::Handle;

    /// Bound of a wait for an event that a regression would never deliver: 60 s under
    /// `timing_contract`, and ten minutes otherwise.
    const HANG_WATCHDOG: Duration =
        if cfg!(timing_contract) { Duration::from_secs(60) } else { Duration::from_secs(10 * 60) };

    fn fixture(count: usize, bytes_per_file: usize) -> (tempfile::TempDir, loader::Directories) {
        let dir = stdx::test_temp::tempdir().expect("tempdir");
        for i in 0..count {
            let path = dir.path().join(format!("file_{i}.txt"));
            std::fs::write(&path, vec![b'x'; bytes_per_file]).expect("write fixture");
        }
        let abs_root = AbsPathBuf::assert_utf8(dir.path().to_path_buf());
        let dirs = loader::Directories {
            extensions: vec!["txt".to_string()],
            include: vec![abs_root],
            exclude: vec![],
            hard_exclude: Default::default(),
            rules: Vec::new(),
        };
        (dir, dirs)
    }

    #[derive(Default)]
    struct LoadCapture {
        loaded: Vec<Vec<(AbsPathBuf, usize)>>,
        watch_only: Vec<Vec<AbsPathBuf>>,
        walked_dirs: Vec<AbsPathBuf>,
    }

    fn run(dirs: loader::Directories, threshold: usize) -> Vec<Vec<(AbsPathBuf, usize)>> {
        let shutdown = AtomicBool::new(false);
        run_with_shutdown(dirs, threshold, &shutdown)
    }

    fn run_with_shutdown(
        dirs: loader::Directories,
        threshold: usize,
        shutdown: &AtomicBool,
    ) -> Vec<Vec<(AbsPathBuf, usize)>> {
        run_full_with_shutdown(dirs, threshold, WATCH_ONLY_CHUNK_PATHS, shutdown).loaded
    }

    fn run_full(dirs: loader::Directories, threshold: usize, watch_chunk: usize) -> LoadCapture {
        let shutdown = AtomicBool::new(false);
        run_full_with_shutdown(dirs, threshold, watch_chunk, &shutdown)
    }

    fn run_full_with_shutdown(
        dirs: loader::Directories,
        threshold: usize,
        watch_chunk: usize,
        shutdown: &AtomicBool,
    ) -> LoadCapture {
        let loaded: Mutex<Vec<Vec<(AbsPathBuf, usize)>>> = Mutex::new(Vec::new());
        let watch_only: Mutex<Vec<Vec<AbsPathBuf>>> = Mutex::new(Vec::new());
        let walked_dirs: Mutex<Vec<AbsPathBuf>> = Mutex::new(Vec::new());
        NotifyActor::load_entry(
            |_| {},
            loader::Entry::Directories(dirs),
            false,
            |path| walked_dirs.lock().unwrap().push(path),
            || {},
            |files| {
                let summary =
                    files.into_iter().map(|(p, c)| (p, c.map(|c| c.len()).unwrap_or(0))).collect();
                loaded.lock().unwrap().push(summary);
            },
            threshold,
            |files| {
                watch_only.lock().unwrap().push(files);
            },
            watch_chunk,
            shutdown,
        );
        LoadCapture {
            loaded: loaded.into_inner().unwrap(),
            watch_only: watch_only.into_inner().unwrap(),
            walked_dirs: walked_dirs.into_inner().unwrap(),
        }
    }

    #[test]
    fn under_threshold_emits_single_chunk() {
        let (_guard, dirs) = fixture(5, 4 * 1024);
        let chunks = run(dirs, 1024 * 1024);
        assert_eq!(chunks.len(), 1, "expected one chunk under threshold, got {chunks:#?}");
        assert_eq!(chunks[0].len(), 5);
    }

    #[test]
    fn over_threshold_emits_multiple_chunks() {
        let (_guard, dirs) = fixture(8, 4 * 1024);
        let chunks = run(dirs, 10 * 1024);
        assert!(
            chunks.len() >= 3,
            "expected multiple chunks over threshold, got {} chunks: {:#?}",
            chunks.len(),
            chunks,
        );
        let total_files: usize = chunks.iter().map(|c| c.len()).sum();
        assert_eq!(total_files, 8, "all files must be emitted exactly once across chunks");
    }

    #[test]
    fn empty_entry_emits_no_chunks() {
        let (_guard, dirs) = fixture(0, 0);
        let chunks = run(dirs, 1024);
        assert!(chunks.is_empty(), "empty entry must not emit any Loaded message");
    }

    #[test]
    fn oversized_single_file_becomes_own_chunk() {
        let (_guard, dirs) = fixture(1, 8 * 1024);
        let chunks = run(dirs, 1024);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].len(), 1);
        assert_eq!(chunks[0][0].1, 8 * 1024);
    }

    #[test]
    fn parallel_pool_delivers_every_file_exactly_once() {
        // With N>1 readers, every walked file must be delivered once: no loss,
        // no duplication, regardless of read-completion order.
        let (_guard, dirs) = fixture(500, 64);
        let chunks = run(dirs, 1024 * 1024);
        let all: Vec<AbsPathBuf> = chunks.into_iter().flatten().map(|(p, _)| p).collect();
        let unique: std::collections::HashSet<AbsPathBuf> = all.iter().cloned().collect();
        assert_eq!(all.len(), 500, "each file must be delivered exactly once");
        assert_eq!(unique.len(), 500, "all 500 distinct files must be delivered");
    }

    #[test]
    fn slow_consumer_backpressure_does_not_deadlock() {
        // A consumer that sleeps on every `send_loaded` parks the loader while
        // readers fill the bounded results channel; the loader must keep draining
        // and still deliver every file (backpressure smoke test).
        let (_guard, dirs) = fixture(300, 4 * 1024);
        let shutdown = AtomicBool::new(false);
        let delivered = Mutex::new(0usize);
        NotifyActor::load_entry(
            |_| {},
            loader::Entry::Directories(dirs),
            false,
            |_| {},
            || {},
            |files| {
                std::thread::sleep(std::time::Duration::from_millis(1));
                *delivered.lock().unwrap() += files.len();
            },
            8 * 1024,
            |_| {},
            WATCH_ONLY_CHUNK_PATHS,
            &shutdown,
        );
        assert_eq!(*delivered.lock().unwrap(), 300, "every file delivered despite slow consumer");
    }

    #[test]
    fn shutdown_midscan_joins_readers_without_hang() {
        // Flipping the shutdown latch partway through the scan must terminate the
        // walk, drain in-flight reads, and join the reader pool (reaching the
        // assertion at all proves the join did not hang). The aborted scan
        // suppresses the tail flush, so not all files are delivered.
        let (_guard, dirs) = fixture(500, 64);
        let shutdown = AtomicBool::new(false);
        let seen = AtomicUsize::new(0);
        let delivered = Mutex::new(0usize);
        NotifyActor::load_entry(
            |_| {},
            loader::Entry::Directories(dirs),
            false,
            |_| {},
            || {
                if seen.fetch_add(1, Ordering::AcqRel) + 1 >= 10 {
                    shutdown.store(true, Ordering::Release);
                }
            },
            |files| {
                *delivered.lock().unwrap() += files.len();
            },
            1024 * 1024,
            |_| {},
            WATCH_ONLY_CHUNK_PATHS,
            &shutdown,
        );
        assert!(*delivered.lock().unwrap() <= 500);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_file_is_delivered_as_none() {
        // A file that exists at walk time but whose bytes cannot be read (here a
        // 0o000 file) is delivered with `None` contents, so the consumer can
        // degrade it rather than the read being silently dropped.
        use std::os::unix::fs::PermissionsExt;

        let dir = stdx::test_temp::tempdir().expect("tempdir");
        let readable = dir.path().join("ok.txt");
        std::fs::write(&readable, b"hello").expect("write readable");
        let blocked = dir.path().join("blocked.txt");
        std::fs::write(&blocked, b"secret").expect("write blocked");
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000))
            .expect("chmod 000");

        // Root bypasses permission bits — if we can still read it, skip.
        if std::fs::read(&blocked).is_ok() {
            let _ = std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o644));
            return;
        }

        let abs_root = AbsPathBuf::assert_utf8(dir.path().to_path_buf());
        let dirs = loader::Directories {
            extensions: vec!["txt".to_string()],
            include: vec![abs_root],
            exclude: vec![],
            hard_exclude: Default::default(),
            rules: Vec::new(),
        };

        let shutdown = AtomicBool::new(false);
        let loaded: Mutex<Vec<(AbsPathBuf, Option<usize>)>> = Mutex::new(Vec::new());
        NotifyActor::load_entry(
            |_| {},
            loader::Entry::Directories(dirs),
            false,
            |_| {},
            || {},
            |files| {
                let mut g = loaded.lock().unwrap();
                for (p, c) in files {
                    g.push((p, c.map(|v| v.len())));
                }
            },
            1024 * 1024,
            |_| {},
            WATCH_ONLY_CHUNK_PATHS,
            &shutdown,
        );

        let _ = std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o644));

        let loaded = loaded.into_inner().unwrap();
        let find =
            |name: &str| loaded.iter().find(|(p, _)| p.file_name() == Some(name)).map(|(_, c)| *c);
        assert_eq!(find("ok.txt"), Some(Some(5)), "readable file delivers its bytes");
        assert_eq!(find("blocked.txt"), Some(None), "unreadable file delivers None");
    }

    fn fixture_mixed(
        bsl_count: usize,
        xml_count: usize,
        bytes_per_file: usize,
    ) -> (tempfile::TempDir, AbsPathBuf) {
        let dir = stdx::test_temp::tempdir().expect("tempdir");
        for i in 0..bsl_count {
            let path = dir.path().join(format!("module_{i}.bsl"));
            std::fs::write(&path, vec![b'x'; bytes_per_file]).expect("write bsl fixture");
        }
        for i in 0..xml_count {
            let path = dir.path().join(format!("form_{i}.xml"));
            std::fs::write(&path, vec![b'x'; bytes_per_file]).expect("write xml fixture");
        }
        let abs_root = AbsPathBuf::assert_utf8(dir.path().to_path_buf());
        (dir, abs_root)
    }

    #[test]
    fn watch_only_rule_dispatches_to_separate_buffer() {
        let (_guard, root) = fixture_mixed(3, 5, 1024);
        let dirs = loader::Directories {
            extensions: vec!["bsl".to_string()],
            include: vec![root],
            exclude: vec![],
            hard_exclude: Default::default(),
            rules: vec![loader::FileRule {
                extensions: vec!["xml".to_string()],
                load_mode: loader::LoadMode::WatchOnly,
            }],
        };

        let cap = run_full(dirs, 1024 * 1024, 1024);
        let total_loaded: usize = cap.loaded.iter().map(|c| c.len()).sum();
        let total_watch_only: usize = cap.watch_only.iter().map(|c| c.len()).sum();
        assert_eq!(total_loaded, 3, "exactly the 3 .bsl files should be loaded");
        assert_eq!(total_watch_only, 5, "exactly the 5 .xml files should be watch-only");

        for chunk in &cap.loaded {
            for (path, _) in chunk {
                assert_ne!(path.extension(), Some("xml"), "xml must not be in loaded buffer");
            }
        }
        for chunk in &cap.watch_only {
            for path in chunk {
                assert_ne!(path.extension(), Some("bsl"), "bsl must not be in watch-only buffer");
            }
        }
    }

    #[test]
    fn pure_watch_only_emits_only_watch_only_chunks() {
        let (_guard, root) = fixture_mixed(0, 4, 1024);
        let dirs = loader::Directories {
            extensions: vec![],
            include: vec![root],
            exclude: vec![],
            hard_exclude: Default::default(),
            rules: vec![loader::FileRule {
                extensions: vec!["xml".to_string()],
                load_mode: loader::LoadMode::WatchOnly,
            }],
        };

        let cap = run_full(dirs, 1024 * 1024, 1024);
        assert!(cap.loaded.is_empty(), "no content extensions configured, got {:#?}", cap.loaded);
        let total_watch_only: usize = cap.watch_only.iter().map(|c| c.len()).sum();
        assert_eq!(total_watch_only, 4);
    }

    #[test]
    fn explicit_watch_only_files_are_never_read() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = AbsPathBuf::assert_utf8(dir.path().join("baseline.json"));
        std::fs::write(path.as_path(), b"secret").unwrap();
        let loaded = Mutex::new(Vec::new());
        let watched = Mutex::new(Vec::new());
        NotifyActor::load_entry(
            |_| {},
            loader::Entry::WatchOnlyFiles(vec![path.clone()]),
            false,
            |_| {},
            || {},
            |files| loaded.lock().unwrap().extend(files),
            LOADED_CHUNK_BYTES,
            |files| watched.lock().unwrap().extend(files),
            WATCH_ONLY_CHUNK_PATHS,
            &AtomicBool::new(false),
        );
        assert!(loaded.into_inner().unwrap().is_empty());
        assert_eq!(watched.into_inner().unwrap(), vec![path]);
    }

    #[test]
    fn watch_only_chunking_respects_path_threshold() {
        let (_guard, root) = fixture_mixed(0, 7, 64);
        let dirs = loader::Directories {
            extensions: vec![],
            include: vec![root],
            exclude: vec![],
            hard_exclude: Default::default(),
            rules: vec![loader::FileRule {
                extensions: vec!["xml".to_string()],
                load_mode: loader::LoadMode::WatchOnly,
            }],
        };

        let cap = run_full(dirs, 1024 * 1024, 3);
        assert!(
            cap.watch_only.len() >= 3,
            "expected ≥3 watch-only chunks at threshold 3, got {} chunks",
            cap.watch_only.len(),
        );
        let total: usize = cap.watch_only.iter().map(|c| c.len()).sum();
        assert_eq!(total, 7, "all watch-only paths emitted exactly once");
    }

    #[test]
    fn extensions_win_over_rules_for_same_extension() {
        let (_guard, root) = fixture_mixed(0, 2, 64);
        let dirs = loader::Directories {
            extensions: vec!["xml".to_string()],
            include: vec![root],
            exclude: vec![],
            hard_exclude: Default::default(),
            rules: vec![loader::FileRule {
                extensions: vec!["xml".to_string()],
                load_mode: loader::LoadMode::WatchOnly,
            }],
        };

        let cap = run_full(dirs, 1024 * 1024, 1024);
        let total_loaded: usize = cap.loaded.iter().map(|c| c.len()).sum();
        assert_eq!(total_loaded, 2, "extensions must win — both .xml load as content");
        assert!(cap.watch_only.is_empty(), "watch-only buffer must stay empty");
    }

    #[test]
    fn count_files_unions_extensions_and_rules() {
        let (_guard, root) = fixture_mixed(3, 5, 64);
        let dirs = loader::Directories {
            extensions: vec!["bsl".to_string()],
            include: vec![root],
            exclude: vec![],
            hard_exclude: Default::default(),
            rules: vec![loader::FileRule {
                extensions: vec!["xml".to_string()],
                load_mode: loader::LoadMode::WatchOnly,
            }],
        };
        let cancel = AtomicBool::new(false);
        let count = NotifyActor::count_files_in_entry(&loader::Entry::Directories(dirs), &cancel);
        assert_eq!(count, 8, "count must union extensions + rules");
    }

    #[test]
    fn hard_exclusions_agree_across_count_and_initial_load() {
        let guard = stdx::test_temp::tempdir().unwrap();
        let root = AbsPathBuf::assert_utf8(guard.path().canonicalize().unwrap());
        let write = |relative: &str| {
            let path = AsRef::<Path>::as_ref(&root).join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x").unwrap();
        };
        write("Allowed.bsl");
        write(".tmp/Hidden.bsl");
        write(".tmp/Hidden.xml");
        write(".tmp2/Visible.bsl");
        write(".git/Legacy.bsl");
        write("build/Legacy.bsl");
        write(".vscode/Legacy.bsl");
        write(".buildfoo/Visible.bsl");
        let root_path = AsRef::<Path>::as_ref(&root);
        let dirs = loader::Directories {
            extensions: vec!["bsl".to_owned()],
            include: vec![root.clone()],
            exclude: [".git", "build", ".vscode"]
                .into_iter()
                .map(|name| AbsPathBuf::assert_utf8(root_path.join(name)))
                .collect(),
            hard_exclude: ExcludedPaths::new([root_path.join(".tmp")]),
            rules: vec![loader::FileRule {
                extensions: vec!["xml".to_owned()],
                load_mode: loader::LoadMode::WatchOnly,
            }],
        };

        let count = NotifyActor::count_files_in_entry(
            &loader::Entry::Directories(dirs.clone()),
            &AtomicBool::new(false),
        );
        let cap = run_full(dirs, 1024 * 1024, 1024);
        let loaded: Vec<_> = cap.loaded.into_iter().flatten().collect();
        let watch_only: Vec<_> = cap.watch_only.into_iter().flatten().collect();

        assert_eq!(count, 3);
        assert_eq!(loaded.len(), 3, "{loaded:?}");
        assert!(loaded.iter().all(|path| {
            !AsRef::<Path>::as_ref(&path.0).starts_with(AsRef::<Path>::as_ref(&root).join(".tmp"))
        }));
        assert!(watch_only.is_empty(), "an excluded XML reached the watch-only batch");
        assert!(loaded
            .iter()
            .any(|path| AsRef::<Path>::as_ref(&path.0).ends_with(".tmp2/Visible.bsl")));
        assert!(loaded
            .iter()
            .any(|path| AsRef::<Path>::as_ref(&path.0).ends_with(".buildfoo/Visible.bsl")));
        assert!(loaded.iter().all(|path| {
            [".git", "build", ".vscode"]
                .into_iter()
                .all(|legacy| !AsRef::<Path>::as_ref(&path.0).starts_with(root_path.join(legacy)))
        }));
        assert!(cap.walked_dirs.iter().any(|path| path.as_path() == root_path));
        assert!(
            cap.walked_dirs
                .iter()
                .all(|path| { !AsRef::<Path>::as_ref(path).starts_with(root_path.join(".tmp")) }),
            "the initial loader entered the hard-excluded directory: {:?}",
            cap.walked_dirs
        );
        assert!(
            cap.walked_dirs.iter().any(|path| AsRef::<Path>::as_ref(path).ends_with(".tmp2")),
            "the initial loader did not visit the allowed prefix sibling: {:?}",
            cap.walked_dirs
        );
    }

    #[test]
    fn initial_walk_skips_files_and_directories_matched_by_exclusion_patterns() {
        let guard = stdx::test_temp::tempdir().unwrap();
        let root = AbsPathBuf::assert_utf8(guard.path().canonicalize().unwrap());
        let root_path = AsRef::<Path>::as_ref(&root);
        let write = |relative: &str| {
            let path = root_path.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x").unwrap();
        };
        write("Allowed.bsl");
        write("temp/Hidden.bsl");
        write(".tool/Hidden.bsl");
        write("Reports/R/Templates/T/Ext/Generated.bsl");
        write("Reports/R/Ext/ObjectModule.bsl");
        write("temporary/Visible.bsl");
        let patterns = ["temp", ".tool", "**/Generated.bsl"];
        let dirs = loader::Directories {
            extensions: vec!["bsl".to_owned()],
            include: vec![root.clone()],
            exclude: Vec::new(),
            hard_exclude: ExcludedPaths::default().with_patterns(root_path, patterns).unwrap(),
            rules: Vec::new(),
        };

        let count = NotifyActor::count_files_in_entry(
            &loader::Entry::Directories(dirs.clone()),
            &AtomicBool::new(false),
        );
        let cap = run_full(dirs, 1024 * 1024, 1024);
        let mut loaded: Vec<String> = cap
            .loaded
            .into_iter()
            .flatten()
            .map(|entry| {
                let path = AsRef::<Path>::as_ref(&entry.0).strip_prefix(root_path).unwrap();
                path.to_string_lossy().replace('\\', "/")
            })
            .collect();
        loaded.sort();

        assert_eq!(
            loaded,
            ["Allowed.bsl", "Reports/R/Ext/ObjectModule.bsl", "temporary/Visible.bsl"]
        );
        assert_eq!(count, 3, "the counting walk disagrees with the loading walk");
        assert!(
            cap.walked_dirs.iter().all(|path| {
                let path = AsRef::<Path>::as_ref(path);
                !path.starts_with(root_path.join("temp"))
                    && !path.starts_with(root_path.join(".tool"))
            }),
            "the walk entered a directory a pattern excludes: {:?}",
            cap.walked_dirs
        );
    }

    fn actor_with_watched_dirs(dirs: Vec<loader::Directories>) -> NotifyActor {
        let (tx, _rx) = crossbeam_channel::unbounded::<loader::Message>();
        let mut actor = NotifyActor::new(tx, Arc::new(AtomicBool::new(false)));
        actor.watched_dir_entries = dirs;
        actor
    }

    fn dirs_for(
        root: &AbsPathBuf,
        content_ext: &[&str],
        watch_ext: &[&str],
    ) -> loader::Directories {
        let rules = if watch_ext.is_empty() {
            Vec::new()
        } else {
            vec![loader::FileRule {
                extensions: watch_ext.iter().map(|s| (*s).to_string()).collect(),
                load_mode: loader::LoadMode::WatchOnly,
            }]
        };
        loader::Directories {
            extensions: content_ext.iter().map(|s| (*s).to_string()).collect(),
            include: vec![root.clone()],
            exclude: vec![],
            hard_exclude: Default::default(),
            rules,
        }
    }

    #[test]
    fn classify_watched_path_dispatches_load_modes() {
        let (_g, root) = fixture_mixed(0, 0, 0);
        let dirs = dirs_for(&root, &["bsl"], &["xml"]);
        let actor = actor_with_watched_dirs(vec![dirs]);

        let bsl =
            AbsPathBuf::assert_utf8(AsRef::<std::path::Path>::as_ref(&root).join("Module.bsl"));
        let xml = AbsPathBuf::assert_utf8(AsRef::<std::path::Path>::as_ref(&root).join("Form.xml"));
        let other =
            AbsPathBuf::assert_utf8(AsRef::<std::path::Path>::as_ref(&root).join("README.md"));

        assert_eq!(actor.classify_watched_path(&bsl), Some(loader::LoadMode::LoadContent));
        assert_eq!(actor.classify_watched_path(&xml), Some(loader::LoadMode::WatchOnly));
        assert_eq!(actor.classify_watched_path(&other), None);
    }

    /// The initial scan follows symlinks, so a source file reached through one is
    /// loaded — and its later edits have to arrive as content, not be ignored. Baseline
    /// files keep their exact-match handling and are unaffected.
    #[cfg(unix)]
    #[test]
    fn classify_event_path_follows_a_symlinked_source() {
        let (_g, root) = fixture_mixed(0, 0, 0);
        let dirs = dirs_for(&root, &["bsl"], &["json"]);
        let mut actor = actor_with_watched_dirs(vec![dirs]);
        let join = |name: &str| {
            AbsPathBuf::assert_utf8(AsRef::<std::path::Path>::as_ref(&root).join(name))
        };

        let real = join("real.bsl");
        std::fs::write(AsRef::<std::path::Path>::as_ref(&real), b"x").unwrap();
        let link = join("Link.bsl");
        std::os::unix::fs::symlink("real.bsl", AsRef::<std::path::Path>::as_ref(&link)).unwrap();
        assert_eq!(actor.classify_event_path(&real), EventPathAction::LoadContent);
        assert_eq!(
            actor.classify_event_path(&link),
            EventPathAction::LoadContent,
            "a symlinked source must still deliver its content"
        );

        // A baseline file listed exactly stays watch-only, symlink or not.
        let baseline = join("baseline.json");
        std::fs::write(AsRef::<std::path::Path>::as_ref(&baseline), b"{}").unwrap();
        actor.watched_only_file_entries.insert(baseline.clone());
        assert_eq!(actor.classify_event_path(&baseline), EventPathAction::WatchOnly);
    }

    /// An exactly-listed file inside a recursively watched directory must not
    /// re-register that directory: `notify` would replace the recursive mode with the
    /// narrower one and stop delivering events from every subdirectory. The baseline
    /// file sits in the project root by default, so this is the ordinary case.
    #[test]
    fn watch_target_keeps_a_recursive_directory_recursive() {
        let (_g, root) = fixture_mixed(0, 0, 0);
        let dirs = dirs_for(&root, &["bsl"], &["json"]);
        let mut actor = actor_with_watched_dirs(vec![dirs]);
        let inside =
            AbsPathBuf::assert_utf8(AsRef::<std::path::Path>::as_ref(&root).join("baseline.json"));
        actor.watched_only_file_entries.insert(inside.clone());

        assert_eq!(
            actor.watch_target(inside.as_ref() as &std::path::Path),
            None,
            "the recursive watch already covers it"
        );

        // A directory is still registered recursively.
        let subdir = AbsPathBuf::assert_utf8(AsRef::<std::path::Path>::as_ref(&root).join("sub"));
        assert_eq!(
            actor.watch_target(subdir.as_ref() as &std::path::Path),
            Some((
                (subdir.as_ref() as &std::path::Path).to_path_buf(),
                RecursiveMode::Recursive,
                false,
            ))
        );

        // A file OUTSIDE every watched directory still needs its own parent watch.
        let outside_dir = stdx::test_temp::tempdir().unwrap();
        let outside = AbsPathBuf::assert_utf8(outside_dir.path().join("baseline.json"));
        actor.watched_only_file_entries.insert(outside.clone());
        assert_eq!(
            actor.watch_target(outside.as_ref() as &std::path::Path),
            Some((outside_dir.path().to_path_buf(), RecursiveMode::NonRecursive, true))
        );
    }

    #[test]
    fn a_future_hard_exclusion_narrows_ancestors_and_is_never_watched() {
        let guard = stdx::test_temp::tempdir().unwrap();
        let root = AbsPathBuf::assert_utf8(guard.path().canonicalize().unwrap());
        let hidden = AsRef::<Path>::as_ref(&root).join("hidden");
        let future = AsRef::<Path>::as_ref(&root).join("future/deep");
        std::fs::create_dir_all(&hidden).unwrap();
        std::fs::create_dir_all(AsRef::<Path>::as_ref(&root).join("allowed")).unwrap();
        let mut dirs = dirs_for(&root, &["bsl"], &["xml"]);
        dirs.hard_exclude = ExcludedPaths::new([hidden.clone(), future.clone()]);
        let mut actor = actor_with_watched_dirs(vec![dirs]);

        assert_eq!(
            actor.watch_target(AsRef::<Path>::as_ref(&root)),
            Some((AsRef::<Path>::as_ref(&root).to_path_buf(), RecursiveMode::NonRecursive, false))
        );
        assert_eq!(actor.watch_target(&hidden), None);
        assert_eq!(
            actor.watch_target(&AsRef::<Path>::as_ref(&root).join("allowed")),
            Some((AsRef::<Path>::as_ref(&root).join("allowed"), RecursiveMode::Recursive, false,))
        );

        give_a_live_watcher(&mut actor);
        actor.watch(AsRef::<Path>::as_ref(&root));
        let registered = registered_of(&actor);
        assert!(
            registered.iter().all(|(path, mode)| {
                *mode != RecursiveMode::Recursive
                    || (!hidden.starts_with(path) && !future.starts_with(path))
            }),
            "recursive watch crosses an exclusion: {registered:?}"
        );
        assert!(registered.keys().all(|path| !path.starts_with(&hidden)));

        // The excluded write goes first: one watcher hands its events over in the order they
        // happened, so the allowed write is the sentinel — by the time it is delivered, an event
        // for the excluded one would have been too.
        let hidden_runtime = hidden.join("RuntimeHidden.bsl");
        let allowed_runtime = AsRef::<Path>::as_ref(&root).join("allowed/RuntimeAllowed.bsl");
        std::fs::write(&hidden_runtime, "").unwrap();
        std::fs::write(&allowed_runtime, "").unwrap();
        let (_, receiver) = actor.watcher.as_ref().unwrap();
        let deadline = std::time::Instant::now() + HANG_WATCHDOG;
        let mut delivered = Vec::new();
        while std::time::Instant::now() < deadline
            && !delivered.iter().any(|path: &PathBuf| path.ends_with("RuntimeAllowed.bsl"))
        {
            if let Ok(Ok(event)) = receiver.recv_timeout(Duration::from_millis(50)) {
                delivered.extend(event.paths);
            }
        }
        if cfg!(timing_contract) {
            while let Ok(Ok(event)) = receiver.recv_timeout(Duration::from_millis(100)) {
                delivered.extend(event.paths);
            }
        }
        assert!(
            delivered.iter().any(|path| path.ends_with("RuntimeAllowed.bsl")),
            "positive control: the real loader watcher missed the allowed write: {delivered:?}"
        );
        assert!(
            delivered.iter().all(|path| !path.ends_with("RuntimeHidden.bsl")),
            "the real loader watcher delivered an excluded write: {delivered:?}"
        );
    }

    #[test]
    fn a_hard_exclusion_equal_to_the_watch_root_registers_nothing() {
        let guard = stdx::test_temp::tempdir().unwrap();
        let root = AbsPathBuf::assert_utf8(guard.path().canonicalize().unwrap());
        let root_path = AsRef::<Path>::as_ref(&root);
        let mut dirs = dirs_for(&root, &["bsl"], &["xml"]);
        dirs.hard_exclude = ExcludedPaths::new([root_path.to_path_buf()]);
        let mut actor = actor_with_watched_dirs(vec![dirs.clone()]);
        give_a_live_watcher(&mut actor);

        actor.watch(root.as_path().as_ref());

        assert!(registered_of(&actor).is_empty(), "an excluded root was watched");
        assert_eq!(
            NotifyActor::count_files_in_entry(
                &loader::Entry::Directories(dirs.clone()),
                &AtomicBool::new(false),
            ),
            0
        );
        let loaded = run_full(dirs, 1024 * 1024, 1024);
        assert!(loaded.loaded.is_empty());
        assert!(loaded.watch_only.is_empty());
        assert!(loaded.walked_dirs.is_empty(), "an excluded root was traversed");
    }

    #[cfg(windows)]
    #[test]
    fn an_excluded_v8_import_directory_can_be_deleted_and_recreated_on_windows() {
        let guard = stdx::test_temp::tempdir().unwrap();
        let root = AbsPathBuf::assert_utf8(guard.path().canonicalize().unwrap());
        let root_path = AsRef::<Path>::as_ref(&root);
        let service_parent = root_path.join(".v8vscedit");
        let import = service_parent.join("import-temp");
        let allowed = root_path.join("allowed");
        std::fs::create_dir_all(&import).unwrap();
        std::fs::create_dir_all(&allowed).unwrap();
        let mut dirs = dirs_for(&root, &["bsl"], &[]);
        dirs.hard_exclude = ExcludedPaths::new([import.clone()]);
        let mut actor = actor_with_watched_dirs(vec![dirs]);
        give_a_live_watcher(&mut actor);
        actor.watch(root_path);

        for round in 0..3 {
            std::fs::write(import.join(format!("Hidden{round}.bsl")), "").unwrap();
            std::fs::remove_dir_all(&service_parent)
                .expect("the server must not hold a handle inside the excluded service tree");
            std::fs::create_dir_all(&import).unwrap();
        }

        let allowed_file = allowed.join("StillWatched.bsl");
        std::fs::write(&allowed_file, "").unwrap();
        let (_, receiver) = actor.watcher.as_ref().unwrap();
        let deadline = std::time::Instant::now() + HANG_WATCHDOG;
        let mut delivered = Vec::new();
        while std::time::Instant::now() < deadline
            && !delivered.iter().any(|path: &PathBuf| path == &allowed_file)
        {
            if let Ok(Ok(event)) = receiver.recv_timeout(Duration::from_millis(50)) {
                delivered.extend(event.paths);
            }
        }
        assert!(delivered.iter().any(|path| path == &allowed_file), "{delivered:?}");
        assert!(
            delivered.iter().all(|path| path == &import || !path.starts_with(&import)),
            "{delivered:?}"
        );
    }

    #[test]
    fn classify_event_path_delivers_removals_and_loads_existing() {
        let (_g, root) = fixture_mixed(0, 0, 0);
        let dirs = dirs_for(&root, &["bsl"], &["xml"]);
        let actor = actor_with_watched_dirs(vec![dirs]);

        let join = |name: &str| {
            AbsPathBuf::assert_utf8(AsRef::<std::path::Path>::as_ref(&root).join(name))
        };

        // A removed (no longer stat-able) watched content file must be delivered
        // as a deletion, not dropped — this is the regression guard.
        assert_eq!(actor.classify_event_path(&join("Gone.bsl")), EventPathAction::Delete);
        // A removed watch-only file routes to metadata invalidation.
        assert_eq!(actor.classify_event_path(&join("Gone.xml")), EventPathAction::WatchOnly);
        // A removed unwatched FILE (has an extension) is ignored.
        assert_eq!(actor.classify_event_path(&join("Gone.md")), EventPathAction::Ignore);
        // A removed extension-less path under a watched root looks like a removed
        // directory → handed to the consumer to expand into descendants.
        assert_eq!(actor.classify_event_path(&join("RemovedDir")), EventPathAction::DeleteSubtree);

        // An existing watched content file still loads its bytes.
        let existing = join("Module.bsl");
        std::fs::write(AsRef::<std::path::Path>::as_ref(&existing), b"x").unwrap();
        assert_eq!(actor.classify_event_path(&existing), EventPathAction::LoadContent);
    }

    #[test]
    fn classify_watched_path_is_case_insensitive() {
        let (_g, root) = fixture_mixed(0, 0, 0);
        let dirs = dirs_for(&root, &["bsl"], &["xml"]);
        let actor = actor_with_watched_dirs(vec![dirs]);

        let bsl_upper =
            AbsPathBuf::assert_utf8(AsRef::<std::path::Path>::as_ref(&root).join("Module.BSL"));
        let xml_upper =
            AbsPathBuf::assert_utf8(AsRef::<std::path::Path>::as_ref(&root).join("Form.XML"));
        assert_eq!(actor.classify_watched_path(&bsl_upper), Some(loader::LoadMode::LoadContent));
        assert_eq!(actor.classify_watched_path(&xml_upper), Some(loader::LoadMode::WatchOnly));
    }

    #[test]
    fn classify_watched_path_load_content_wins_across_entries() {
        let (_g, root) = fixture_mixed(0, 0, 0);
        let load_first = vec![dirs_for(&root, &["xml"], &[]), dirs_for(&root, &[], &["xml"])];
        let load_last = vec![dirs_for(&root, &[], &["xml"]), dirs_for(&root, &["xml"], &[])];
        let xml = AbsPathBuf::assert_utf8(AsRef::<std::path::Path>::as_ref(&root).join("a.xml"));

        let actor1 = actor_with_watched_dirs(load_first);
        let actor2 = actor_with_watched_dirs(load_last);
        assert_eq!(actor1.classify_watched_path(&xml), Some(loader::LoadMode::LoadContent));
        assert_eq!(actor2.classify_watched_path(&xml), Some(loader::LoadMode::LoadContent));
    }

    #[test]
    fn pre_set_shutdown_skips_scan_and_flush() {
        let (_guard, dirs) = fixture(50, 1024);
        let shutdown = AtomicBool::new(true);
        let chunks = run_with_shutdown(dirs, 100 * 1024, &shutdown);
        assert!(chunks.is_empty(), "shutdown latch must suppress all sends, got {chunks:#?}");
    }

    #[test]
    fn a_standing_registration_answers_only_for_what_it_covers() {
        let guard = stdx::test_temp::tempdir().unwrap();
        let base = guard.path().canonicalize().unwrap();
        let root = base.join("root");
        let leaf = root.join("leaf");
        let child = leaf.join("child");
        let sibling = base.join("root-sibling");
        let other = base.join("other");
        for directory in [&child, &sibling, &other] {
            fs::create_dir_all(directory).unwrap();
        }
        let mut registered = std::collections::BTreeMap::new();
        registered.insert(root.clone(), RecursiveMode::Recursive);
        for target in [&root, &leaf, &child] {
            for mode in [RecursiveMode::Recursive, RecursiveMode::NonRecursive] {
                assert!(registration_stands(&registered, target, mode));
            }
        }
        for target in [&sibling, &other, &base] {
            assert!(!registration_stands(&registered, target, RecursiveMode::NonRecursive));
        }
        assert!(!registration_stands(&registered, &root.join("missing"), RecursiveMode::Recursive));

        registered.insert(root.clone(), RecursiveMode::NonRecursive);
        assert!(registration_stands(&registered, &root, RecursiveMode::NonRecursive));
        assert!(
            !registration_stands(&registered, &root, RecursiveMode::Recursive),
            "a narrower registration must not suppress the widening call",
        );
        for mode in [RecursiveMode::Recursive, RecursiveMode::NonRecursive] {
            assert!(!registration_stands(&registered, &leaf, mode));
        }
        registered.insert(leaf, RecursiveMode::Recursive);
        assert!(registration_stands(&registered, &child, RecursiveMode::Recursive));
    }

    #[test]
    fn a_standing_recursive_registration_covers_descendant_directory_events() {
        let guard = stdx::test_temp::tempdir().unwrap();
        let root = AbsPathBuf::assert_utf8(guard.path().canonicalize().unwrap().join("cf"));
        let root_path: &Path = root.as_ref();
        let partners = root_path.join("Catalogs/Partners");
        let ext = partners.join("Ext");
        fs::create_dir_all(&ext).unwrap();
        let descriptor = root_path.join("Catalogs/Partners.xml");
        let descriptor_bytes = b"\xef\xbb\xbf<Metadata>Partners</Metadata>\r\n";
        let module_bytes = b"\xef\xbb\xbfProcedure Test()\r\nEndProcedure\r\n";
        fs::write(&descriptor, descriptor_bytes).unwrap();
        fs::write(ext.join("ObjectModule.bsl"), module_bytes).unwrap();
        let mut actor = actor_with_watched_dirs(vec![dirs_for(&root, &["bsl"], &["xml"])]);
        give_a_live_watcher(&mut actor);
        actor.watch(root_path);
        actor.watch(&partners);
        actor.watch(&ext);

        assert_eq!(
            registered_of(&actor),
            FxHashMap::from_iter([(root_path.to_path_buf(), RecursiveMode::Recursive)]),
            "directory events below a recursive root must not open descendant watches"
        );

        #[cfg(windows)]
        {
            let buyers = root_path.join("Catalogs/Buyers");
            let renamed_descriptor = root_path.join("Catalogs/Buyers.xml");
            fs::rename(&descriptor, &renamed_descriptor).unwrap();
            fs::rename(&partners, &buyers).unwrap();
            assert!(!descriptor.exists());
            assert!(!partners.exists());
            assert_eq!(fs::read(renamed_descriptor).unwrap(), descriptor_bytes);
            assert_eq!(fs::read(buyers.join("Ext/ObjectModule.bsl")).unwrap(), module_bytes);
            assert_eq!(registered_of(&actor).len(), 1);
        }
    }

    #[cfg(unix)]
    fn directory_alias(target: &Path, alias: &Path) {
        std::os::unix::fs::symlink(target, alias).unwrap();
    }

    #[cfg(windows)]
    fn directory_alias(target: &Path, alias: &Path) {
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};

        #[link(name = "kernel32")]
        unsafe extern "system" {
            #[link_name = "DeviceIoControl"]
            fn device_io_control(
                handle: *mut std::ffi::c_void,
                code: u32,
                input: *const std::ffi::c_void,
                input_len: u32,
                output: *mut std::ffi::c_void,
                output_len: u32,
                returned: *mut u32,
                overlapped: *mut std::ffi::c_void,
            ) -> i32;
        }

        fs::create_dir(alias).unwrap();
        let target_text = target.canonicalize().unwrap().to_string_lossy().into_owned();
        let print = target_text.strip_prefix(r"\\?\").unwrap_or(&target_text);
        let substitute: Vec<u16> = format!(r"\??\{print}").encode_utf16().collect();
        let print: Vec<u16> = print.encode_utf16().collect();
        let mut data = Vec::new();
        data.extend_from_slice(&0xA0000003u32.to_le_bytes());
        let path_bytes = (substitute.len() + print.len() + 2) * 2;
        data.extend_from_slice(&((8 + path_bytes) as u16).to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        for value in [0, substitute.len() * 2, (substitute.len() + 1) * 2, print.len() * 2] {
            data.extend_from_slice(&(value as u16).to_le_bytes());
        }
        for value in substitute.into_iter().chain(Some(0)).chain(print).chain(Some(0)) {
            data.extend_from_slice(&value.to_le_bytes());
        }
        let handle = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(0x02000000 | 0x00200000)
            .open(alias)
            .unwrap();
        let mut returned = 0;
        // SAFETY: the owned directory handle and initialized mount-point buffer stay
        // alive through FSCTL_SET_REPARSE_POINT; no symbolic-link privilege is needed.
        let result = unsafe {
            device_io_control(
                handle.as_raw_handle(),
                0x000900A4,
                data.as_ptr().cast(),
                data.len() as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        assert_ne!(result, 0, "{}", std::io::Error::last_os_error());
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn recursive_watch_coverage_preserves_raw_directory_aliases() {
        let guard = stdx::test_temp::tempdir().unwrap();
        let base = guard.path().canonicalize().unwrap();
        let physical_root = base.join("cf");
        let external = base.join("external");
        fs::create_dir_all(physical_root.join("normal/Ext")).unwrap();
        fs::create_dir_all(physical_root.join("other")).unwrap();
        fs::create_dir(&external).unwrap();
        let raw_root = base.join("root-alias");
        directory_alias(&physical_root, &raw_root);
        let root = AbsPathBuf::assert_utf8(raw_root.clone());
        let mut actor = actor_with_watched_dirs(vec![dirs_for(&root, &["bsl"], &["xml"])]);
        give_a_live_watcher(&mut actor);
        actor.watch(&raw_root);
        actor.watch(&raw_root.join("normal/Ext"));
        assert_eq!(registered_of(&actor).len(), 1, "a root alias still covers its ordinary child");

        let external_alias = raw_root.join("external-alias");
        let internal_alias = raw_root.join("internal-alias");
        directory_alias(&external, &external_alias);
        directory_alias(&physical_root.join("other"), &internal_alias);
        for alias in [&external_alias, &internal_alias] {
            assert_eq!(
                actor.classify_event_path(&AbsPathBuf::assert_utf8(alias.clone())),
                EventPathAction::WatchDir
            );
            actor.watch(alias);
        }
        let expected_paths =
            [external_alias.join("External.bsl"), internal_alias.join("Internal.bsl")];
        let expected = [raw_root, external_alias, internal_alias]
            .into_iter()
            .map(|path| (path, RecursiveMode::Recursive))
            .collect::<FxHashMap<_, _>>();
        assert_eq!(registered_of(&actor), expected, "each alias needs its own raw watch path");

        fs::write(external.join("External.bsl"), b"external").unwrap();
        fs::write(physical_root.join("other/Internal.bsl"), b"internal").unwrap();
        let (_, receiver) = actor.watcher.as_ref().unwrap();
        let deadline = Instant::now() + HANG_WATCHDOG;
        let mut delivered = FxHashSet::default();
        while Instant::now() < deadline
            && !expected_paths.iter().all(|path| delivered.contains(path))
        {
            if let Ok(Ok(event)) = receiver.recv_timeout(Duration::from_millis(50)) {
                delivered.extend(event.paths);
            }
        }
        assert!(
            expected_paths.iter().all(|path| delivered.contains(path)),
            "explicit directory watches must deliver each alias spelling: {delivered:?}"
        );
    }

    /// Only what the removed directory took with it: a sibling whose name merely shares
    /// a prefix keeps its registration, and so does everything above.
    #[test]
    fn a_removed_subtree_releases_the_records_beneath_it() {
        let mut registered = std::collections::BTreeMap::new();
        for path in ["/root", "/root/gone", "/root/gone/deep", "/root/gone-not"] {
            registered.insert(PathBuf::from(path), RecursiveMode::Recursive);
        }

        forget_registrations_beneath(&mut registered, Path::new("/root/gone"));

        let mut left: Vec<_> =
            registered.keys().map(|p| p.to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, vec!["/root".to_string(), "/root/gone-not".to_string()]);
    }

    fn give_a_live_watcher(actor: &mut NotifyActor) {
        let (watcher_sender, watcher_receiver) = unbounded();
        let watcher = RecommendedWatcher::new(
            move |event| {
                _ = watcher_sender.send(event);
            },
            watcher_config(),
        )
        .expect("watcher");
        let state = WatchState::new(watcher);
        actor.watcher = Some((RefCell::new(state), watcher_receiver));
    }

    fn registered_of(actor: &NotifyActor) -> FxHashMap<PathBuf, RecursiveMode> {
        let (state, _) = actor.watcher.as_ref().expect("watcher");
        state.borrow().registered.iter().map(|(k, &v)| (k.clone(), v)).collect()
    }

    /// A registration is released when its directory is gone, and only then. The
    /// directory at stake is the uncovered parent of an exactly-listed file: no watched
    /// root names it, so its removal classifies as `Ignore` and a rule keyed on the
    /// classification would never reach it — leaving a directory recreated under the
    /// same name looking already watched.
    #[test]
    fn a_registration_is_released_once_its_directory_is_gone() {
        let dir = stdx::test_temp::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical root");
        let live = root.join("live");
        std::fs::create_dir(&live).expect("create dir");
        let gone = root.join("gone");

        let mut actor = actor_with_watched_dirs(Vec::new());
        actor.watched_only_file_entries.insert(AbsPathBuf::assert_utf8(gone.join("manifest.json")));
        give_a_live_watcher(&mut actor);
        {
            let (state, _) = actor.watcher.as_ref().expect("watcher");
            let mut state = state.borrow_mut();
            state.registered.insert(live.clone(), RecursiveMode::NonRecursive);
            state.registered.insert(gone.clone(), RecursiveMode::NonRecursive);
        }

        assert_eq!(
            actor.classify_event_path(&AbsPathBuf::assert_utf8(gone.clone())),
            EventPathAction::Ignore,
            "the case only matters because the classification says nothing about it",
        );

        actor.release_watch_if_gone(&AbsPathBuf::assert_utf8(gone.clone()));
        actor.release_watch_if_gone(&AbsPathBuf::assert_utf8(live.clone()));

        let registered = registered_of(&actor);
        assert!(!registered.contains_key(&gone), "a directory that is gone must release its watch");
        assert!(registered.contains_key(&live), "a directory that is there must keep its watch");
    }

    /// Every watch this actor places has one of two shapes, and what the sweep lets go
    /// is whatever matches neither — a root the new configuration stopped asking for.
    #[test]
    fn only_what_the_configuration_still_asks_for_stays_requested() {
        let (_guard, root) = fixture_mixed(0, 0, 0);
        let raw: &std::path::Path = root.as_ref();
        let baseline = raw.join("baseline");
        let dropped = raw.parent().expect("parent").join("extension");

        let mut actor = actor_with_watched_dirs(vec![dirs_for(&root, &["bsl"], &[])]);
        actor
            .watched_only_file_entries
            .insert(AbsPathBuf::assert_utf8(baseline.join("manifest.json")));

        assert!(actor.registration_is_requested(raw), "a watched root asks for itself");
        assert!(
            actor.registration_is_requested(&raw.join("sub")),
            "a directory under a watched root is covered by it",
        );
        assert!(
            actor.registration_is_requested(&baseline),
            "the directory holding an exactly-listed file is asked for",
        );
        assert!(
            !actor.registration_is_requested(&dropped),
            "a root this configuration no longer names is asked for by nothing",
        );
    }

    /// A rendezvous loader channel: every message the actor sends waits to be taken
    /// here. That is what makes the moment of the writes below exact — while this
    /// side holds off, the actor is parked in a send and cannot have moved on.
    fn spawn_watching(root: &Path, version: u32) -> (NotifyHandle, Receiver<loader::Message>) {
        let (tx, rx) = bounded::<loader::Message>(0);
        let mut handle = NotifyHandle::spawn(tx);
        handle.set_config(watching_config(root, version));
        (handle, rx)
    }

    fn watching_config(root: &Path, version: u32) -> loader::Config {
        loader::Config {
            version,
            load: vec![loader::Entry::Directories(loader::Directories {
                extensions: vec!["txt".to_string()],
                include: vec![AbsPathBuf::assert_utf8(root.to_path_buf())],
                exclude: vec![],
                hard_exclude: Default::default(),
                rules: Vec::new(),
            })],
            watch: vec![0],
        }
    }

    fn received(
        rx: &Receiver<loader::Message>,
        mut wanted: impl FnMut(&loader::Message) -> bool,
    ) -> bool {
        let deadline = Instant::now() + HANG_WATCHDOG;
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            match rx.recv_timeout(remaining) {
                Ok(msg) => {
                    if wanted(&msg) {
                        return true;
                    }
                }
                Err(_) => return false,
            }
        }
        false
    }

    fn carries(
        files: &[(AbsPathBuf, Option<Vec<u8>>)],
        path: &AbsPathBuf,
        contents: &[u8],
    ) -> bool {
        files.iter().any(|(p, c)| p == path && c.as_deref() == Some(contents))
    }

    /// A write that lands after its file has been read but before loading is announced
    /// finished must still reach the consumer. Nothing re-reads the tree afterwards, so
    /// a change made while no watch stands is not late — it is lost for good.
    #[test]
    fn a_write_during_the_scan_is_still_delivered() {
        let dir = stdx::test_temp::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical root");
        let file = root.join("a.txt");
        std::fs::write(&file, b"before").expect("write fixture");
        let watched = AbsPathBuf::assert_utf8(file.clone());

        let (_handle, rx) = spawn_watching(&root, 1);

        // Waiting for the file's own contents proves the scan has read it: from here
        // on only a watch can carry the next version.
        assert!(
            received(&rx, |msg| {
                matches!(msg, loader::Message::Loaded { files } if carries(files, &watched, b"before"))
            }),
            "the scan never delivered the fixture",
        );
        std::fs::write(&file, b"after").expect("rewrite fixture");

        assert!(
            received(&rx, |msg| {
                matches!(msg, loader::Message::Changed { files } if carries(files, &watched, b"after"))
            }),
            "a write made before loading was announced finished never arrived",
        );
    }

    /// An edit of the project configuration brings another configuration here. The
    /// watch placed by the previous one must survive it: a write during the rescan
    /// reaches the consumer only through a registration that was never taken down.
    #[test]
    fn a_reconfiguration_does_not_take_the_watch_down() {
        let dir = stdx::test_temp::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical root");
        let file = root.join("a.txt");
        std::fs::write(&file, b"before").expect("write fixture");
        let watched = AbsPathBuf::assert_utf8(file.clone());

        let (mut handle, rx) = spawn_watching(&root, 1);
        assert!(
            received(&rx, |msg| {
                matches!(msg, loader::Message::Progress { n_done: LoadingProgress::Finished, .. })
            }),
            "the first configuration never finished loading",
        );

        handle.set_config(watching_config(&root, 2));
        assert!(
            received(&rx, |msg| {
                matches!(
                    msg,
                    loader::Message::Progress {
                        n_done: LoadingProgress::Scanning,
                        config_version: 2,
                        ..
                    }
                )
            }),
            "the second configuration never started",
        );
        std::fs::write(&file, b"after").expect("rewrite fixture");

        assert!(
            received(&rx, |msg| {
                matches!(msg, loader::Message::Changed { files } if carries(files, &watched, b"after"))
            }),
            "a write during a reconfiguration never arrived",
        );
    }

    /// Everything the loader sends up to and including the `Changed` that carries `marker`.
    ///
    /// The marker is a message the actor produces whatever the step under test did: an
    /// `invalidate` queued behind it, which the actor answers once everything queued
    /// before it has been handled, or a write to a watched file made after the write
    /// under test, which the kernel reports in the order the writes happened. Either
    /// way everything the step was going to send has been sent by the time the marker
    /// comes back, so the stream is complete without a wait for an absence.
    fn messages_until_marker(
        rx: &Receiver<loader::Message>,
        marker: &AbsPathBuf,
    ) -> Vec<loader::Message> {
        let mut seen = Vec::new();
        loop {
            let msg = rx.recv().expect("the loader stopped before the marker came back");
            let is_marker = matches!(
                &msg,
                loader::Message::Changed { files } if files.iter().any(|(path, _)| path == marker)
            );
            seen.push(msg);
            if is_marker {
                return seen;
            }
        }
    }

    /// Everything the real actor loop sends for the calls `queue` makes on a handle,
    /// run to its end on this thread. The handle's inbox is closed once `queue` has
    /// returned, so the loop leaves by itself after the last queued message: nothing runs
    /// in the background, and the output is complete when this returns.
    fn sent_for(queue: impl FnOnce(&mut NotifyHandle)) -> Vec<loader::Message> {
        let (sender, inbox) = unbounded::<Message>();
        let idle = stdx::thread::Builder::new(stdx::thread::ThreadIntent::Worker, "test-queue")
            .spawn(|| {})
            .expect("spawn test worker");
        // The handle latches its own flag when dropped, and the actor must not see that.
        let mut handle =
            NotifyHandle { sender, shutdown: Arc::new(AtomicBool::new(false)), _thread: idle };
        queue(&mut handle);
        drop(handle);

        let (tx, rx) = unbounded::<loader::Message>();
        NotifyActor::new(tx, Arc::new(AtomicBool::new(false))).run(inbox);
        rx.try_iter().collect()
    }

    fn write_files(root: &Path, relatives: &[&str]) {
        for relative in relatives {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("create dir");
            std::fs::write(&path, b"before").expect("write fixture");
        }
    }

    /// The `src` directory scanned and observed, next to a watch-only list holding
    /// `old`, also observed.
    fn src_and_baseline_config(root: &Path, old: &AbsPathBuf, version: u32) -> loader::Config {
        loader::Config {
            version,
            load: vec![
                loader::Entry::Directories(loader::Directories {
                    extensions: vec!["txt".to_string()],
                    include: vec![AbsPathBuf::assert_utf8(root.join("src"))],
                    exclude: vec![],
                    hard_exclude: Default::default(),
                    rules: Vec::new(),
                }),
                loader::Entry::WatchOnlyFiles(vec![old.clone()]),
            ],
            watch: vec![0, 1],
        }
    }

    fn scanning(version: u32) -> impl Fn(&loader::Message) -> bool {
        move |msg| {
            matches!(
                msg,
                loader::Message::Progress {
                    n_done: LoadingProgress::Scanning,
                    config_version,
                    ..
                } if *config_version == version
            )
        }
    }

    /// A watch-only update queued right behind a configuration: it must not scan again,
    /// must announce exactly the names it added, and must be applied after the
    /// configuration sent before it instead of being wiped by it. Both calls are queued
    /// before the loop starts, so the update is waiting while the configuration's pass
    /// runs, which is the window a loop that took the next message early would use.
    #[test]
    fn a_watch_only_update_arms_new_names_without_a_scan() {
        let dir = stdx::test_temp::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical root");
        write_files(&root, &["src/a.txt", "baseline/old.json", "fresh/new.json"]);
        let old = AbsPathBuf::assert_utf8(root.join("baseline/old.json"));
        let new = AbsPathBuf::assert_utf8(root.join("fresh/new.json"));

        let sent = sent_for(|handle| {
            handle.set_config(src_and_baseline_config(&root, &old, 1));
            handle.set_watch_only_files(vec![new.clone()]);
        });
        let finished = sent
            .iter()
            .position(|msg| {
                matches!(
                    msg,
                    loader::Message::Progress {
                        n_done: LoadingProgress::Finished,
                        config_version: 1,
                        ..
                    }
                )
            })
            .expect("the configuration never finished loading");
        // Everything after the end of the configuration's pass is what the update sent.
        let update = &sent[finished + 1..];
        assert!(
            update.iter().all(|msg| !matches!(
                msg,
                loader::Message::Progress { .. } | loader::Message::Loaded { .. }
            )),
            "the update scanned or loaded: {update:?}"
        );
        let announced: Vec<&Vec<AbsPathBuf>> = update
            .iter()
            .filter_map(|msg| match msg {
                loader::Message::WatchOnly { files } => Some(files),
                _ => None,
            })
            .collect();
        assert_eq!(
            announced,
            vec![&vec![new.clone()]],
            "the update must announce its one new name, once, after the configuration ended"
        );

        // Positive control: the same window does show a scan when a scan is requested.
        let control = sent_for(|handle| {
            handle.set_config(src_and_baseline_config(&root, &old, 1));
            handle.set_watch_only_files(vec![new.clone()]);
            handle.set_config(src_and_baseline_config(&root, &old, 2));
        });
        assert!(
            control.iter().any(scanning(2)),
            "positive control: a configuration queued behind the update showed no scan: {control:?}"
        );
    }

    /// A write to the name a watch-only update added reaches the consumer through the
    /// registration the update placed: the name's directory is one nothing else watches.
    ///
    /// Optional, because the write is reported by the kernel's watcher on a thread of its
    /// own and nothing here can tell a watcher that is not reporting from a slow one, so
    /// the last wait is for good when the watcher is down. What the update registers is
    /// pinned without that wait by `a_watch_only_update_reclassifies_and_keeps_registrations`.
    #[test]
    #[ignore = "необязательный тест: ждёт событие наблюдателя ядра блокирующим recv без срока, при неработающем наблюдателе зависает; запуск: cargo test -p vfs-notify --lib -- --ignored --exact tests::a_write_to_a_name_added_by_a_watch_only_update_is_delivered"]
    fn a_write_to_a_name_added_by_a_watch_only_update_is_delivered() {
        let dir = stdx::test_temp::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical root");
        write_files(
            &root,
            &[
                "src/a.txt",
                "src/applied.txt",
                "src/tick.txt",
                "baseline/old.json",
                "fresh/new.json",
            ],
        );
        let applied = AbsPathBuf::assert_utf8(root.join("src/applied.txt"));
        let tick = AbsPathBuf::assert_utf8(root.join("src/tick.txt"));
        let old = AbsPathBuf::assert_utf8(root.join("baseline/old.json"));
        let new = AbsPathBuf::assert_utf8(root.join("fresh/new.json"));

        let (tx, rx) = unbounded::<loader::Message>();
        let mut handle = NotifyHandle::spawn(tx);
        handle.set_config(src_and_baseline_config(&root, &old, 1));
        handle.set_watch_only_files(vec![new.clone()]);
        handle.invalidate(applied.clone());
        // The queue is single: when the marker comes back the update has been applied.
        messages_until_marker(&rx, &applied);

        // `tick` sits in a directory the configuration watches, so its event comes whatever
        // the update did, and it comes after the one for `new`: the watcher keeps the order
        // of the writes.
        std::fs::write(&new, b"after").expect("rewrite fixture");
        std::fs::write(&tick, b"after").expect("rewrite sentinel");
        let delivered = messages_until_marker(&rx, &tick);
        assert!(
            delivered.iter().any(
                |msg| matches!(msg, loader::Message::WatchOnly { files } if files.contains(&new))
            ),
            "a write to the name the update added was never reported: {delivered:?}"
        );
    }

    /// The watch-only update replaces the exact list, so a name it drops stops being a
    /// baseline file at once, and registers every name it lists, so one that lost its
    /// directory's registration gets it back. It never releases a registration: the
    /// directory of a name that left the list keeps its watch.
    #[test]
    fn a_watch_only_update_reclassifies_and_keeps_registrations() {
        let dir = stdx::test_temp::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical root");
        let (tx, rx) = unbounded::<loader::Message>();
        let mut actor = NotifyActor::new(tx, Arc::new(AtomicBool::new(false)));
        give_a_live_watcher(&mut actor);

        let file_in = |directory: &str, name: &str| {
            std::fs::create_dir_all(root.join(directory)).expect("create dir");
            std::fs::write(root.join(directory).join(name), b"before").expect("write fixture");
            AbsPathBuf::assert_utf8(root.join(directory).join(name))
        };
        let old = file_in("a", "old.json");
        let new = file_in("b", "new.json");
        let kept = file_in("c", "kept.json");
        let (a_dir, b_dir, c_dir) = (root.join("a"), root.join("b"), root.join("c"));

        actor.watched_only_file_entries.insert(old.clone());
        actor.watched_only_file_entries.insert(kept.clone());
        actor.watch(old.as_ref());
        actor.watch(kept.as_ref());
        // The registration on the kept name's directory is forgotten, as it is when the
        // directory disappears, and the directory then comes back.
        std::fs::remove_dir_all(&c_dir).expect("remove dir");
        actor.release_watch_if_gone(&AbsPathBuf::assert_utf8(c_dir.clone()));
        std::fs::create_dir(&c_dir).expect("recreate dir");
        std::fs::write(&kept, b"before").expect("recreate fixture");
        let before = registered_of(&actor);
        assert!(
            before.contains_key(&a_dir) && !before.contains_key(&c_dir),
            "set-up: the old name's directory must be registered and the kept name's not: \
             {before:?}"
        );
        assert!(rx.try_iter().next().is_none(), "set-up must announce nothing");
        assert_eq!(
            actor.classify_event_path(&old),
            EventPathAction::WatchOnly,
            "positive control: before the update the old name is a baseline file"
        );

        actor.set_watch_only_files(vec![new.clone(), kept.clone()]);

        assert_eq!(
            actor.classify_event_path(&old),
            EventPathAction::Ignore,
            "a name the update dropped is still taken for a baseline file"
        );
        assert_eq!(
            actor.classify_event_path(&new),
            EventPathAction::WatchOnly,
            "a name the update added is not taken for a baseline file"
        );
        assert_eq!(
            actor.classify_event_path(&kept),
            EventPathAction::WatchOnly,
            "a name the update kept is no longer taken for a baseline file"
        );
        let registered = registered_of(&actor);
        for (what, directory) in [
            ("the dropped name's directory lost its registration", &a_dir),
            ("the added name's directory was not registered", &b_dir),
            ("the kept name's directory was not registered again", &c_dir),
        ] {
            assert_eq!(
                registered.get(directory),
                Some(&RecursiveMode::NonRecursive),
                "{what}: {registered:?}"
            );
        }
        let announced: Vec<loader::Message> = rx.try_iter().collect();
        assert!(
            matches!(
                announced.as_slice(),
                [loader::Message::WatchOnly { files }] if files == &vec![new.clone()]
            ),
            "the update must announce exactly the added name in one message: {announced:?}"
        );

        actor.set_watch_only_files(vec![new.clone(), kept.clone()]);
        let repeated: Vec<loader::Message> = rx.try_iter().collect();
        assert!(repeated.is_empty(), "a list nothing was added to announced names: {repeated:?}");
    }

    #[test]
    fn handle_drop_latches_shutdown() {
        let shutdown = Arc::new(AtomicBool::new(false));
        let (sender, _receiver) = unbounded::<Message>();
        let thread = stdx::thread::Builder::new(stdx::thread::ThreadIntent::Worker, "test-drop")
            .spawn(|| {})
            .expect("spawn test worker");

        let handle = NotifyHandle { sender, shutdown: Arc::clone(&shutdown), _thread: thread };

        assert!(!shutdown.load(Ordering::Relaxed), "flag is false before drop");
        drop(handle);
        assert!(shutdown.load(Ordering::Relaxed), "Drop must latch shutdown");
    }

    fn gated_dir() -> tempfile::TempDir {
        let dir = stdx::test_temp::tempdir().expect("tempdir");
        read_gate::register_gate(read_gate::PauseGate::with_ttl(dir.path(), Duration::ZERO));
        dir
    }

    fn abs(path: &Path) -> AbsPathBuf {
        AbsPathBuf::assert_utf8(path.to_path_buf())
    }

    /// The cached answer of the gate can be `ttl` old. A pause that began inside it is caught by
    /// the re-check after the open, and the read is deferred with nothing held.
    #[test]
    fn a_pause_inside_the_ttl_defers_the_read_after_its_open_and_a_blocking_read_waits() {
        let dir = stdx::test_temp::tempdir().expect("tempdir");
        read_gate::register_gate(read_gate::PauseGate::with_ttl(
            dir.path(),
            Duration::from_secs(3600),
        ));
        let file = dir.path().join("Form.xml");
        std::fs::write(&file, "x").unwrap();
        let path = abs(&file);
        assert!(matches!(read_or_defer(&path), Gated::Done(Some(_))), "control: no pause");

        // Written behind the gate's cache, the way a build step writes it.
        let signal = read_gate::signal_path(dir.path());
        std::fs::create_dir_all(signal.parent().unwrap()).unwrap();
        std::fs::write(&signal, "").unwrap();
        assert!(matches!(read_or_defer(&path), Gated::Deferred), "caught after the open");

        let reader = std::thread::spawn({
            let path = path.clone();
            move || read_blocking(&path, &|| false)
        });
        std::thread::sleep(Duration::from_millis(400));
        assert!(
            !reader.is_finished(),
            "a reader that cannot defer waits instead of holding the file"
        );
        read_gate::resume(dir.path()).unwrap();
        assert_eq!(reader.join().unwrap().as_deref(), Some(&b"x"[..]));
        read_gate::unregister(dir.path());
    }

    #[test]
    fn a_paused_read_never_reaches_the_file_system() {
        let dir = gated_dir();
        let file = abs(&dir.path().join("a.txt"));
        std::fs::write(&file, b"x").unwrap();
        let reached = std::cell::Cell::new(0);
        let probe = |_: &AbsPath| reached.set(reached.get() + 1);

        // Control: no signal file, the reader runs.
        assert!(matches!(read_through_gate(&file, probe), Gated::Done(())));
        assert_eq!(reached.get(), 1);

        read_gate::pause(dir.path(), Duration::from_secs(60)).unwrap();
        assert!(matches!(read_through_gate(&file, probe), Gated::Deferred));
        assert_eq!(reached.get(), 1, "the reader was not called while paused");

        read_gate::resume(dir.path()).unwrap();
        assert!(matches!(read_through_gate(&file, probe), Gated::Done(())));
        assert_eq!(reached.get(), 2);
        read_gate::unregister(dir.path());
    }

    #[test]
    fn a_pause_whose_deadline_passed_does_not_stop_a_read() {
        let dir = gated_dir();
        let file = abs(&dir.path().join("a.txt"));
        let signal = read_gate::signal_path(dir.path());
        std::fs::create_dir_all(signal.parent().unwrap()).unwrap();
        std::fs::write(&signal, "1").unwrap();
        assert!(matches!(read_through_gate(&file, |_| ()), Gated::Done(())));
        read_gate::unregister(dir.path());
    }

    #[test]
    fn an_empty_signal_file_is_a_lease_that_runs_out() {
        let dir = gated_dir();
        let file = abs(&dir.path().join("a.txt"));
        let signal = read_gate::signal_path(dir.path());
        std::fs::create_dir_all(signal.parent().unwrap()).unwrap();
        std::fs::write(&signal, "").unwrap();
        assert!(matches!(read_through_gate(&file, |_| ()), Gated::Deferred), "fresh lease");
        let old = std::time::SystemTime::now() - Duration::from_secs(300);
        std::fs::File::options().write(true).open(&signal).unwrap().set_modified(old).unwrap();
        assert!(matches!(read_through_gate(&file, |_| ()), Gated::Done(())), "lease run out");
        read_gate::unregister(dir.path());
    }

    #[test]
    fn a_deferred_subtree_removal_survives_replacement_by_a_new_directory() {
        let dir = gated_dir();
        let root = abs(dir.path());
        let subtree = root.join("D");
        std::fs::create_dir_all(&subtree).unwrap();
        std::fs::write(subtree.join("Old.bsl"), b"old").unwrap();
        let (sender, receiver) = unbounded();
        let mut actor = NotifyActor::new(sender, Arc::new(AtomicBool::new(false)));
        actor.watched_dir_entries.push(loader::Directories {
            extensions: vec!["bsl".to_string()],
            include: vec![root.clone()],
            exclude: vec![],
            hard_exclude: Default::default(),
            rules: Vec::new(),
        });

        read_gate::pause(dir.path(), Duration::from_secs(60)).unwrap();
        std::fs::remove_dir_all(&subtree).unwrap();
        actor.process_event_paths(vec![subtree.as_path().into()], false);
        std::fs::create_dir_all(&subtree).unwrap();
        std::fs::write(subtree.join("New.bsl"), b"new").unwrap();
        actor.process_event_paths(vec![subtree.as_path().into()], true);
        assert!(receiver.try_recv().is_err(), "both events are deferred");

        read_gate::resume(dir.path()).unwrap();
        actor.flush_deferred();
        let mut removed = Vec::new();
        let mut loaded = Vec::new();
        while let Ok(message) = receiver.try_recv() {
            match message {
                loader::Message::RemovedRecursive { paths } => removed.extend(paths),
                loader::Message::Changed { files } => {
                    loaded.extend(files);
                }
                other => panic!("unexpected message {other:?}"),
            }
        }
        assert_eq!(removed, vec![subtree.clone()]);
        assert!(
            loaded.iter().any(|(path, bytes)| path == &subtree.join("New.bsl")
                && bytes.as_deref() == Some(&b"new"[..])),
            "{loaded:?}"
        );
        read_gate::unregister(dir.path());
    }

    #[test]
    fn deferred_event_paths_are_read_once_the_pause_ends_and_not_before() {
        let dir = gated_dir();
        let root = abs(dir.path());
        let file = root.join("a.txt");
        std::fs::write(&file, b"payload").unwrap();
        let (sender, receiver) = unbounded();
        let mut actor = NotifyActor::new(sender, Arc::new(AtomicBool::new(false)));
        actor.watched_dir_entries.push(loader::Directories {
            extensions: vec!["txt".to_string()],
            include: vec![root.clone()],
            exclude: vec![],
            hard_exclude: Default::default(),
            rules: Vec::new(),
        });

        read_gate::pause(dir.path(), Duration::from_secs(60)).unwrap();
        actor.process_event_paths(vec![file.clone().into()], false);
        assert!(receiver.try_recv().is_err(), "nothing is delivered, hence nothing was read");
        assert!(actor.deferred_events.borrow().contains(&file), "the path is recorded");
        actor.flush_deferred();
        assert!(receiver.try_recv().is_err(), "still paused: still nothing");
        assert!(actor.deferred_pending());

        read_gate::resume(dir.path()).unwrap();
        actor.flush_deferred();
        match receiver.try_recv().expect("the deferred path is re-read") {
            loader::Message::Changed { files } => {
                assert_eq!(files.len(), 1);
                assert_eq!(files[0].0, file);
                assert_eq!(files[0].1.as_deref(), Some(&b"payload"[..]));
            }
            other => panic!("unexpected message {other:?}"),
        }
        assert!(!actor.deferred_pending());
        read_gate::unregister(dir.path());
    }

    #[test]
    fn a_deferred_invalidation_is_read_after_the_pause() {
        let dir = gated_dir();
        let file = abs(&dir.path().join("b.bsl"));
        std::fs::write(&file, b"v1").unwrap();
        let (sender, receiver) = unbounded();
        let actor = NotifyActor::new(sender, Arc::new(AtomicBool::new(false)));
        read_gate::pause(dir.path(), Duration::from_secs(60)).unwrap();
        actor.invalidate_path(file.clone());
        assert!(receiver.try_recv().is_err());
        read_gate::resume(dir.path()).unwrap();
        actor.flush_deferred();
        assert!(matches!(
            receiver.try_recv().unwrap(),
            loader::Message::Changed { files } if files[0].1.as_deref() == Some(&b"v1"[..])
        ));
        read_gate::unregister(dir.path());
    }

    #[test]
    fn a_directory_scan_holds_its_files_back_during_a_pause_and_delivers_all_after() {
        let (dir, dirs) = fixture(5, 64);
        read_gate::register_gate(read_gate::PauseGate::with_ttl(dir.path(), Duration::ZERO));
        read_gate::pause(dir.path(), Duration::from_secs(120)).unwrap();
        let scan = std::thread::spawn(move || run(dirs, 1024 * 1024));
        std::thread::sleep(Duration::from_millis(400));
        assert!(!scan.is_finished(), "a paused scan cannot have delivered its files");
        read_gate::resume(dir.path()).unwrap();
        let chunks = scan.join().unwrap();
        assert_eq!(chunks.iter().map(Vec::len).sum::<usize>(), 5, "{chunks:?}");
        read_gate::unregister(dir.path());
    }

    #[test]
    fn control_a_scan_without_a_pause_does_not_wait() {
        let (dir, dirs) = fixture(5, 64);
        read_gate::register_gate(read_gate::PauseGate::with_ttl(dir.path(), Duration::ZERO));
        let chunks = run(dirs, 1024 * 1024);
        assert_eq!(chunks.iter().map(Vec::len).sum::<usize>(), 5);
        read_gate::unregister(dir.path());
    }

    /// The rule that says which reads the gate covers, shared with every other crate that
    /// reads configuration sources: a raw content read in production code is either gated or
    /// carries a `gate-exempt:` reason, and every exemption holds up.
    #[test]
    fn every_content_read_goes_through_the_gate() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let found = stdx::read_gate::unmarked_raw_reads(&src, &[]);
        assert!(
            found.is_empty(),
            "raw content reads that neither use stdx::read_gate nor say `gate-exempt: <why>`:\n{}",
            found.join("\n")
        );
        let defects = stdx::read_gate::exemption_defects(&src, &[]);
        assert!(defects.is_empty(), "exemptions that do not hold up:\n{}", defects.join("\n"));
    }

    #[test]
    fn a_deferred_removal_precedes_the_reappearance_of_its_parent() {
        let dir = gated_dir();
        let root = abs(dir.path());
        let parent = root.join("P");
        let subtree = parent.join("D");
        std::fs::create_dir_all(&subtree).unwrap();
        std::fs::write(subtree.join("Old.bsl"), b"old").unwrap();
        let (sender, receiver) = unbounded();
        let mut actor = NotifyActor::new(sender, Arc::new(AtomicBool::new(false)));
        actor.watched_dir_entries.push(loader::Directories {
            extensions: vec!["bsl".to_string()],
            include: vec![root.clone()],
            exclude: vec![],
            hard_exclude: Default::default(),
            rules: Vec::new(),
        });

        read_gate::pause(dir.path(), Duration::from_secs(60)).unwrap();
        std::fs::remove_dir_all(&subtree).unwrap();
        actor.process_event_paths(vec![subtree.as_path().into()], false);
        std::fs::create_dir_all(&subtree).unwrap();
        std::fs::write(subtree.join("New.bsl"), b"new").unwrap();
        read_gate::resume(dir.path()).unwrap();
        actor.process_event_paths(vec![parent.as_path().into()], true);
        actor.flush_deferred();
        let mut messages = Vec::new();
        while let Ok(message) = receiver.try_recv() {
            messages.push(match message {
                loader::Message::RemovedRecursive { paths } => {
                    format!("removed:{paths:?}")
                }
                loader::Message::Changed { files } => {
                    format!(
                        "changed:{:?}",
                        files.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>()
                    )
                }
                other => panic!("unexpected message {other:?}"),
            });
        }
        let removed_at = messages.iter().position(|m| m.starts_with("removed:"));
        let changed_at = messages.iter().position(|m| m.starts_with("changed:"));
        assert!(removed_at.is_some(), "the deferred removal must be delivered: {messages:?}");
        assert!(changed_at.is_some(), "the new file must be delivered: {messages:?}");
        assert!(removed_at < changed_at, "{messages:?}");
        assert!(
            messages.iter().any(|m| m.contains("New.bsl")),
            "the new file is delivered after the removal: {messages:?}"
        );
        read_gate::unregister(dir.path());
    }

    #[test]
    fn deferred_directory_appearance_delivers_watch_only_after_resume() {
        let dir = gated_dir();
        let dt = dir.path().join("DT-INF");
        std::fs::create_dir(&dt).unwrap();
        let pmf = dt.join("PROJECT.PMF");
        std::fs::write(&pmf, "Base-Project: cf\n").unwrap();
        let (tx, rx) = unbounded();
        let mut actor = NotifyActor::new(tx, Arc::new(AtomicBool::new(false)));
        actor.watched_only_file_entries.insert(abs(&pmf));
        read_gate::pause(dir.path(), Duration::from_secs(60)).unwrap();
        actor.process_event_paths(vec![dt], true);
        assert!(rx.try_recv().is_err(), "paused event must be deferred");
        read_gate::resume(dir.path()).unwrap();
        actor.flush_deferred();
        assert!(
            matches!(rx.try_recv(), Ok(loader::Message::WatchOnly { files }) if files.contains(&abs(&pmf))),
            "resumed deferred directory appearance must deliver WatchOnly for its manifest"
        );
        read_gate::unregister(dir.path());
    }

    #[test]
    fn watch_only_file_with_missing_parent_and_hard_exclude_does_not_watch_unrelated_children() {
        let d = stdx::test_temp::tempdir().unwrap();
        let r = d.path().canonicalize().unwrap();
        std::fs::create_dir_all(r.join("other/unrelated/deep")).unwrap();
        let mut dirs = dirs_for(&abs(&r.join("cf")), &["bsl"], &[]);
        dirs.hard_exclude = ExcludedPaths::new([r.join("other/skip")]);
        let mut actor = actor_with_watched_dirs(vec![dirs]);
        give_a_live_watcher(&mut actor);
        let p = r.join("other/missing/Configuration.xml");
        actor.watched_only_file_entries.insert(abs(&p));
        actor.watch(&p);
        assert!(
            !registered_of(&actor).contains_key(&r.join("other/unrelated")),
            "exact WatchOnly file with missing parent must not descend into unrelated siblings"
        );
        // Transient directories under an arbitrary NonRecursive watch (NOT in watched_only_dirs)
        // must never accumulate in dynamic_watch_only_entries.
        for i in 0..32 {
            let tmp = r.join(format!("other/tmp{i}"));
            std::fs::create_dir(&tmp).unwrap();
            actor.process_event_paths(vec![tmp.clone()], true);
            std::fs::remove_dir(&tmp).unwrap();
            actor.process_event_paths(vec![tmp], false);
        }
        assert!(
            actor.dynamic_watch_only_entries.borrow().is_empty(),
            "unrelated NonRecursive watches must not allocate dynamic PMF entries"
        );
    }

    #[test]
    fn renaming_watch_only_ancestor_directory_delivers_watch_only_for_missing_file() {
        let d = stdx::test_temp::tempdir().unwrap();
        let r = d.path().canonicalize().unwrap();
        let dt = r.join("ext/DT-INF");
        let old = r.join("ext/old");
        let src = r.join("ext/src");
        std::fs::create_dir_all(&dt).unwrap();
        std::fs::create_dir_all(&src).unwrap();
        let pmf = dt.join("PROJECT.PMF");
        std::fs::write(&pmf, "Base-Project: cf\n").unwrap();

        let (tx, rx) = unbounded();
        let mut actor = NotifyActor::new(tx, Arc::new(AtomicBool::new(false)));
        actor.watched_dir_entries.push(dirs_for(&abs(&src), &["bsl"], &["mdo"]));
        actor.watched_only_file_entries.insert(abs(&pmf));
        std::fs::rename(&dt, &old).unwrap();
        actor.process_event_paths(vec![dt, old], true);
        assert!(
            matches!(rx.try_recv(), Ok(loader::Message::WatchOnly { files }) if files.contains(&abs(&pmf))),
            "renaming away an ancestor directory of an exact WatchOnly file must notify WatchOnly"
        );
    }

    #[test]
    fn removing_watch_only_parent_rearms_surviving_ancestor_and_resolves_ci_tails() {
        // 1. Removing DT-INF re-arms non-recursive watch on surviving ancestor `ext`.
        let d = stdx::test_temp::tempdir().unwrap();
        let r = d.path().canonicalize().unwrap();
        let ext = r.join("ext");
        let dt = ext.join("DT-INF");
        std::fs::create_dir_all(&dt).unwrap();
        let pmf = dt.join("PROJECT.PMF");
        std::fs::write(&pmf, "Base-Project: other\n").unwrap();
        let (tx, _rx) = unbounded();
        let mut actor = NotifyActor::new(tx, Arc::new(AtomicBool::new(false)));
        actor.watched_only_dirs.insert(abs(&r));
        actor.watched_only_file_entries.insert(abs(&pmf));
        give_a_live_watcher(&mut actor);
        actor.watch(&r);
        actor.watch(&pmf);
        std::fs::remove_dir_all(&dt).unwrap();
        actor.process_event_paths(vec![dt], false);
        assert_eq!(
            registered_of(&actor).get(&ext),
            Some(&RecursiveMode::NonRecursive),
            "removing DT-INF must re-arm surviving ancestor `ext` so recreating DT-INF is observed"
        );

        // 2. Multi-segment case-variant subtree appearance (`ext/SRC/Configuration/Configuration.mdo`)
        //    matches `ext/src/Configuration/Configuration.mdo` and delivers WatchOnly.
        let src_upper = ext.join("SRC");
        let mdo_upper = src_upper.join("Configuration/Configuration.mdo");
        std::fs::create_dir_all(mdo_upper.parent().unwrap()).unwrap();
        std::fs::write(&mdo_upper, "<m/>").unwrap();
        let (tx2, rx2) = unbounded();
        let mut actor2 = NotifyActor::new(tx2, Arc::new(AtomicBool::new(false)));
        actor2
            .watched_only_file_entries
            .insert(abs(&ext.join("src/Configuration/Configuration.mdo")));
        actor2.watched_only_file_entries.insert(abs(&ext.join("src/Configuration.xml")));
        actor2.process_event_paths(vec![src_upper], true);
        assert!(
            matches!(rx2.try_recv(), Ok(loader::Message::WatchOnly { files }) if files.contains(&abs(&mdo_upper))),
            "multi-segment case-insensitive appearance of SRC/Configuration/Configuration.mdo must emit WatchOnly"
        );

        // 3. Removing and recreating DT-INF inside a dynamically discovered sibling keeps the
        //    dynamic PMF entry alive and re-arms the surviving sibling dir.
        let dyn_dir = stdx::test_temp::tempdir().unwrap();
        let dyn_root = dyn_dir.path().canonicalize().unwrap();
        let fix = dyn_root.join("fix");
        let fix_dt = fix.join("DT-INF");
        let fix_pmf = fix_dt.join("PROJECT.PMF");
        std::fs::create_dir_all(&fix_dt).unwrap();
        std::fs::write(&fix_pmf, "Base-Project: other\n").unwrap();
        let (tx3, rx3) = unbounded();
        let mut actor3 = NotifyActor::new(tx3, Arc::new(AtomicBool::new(false)));
        actor3.watched_only_dirs.insert(abs(&dyn_root));
        give_a_live_watcher(&mut actor3);
        actor3.watch(&dyn_root);
        actor3.process_event_paths(vec![fix.clone()], true);
        while rx3.try_recv().is_ok() {}
        std::fs::remove_dir_all(&fix_dt).unwrap();
        actor3.process_event_paths(vec![fix_dt.clone()], false);
        assert_eq!(registered_of(&actor3).get(&fix), Some(&RecursiveMode::NonRecursive));
        while rx3.try_recv().is_ok() {}
        std::fs::create_dir_all(&fix_dt).unwrap();
        std::fs::write(&fix_pmf, "Base-Project: cf\n").unwrap();
        actor3.process_event_paths(vec![fix_dt], true);
        assert!(
            matches!(rx3.try_recv(), Ok(loader::Message::WatchOnly { files }) if files.contains(&abs(&fix_pmf))),
            "recreating DT-INF in a dynamically discovered sibling must emit WatchOnly for PMF"
        );

        // 4. Removing a directory from watched_dir_entries while keeping an exact WatchOnlyFile
        //    under it downgrades its registration from Recursive to NonRecursive.
        let dg = stdx::test_temp::tempdir().unwrap();
        let src = dg.path().canonicalize().unwrap().join("Fix/src");
        std::fs::create_dir_all(src.join("CommonModules/M")).unwrap();
        let mut a = actor_with_watched_dirs(vec![dirs_for(&abs(&src), &["bsl"], &["mdo"])]);
        give_a_live_watcher(&mut a);
        a.watch(&src);
        assert_eq!(registered_of(&a).get(&src), Some(&RecursiveMode::Recursive));
        a.watched_dir_entries.clear();
        let xml = src.join("Configuration.xml");
        a.watched_only_file_entries.insert(abs(&xml));
        insert_ci_parent_index(&mut a.watched_only_ci_by_parent, &abs(&xml));
        a.release_watches_no_longer_requested();
        a.watch(&xml);
        assert_eq!(
            registered_of(&a).get(&src),
            Some(&RecursiveMode::NonRecursive),
            "deactivated source root retained only for a marker file must downgrade to NonRecursive"
        );

        // 5. Removing dynamically watched directories prunes `dynamic_watch_only_dirs` with no leak.
        let prune_dir = stdx::test_temp::tempdir().unwrap();
        let epf_root = prune_dir.path().canonicalize().unwrap().join("epf");
        std::fs::create_dir(&epf_root).unwrap();
        let mut ap = actor_with_watched_dirs(vec![]);
        ap.watched_only_dirs.insert(abs(&epf_root));
        for i in 0..32 {
            let p = epf_root.join(format!("P{i}"));
            std::fs::create_dir(&p).unwrap();
            ap.process_event_paths(vec![p.clone()], true);
            std::fs::remove_dir(&p).unwrap();
            ap.process_event_paths(vec![p], false);
        }
        assert!(
            ap.dynamic_watch_only_dirs.borrow().is_empty(),
            "removed directories must be pruned from dynamic_watch_only_dirs"
        );

        // 6. Creating empty `epf/` inside a recursive watched source root emits WatchOnly.
        let epf_in_src_dir = stdx::test_temp::tempdir().unwrap();
        let epf_src = epf_in_src_dir.path().canonicalize().unwrap().join("src");
        std::fs::create_dir(&epf_src).unwrap();
        let (tx_epf, rx_epf) = unbounded();
        let mut a_epf = NotifyActor::new(tx_epf, Arc::new(AtomicBool::new(false)));
        a_epf.watched_dir_entries.push(dirs_for(&abs(&epf_src), &["bsl"], &["mdo"]));
        let new_epf = epf_src.join("epf");
        std::fs::create_dir(&new_epf).unwrap();
        a_epf.process_event_paths(vec![new_epf.clone()], true);
        assert!(
            matches!(rx_epf.try_recv(), Ok(loader::Message::WatchOnly { files }) if files.contains(&abs(&new_epf))),
            "creating empty src/epf inside recursive watched root must emit WatchOnly"
        );

        // 6b. Dynamically added external project with a blocking `src/Configuration/Configuration.mdo`
        //     arms watches on `Configuration.mdo` so deleting that marker emits WatchOnly.
        let blk_dir = stdx::test_temp::tempdir().unwrap();
        let blk_epf = blk_dir.path().canonicalize().unwrap().join("epf");
        std::fs::create_dir(&blk_epf).unwrap();
        let (tx_blk, rx_blk) = unbounded();
        let mut a_blk = NotifyActor::new(tx_blk, Arc::new(AtomicBool::new(false)));
        a_blk.watched_only_dirs.insert(abs(&blk_epf));
        let moved_e = blk_epf.join("E");
        let cfg_mdo = moved_e.join("src/Configuration/Configuration.mdo");
        std::fs::create_dir_all(cfg_mdo.parent().unwrap()).unwrap();
        std::fs::write(&cfg_mdo, "<mdclass:Configuration/>").unwrap();
        let obj_dir = moved_e.join("src/ExternalReports/T");
        std::fs::create_dir_all(&obj_dir).unwrap();
        std::fs::write(obj_dir.join("T.mdo"), "<mdclass:ExternalReport/>").unwrap();
        a_blk.process_event_paths(vec![moved_e], true);
        while rx_blk.try_recv().is_ok() {}
        std::fs::remove_file(&cfg_mdo).unwrap();
        a_blk.process_event_paths(vec![cfg_mdo.clone()], false);
        assert!(
            matches!(rx_blk.try_recv(), Ok(loader::Message::WatchOnly { files }) if files.contains(&abs(&cfg_mdo))),
            "deleting blocking Configuration.mdo inside newly moved external project must emit WatchOnly"
        );

        // 7. Removing EDT external object subdirectories under `ExternalReports` prunes
        //    `dynamic_watch_only_entries` without leaking `.mdo` entries.
        let er_dir = stdx::test_temp::tempdir().unwrap();
        let er_root = er_dir.path().canonicalize().unwrap().join("src/ExternalReports");
        std::fs::create_dir_all(&er_root).unwrap();
        let mut a_er = actor_with_watched_dirs(vec![]);
        a_er.watched_only_dirs.insert(abs(&er_root));
        for i in 0..32 {
            let t = er_root.join(format!("T{i}"));
            std::fs::create_dir(&t).unwrap();
            std::fs::write(t.join(format!("T{i}.mdo")), "<m/>").unwrap();
            a_er.process_event_paths(vec![t.clone()], true);
            std::fs::remove_dir_all(&t).unwrap();
            a_er.process_event_paths(vec![t], false);
        }
        assert!(
            a_er.dynamic_watch_only_entries.borrow().is_empty(),
            "removing EDT external object dirs must prune dynamic_watch_only_entries"
        );

        // 8. Creating an excluded priority external container (`src/epf` in `hard_exclude`)
        //    still emits WatchOnly so shadowing of fallback `epf/` triggers a live reload.
        let ex_epf_dir = stdx::test_temp::tempdir().unwrap();
        let ex_ws = ex_epf_dir.path().canonicalize().unwrap();
        let ex_src = ex_ws.join("src");
        std::fs::create_dir(&ex_src).unwrap();
        let ex_epf = ex_src.join("epf");
        let (tx_ex_epf, rx_ex_epf) = unbounded();
        let mut a_ex_epf = NotifyActor::new(tx_ex_epf, Arc::new(AtomicBool::new(false)));
        let mut cf_dirs = dirs_for(&abs(&ex_ws.join("cf")), &["bsl"], &["xml"]);
        cf_dirs.hard_exclude = stdx::path_exclusion::ExcludedPaths::new([ex_epf.clone()]);
        a_ex_epf.watched_dir_entries.push(cf_dirs);
        a_ex_epf.watched_only_dirs.insert(abs(&ex_src));
        std::fs::create_dir(&ex_epf).unwrap();
        a_ex_epf.process_event_paths(vec![ex_epf.clone()], true);
        assert!(
            matches!(rx_ex_epf.try_recv(), Ok(loader::Message::WatchOnly { files }) if files.contains(&abs(&ex_epf))),
            "creating excluded priority src/epf must still emit WatchOnly"
        );

        // 9. Moving a ready Designer external export (`epf/P/Tool.xml` + `Tool/Ext/...`) into
        //    a watched `epf/` container emits WatchOnly for `Tool.xml`, symmetrically to EDT.
        let des_epf_dir = stdx::test_temp::tempdir().unwrap();
        let des_epf = des_epf_dir.path().canonicalize().unwrap().join("epf");
        std::fs::create_dir(&des_epf).unwrap();
        let (tx_des, rx_des) = unbounded();
        let mut a_des = NotifyActor::new(tx_des, Arc::new(AtomicBool::new(false)));
        a_des.watched_only_dirs.insert(abs(&des_epf));
        let des_p = des_epf.join("P");
        std::fs::create_dir_all(des_p.join("Tool/Ext")).unwrap();
        let des_xml = des_p.join("Tool.xml");
        std::fs::write(
            &des_xml,
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses"><ExternalDataProcessor uuid="00000000-0000-0000-0000-000000000001"><Properties><Name>Tool</Name></Properties></ExternalDataProcessor></MetaDataObject>"#,
        )
        .unwrap();
        a_des.process_event_paths(vec![des_p], true);
        assert!(
            matches!(rx_des.try_recv(), Ok(loader::Message::WatchOnly { files }) if files.contains(&abs(&des_xml))),
            "moving a ready Designer external into epf/ must emit WatchOnly for Tool.xml"
        );

        // 10. Valid 1C object name `build` inside a watched EDT external collection must still
        //     be armed and emit WatchOnly for `build.mdo`.
        let build_dir = stdx::test_temp::tempdir().unwrap();
        let build_col = build_dir.path().canonicalize().unwrap().join("src/ExternalDataProcessors");
        std::fs::create_dir_all(&build_col).unwrap();
        let (tx_b, rx_b) = unbounded();
        let mut a_b = NotifyActor::new(tx_b, Arc::new(AtomicBool::new(false)));
        a_b.watched_only_dirs.insert(abs(&build_col));
        let build_obj = build_col.join("build");
        std::fs::create_dir(&build_obj).unwrap();
        let build_mdo = build_obj.join("build.mdo");
        std::fs::write(&build_mdo, "<m/>").unwrap();
        a_b.process_event_paths(vec![build_obj], true);
        assert!(
            matches!(rx_b.try_recv(), Ok(loader::Message::WatchOnly { files }) if files.contains(&abs(&build_mdo))),
            "valid 1C external object named `build` must emit WatchOnly for build.mdo"
        );

        // 11. Uppercase `EPF/` container matches case-insensitively on case-insensitive filesystems.
        let up_dir = stdx::test_temp::tempdir().unwrap();
        let up_ws = up_dir.path().canonicalize().unwrap();
        let (tx_u, rx_u) = unbounded();
        let mut a_u = NotifyActor::new(tx_u, Arc::new(AtomicBool::new(false)));
        a_u.watched_only_dirs.insert(abs(&up_ws));
        let up_epf = up_ws.join("EPF");
        std::fs::create_dir_all(up_epf.join("P/Tool/Ext")).unwrap();
        let up_xml = up_epf.join("P/Tool.xml");
        std::fs::write(&up_xml, "<MetaDataObject/>").unwrap();
        a_u.process_event_paths(vec![up_epf.clone()], true);
        assert!(
            matches!(rx_u.try_recv(), Ok(loader::Message::WatchOnly { files }) if files.contains(&abs(&up_epf)) && files.contains(&abs(&up_xml))),
            "uppercase EPF/ container must emit WatchOnly for EPF and P/Tool.xml"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_atomically_replaced_symlink_alias_keeps_delivering_events() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = root.join("ws");
        let ext = root.join("ext");
        std::fs::create_dir(&ws).unwrap();
        std::fs::create_dir(&ext).unwrap();
        let link = ws.join("ext");
        std::os::unix::fs::symlink(&ext, &link).unwrap();

        let (tx, rx) = unbounded();
        let mut handle = NotifyHandle::spawn(tx);
        let marker = abs(&ws.join("bsl-analyzer.toml"));
        std::fs::write(&marker, "").unwrap();
        let link_abs = abs(&link);
        handle.set_config(loader::Config {
            load: vec![
                loader::Entry::Directories(dirs_for(&link_abs, &["bsl"], &[])),
                loader::Entry::Files(vec![marker.clone()]),
            ],
            watch: vec![0, 1],
            version: 1,
        });

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut finished = false;
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(loader::Message::Progress {
                    n_done: LoadingProgress::Finished,
                    config_version: 1,
                    ..
                }) => {
                    finished = true;
                    break;
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(finished, "expected initial load to finish");
        while rx.try_recv().is_ok() {}

        let tmp = root.join("ext.new");
        std::os::unix::fs::symlink(&ext, &tmp).unwrap();
        std::fs::rename(&tmp, &link).unwrap();
        // `marker` sits in `ws`, so inotify delivers its write after the `MOVED_TO` on `link`.
        std::fs::write(&marker, "after-rename").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut saw_marker = false;
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(loader::Message::Changed { files })
                    if files.iter().any(|(p, _)| p == &marker) =>
                {
                    saw_marker = true;
                    break;
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(saw_marker, "expected marker event after symlink rename");

        let probe = ext.join("AfterReplace.bsl");
        std::fs::write(&probe, "Процедура П() КонецПроцедуры").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut saw_probe = false;
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(loader::Message::Changed { files })
                    if files.iter().any(|(p, _)| p.as_str().ends_with("AfterReplace.bsl")) =>
                {
                    saw_probe = true;
                    break;
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(
            saw_probe,
            "an atomically replaced symlink pointing to the same directory must stay watched"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rearm_replaced_symlink_respects_hard_exclude_and_keeps_exact_file_parents_narrow() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = root.join("ws");
        let allowed = root.join("allowed");
        let hidden = root.join("hidden");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::create_dir_all(&hidden).unwrap();
        let link = ws.join("ext");
        std::os::unix::fs::symlink(&allowed, &link).unwrap();

        let (tx, _rx) = unbounded();
        let mut actor = NotifyActor::new(tx, Arc::new(AtomicBool::new(false)));
        give_a_live_watcher(&mut actor);
        let mut dirs = dirs_for(&abs(&link), &["bsl"], &[]);
        dirs.hard_exclude = stdx::path_exclusion::ExcludedPaths::new([hidden.clone()]);
        actor.watched_dir_entries.push(dirs);
        actor.watch(&link);
        assert!(registered_of(&actor).contains_key(&link));

        let tmp = root.join("ext.hidden");
        std::os::unix::fs::symlink(&hidden, &tmp).unwrap();
        std::fs::rename(&tmp, &link).unwrap();
        actor.rearm_replaced_symlink_watches(std::slice::from_ref(&link));
        assert!(
            !registered_of(&actor).contains_key(&link),
            "a symlink atomically redirected into hard_exclude must not be re-watched"
        );

        // Non-recursive parent of an exact watch_only_file with an exclusion below it
        // must stay non-recursive and must not watch unrelated sibling subdirectories.
        let real = root.join("real");
        std::fs::create_dir_all(real.join("skip")).unwrap();
        std::fs::create_dir_all(real.join("unrelated/deep")).unwrap();
        let other = root.join("other");
        std::os::unix::fs::symlink(&real, &other).unwrap();
        let exact_file = abs(&other.join("Configuration.xml"));
        let mut dirs2 = dirs_for(&abs(&ws), &["bsl"], &[]);
        dirs2.hard_exclude = stdx::path_exclusion::ExcludedPaths::new([real.join("skip")]);
        actor.watched_dir_entries.push(dirs2);
        actor.watched_only_file_entries.insert(exact_file.clone());
        actor.watch(exact_file.as_ref());
        assert_eq!(registered_of(&actor).get(&other), Some(&RecursiveMode::NonRecursive));
        assert!(!registered_of(&actor).contains_key(&other.join("unrelated")));

        let tmp2 = root.join("other.new");
        std::os::unix::fs::symlink(&real, &tmp2).unwrap();
        std::fs::rename(&tmp2, &other).unwrap();
        actor.rearm_replaced_symlink_watches(std::slice::from_ref(&other));
        assert_eq!(registered_of(&actor).get(&other), Some(&RecursiveMode::NonRecursive));
        assert!(
            !registered_of(&actor).contains_key(&other.join("unrelated")),
            "re-arming an exact-file parent symlink must not walk unrelated siblings"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rearm_replaced_symlink_recovers_nested_include_under_excluded_symlink() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = root.join("ws");
        let ext = root.join("ext");
        let ext_src = ext.join("src");
        std::fs::create_dir(&ws).unwrap();
        std::fs::create_dir_all(&ext_src).unwrap();
        let link = ws.join("ext");
        std::os::unix::fs::symlink(&ext, &link).unwrap();
        let marker = abs(&ws.join("bsl-analyzer.toml"));
        std::fs::write(&marker, "").unwrap();

        let (tx, rx) = unbounded();
        let mut handle = NotifyHandle::spawn(tx);
        let mut dirs = dirs_for(&abs(&ws), &["bsl"], &[]);
        dirs.exclude.push(abs(&link));
        dirs.include.push(abs(&link.join("src")));
        handle.set_config(loader::Config {
            load: vec![
                loader::Entry::Directories(dirs),
                loader::Entry::Files(vec![marker.clone()]),
            ],
            watch: vec![0, 1],
            version: 1,
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(loader::Message::Progress { n_done: LoadingProgress::Finished, .. }) => break,
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => panic!("vfs-notify exited early"),
            }
        }
        while rx.try_recv().is_ok() {}

        let tmp = root.join("ext.new");
        std::os::unix::fs::symlink(&ext, &tmp).unwrap();
        std::fs::rename(&tmp, &link).unwrap();
        std::fs::write(&marker, "# touch\n").unwrap();
        let barrier = Instant::now() + Duration::from_secs(10);
        let mut saw_marker = false;
        while Instant::now() < barrier {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(loader::Message::Changed { files })
                    if files.iter().any(|(p, _)| *p == marker) =>
                {
                    saw_marker = true;
                    break;
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(saw_marker, "marker event should arrive after atomic symlink replacement");

        std::fs::write(ext_src.join("AfterReplace.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut saw_probe = false;
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(loader::Message::Changed { files })
                    if files.iter().any(|(p, _)| p.as_str().ends_with("AfterReplace.bsl")) =>
                {
                    saw_probe = true;
                    break;
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(
            saw_probe,
            "a nested include beneath an excluded symlink must stay watched after atomic replacement"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rearm_replaced_symlink_recovers_when_symlink_is_replaced_by_real_directory() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = root.join("ws");
        let ext = root.join("ext");
        std::fs::create_dir(&ws).unwrap();
        std::fs::create_dir(&ext).unwrap();
        let link = ws.join("ext");
        std::os::unix::fs::symlink(&ext, &link).unwrap();
        let marker = abs(&ws.join("bsl-analyzer.toml"));
        std::fs::write(&marker, "").unwrap();

        let (tx, rx) = unbounded();
        let mut handle = NotifyHandle::spawn(tx);
        handle.set_config(loader::Config {
            load: vec![
                loader::Entry::Directories(dirs_for(&abs(&link), &["bsl"], &[])),
                loader::Entry::Files(vec![marker.clone()]),
            ],
            watch: vec![0, 1],
            version: 1,
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(loader::Message::Progress { n_done: LoadingProgress::Finished, .. }) => break,
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => panic!("vfs-notify exited early"),
            }
        }
        while rx.try_recv().is_ok() {}

        std::fs::remove_file(&link).unwrap();
        std::fs::rename(&ext, &link).unwrap();
        std::fs::write(&marker, "# touch\n").unwrap();
        let barrier = Instant::now() + Duration::from_secs(10);
        let mut saw_marker = false;
        while Instant::now() < barrier {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(loader::Message::Changed { files })
                    if files.iter().any(|(p, _)| *p == marker) =>
                {
                    saw_marker = true;
                    break;
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(saw_marker, "marker event should arrive after replacing symlink with real dir");

        std::fs::write(link.join("AfterReplace.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut saw_probe = false;
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(loader::Message::Changed { files })
                    if files.iter().any(|(p, _)| p.as_str().ends_with("AfterReplace.bsl")) =>
                {
                    saw_probe = true;
                    break;
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(saw_probe, "a registered symlink replaced by a real directory must remain watched");
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn unregistered_ancestor_move_unwatches_descendant_inotify_watch() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = root.join("ws");
        let p_src = ws.join("P/src");
        let q_dir = ws.join("Q");
        std::fs::create_dir_all(&p_src).unwrap();
        let marker = abs(&ws.join("bsl-analyzer.toml"));
        std::fs::write(&marker, "").unwrap();

        let (tx, rx) = unbounded();
        let mut handle = NotifyHandle::spawn(tx);
        let dirs = dirs_for(&abs(&p_src), &["bsl"], &[]);
        handle.set_config(loader::Config {
            load: vec![
                loader::Entry::Directories(dirs),
                loader::Entry::Files(vec![marker.clone()]),
            ],
            watch: vec![0, 1],
            version: 1,
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(loader::Message::Progress { n_done: LoadingProgress::Finished, .. }) => break,
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => panic!("vfs-notify exited early"),
            }
        }
        while rx.try_recv().is_ok() {}

        // Move unregistered intermediate directory `ws/P` -> `ws/Q` while `ws` is watched
        // non-recursively (via `marker`) and `ws/P/src` is watched recursively.
        std::fs::rename(ws.join("P"), &q_dir).unwrap();
        std::fs::write(&marker, "# barrier 1\n").unwrap();
        let barrier = Instant::now() + Duration::from_secs(10);
        let mut saw_marker = false;
        while Instant::now() < barrier {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(loader::Message::Changed { files })
                    if files.iter().any(|(p, _)| *p == marker) =>
                {
                    saw_marker = true;
                    break;
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(saw_marker, "marker event should arrive after moving ws/P to ws/Q");
        while rx.try_recv().is_ok() {}

        // Writing inside moved `ws/Q/src` must not fire an event under the stale `ws/P/src`
        // spelling because `ws/P/src`'s inotify watch was unwatched when `ws/P` moved.
        std::fs::write(q_dir.join("src/Ghost.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        std::fs::write(&marker, "# barrier 2\n").unwrap();
        let barrier = Instant::now() + Duration::from_secs(10);
        let mut saw_ghost = false;
        let mut saw_barrier2 = false;
        while Instant::now() < barrier {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(loader::Message::Changed { files }) => {
                    if files.iter().any(|(p, _)| p.as_str().ends_with("Ghost.bsl")) {
                        saw_ghost = true;
                    }
                    if files.iter().any(|(p, contents)| {
                        *p == marker && contents.as_deref() == Some(b"# barrier 2\n")
                    }) {
                        saw_barrier2 = true;
                        break;
                    }
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(
            saw_barrier2,
            "second marker barrier must arrive before asserting Ghost.bsl absence"
        );
        assert!(
            !saw_ghost,
            "moving an unregistered ancestor must unwatch its descendant inotify watch"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_alias_expansion_fans_out_across_canonical_siblings() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let real = root.join("real");
        let alias = root.join("alias");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();

        let (tx, _rx) = unbounded();
        let mut actor = NotifyActor::new(tx, Arc::new(AtomicBool::new(false)));
        give_a_live_watcher(&mut actor);
        {
            let (state, _) = actor.watcher.as_ref().unwrap();
            let mut state = state.borrow_mut();
            state.canonical_at_watch.insert(real.clone(), real.clone());
            state.canonical_at_watch.insert(alias.clone(), real.clone());
        }
        let expanded = actor.expand_macos_canonical_aliases(vec![alias.join("A.bsl")]);
        assert!(expanded.contains(&alias.join("A.bsl")));
        assert!(expanded.contains(&real.join("A.bsl")));
    }
}
