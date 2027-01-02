pub mod raw;

mod events;
mod loading;
mod watch_arm;
mod watch_state;

use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use crossbeam_channel::{select, unbounded, Receiver, RecvTimeoutError, Sender};
use notify::{Config, EventKind, EventKindMask, RecommendedWatcher, Watcher};
use paths::{AbsPath, AbsPathBuf, Utf8PathBuf};
use rustc_hash::{FxHashMap, FxHashSet};
use stdx::read_gate::{self, Wait};
use vfs::loader::{self, LoadingProgress};

#[cfg(test)]
use loading::read_through_gate;
use loading::{
    abs_as_path, insert_ci_parent_index, read_blocking, read_or_defer, take_open, Gated,
};
#[cfg(test)]
use watch_arm::{forget_registrations_beneath, registration_stands};
use watch_state::{log_notify_error, WatchState};

const LOADED_CHUNK_BYTES: usize = 64 * 1024 * 1024;

const WATCH_ONLY_CHUNK_PATHS: usize = 4096;

/// How often a loader that holds deferred paths looks at the pause gate when nothing else
/// wakes it. Only ever armed while something is deferred, so an idle loader still blocks.
const RESUME_POLL: Duration = Duration::from_millis(250);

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

struct NotifyActor {
    pub(crate) sender: loader::Sender,
    pub(crate) shutdown: Arc<AtomicBool>,
    pub(crate) watched_file_entries: FxHashSet<AbsPathBuf>,
    pub(crate) watched_only_file_entries: FxHashSet<AbsPathBuf>,
    /// Case-insensitive filename index keyed by parent directory so `is_watched_only_file`
    /// stays O(1) with zero allocation on miss for ordinary `.bsl` events.
    pub(crate) watched_only_ci_by_parent: FxHashMap<PathBuf, Vec<String>>,
    /// Explicitly configured sibling search parent directories watched non-recursively
    /// for newly created or moved EDT sibling projects.
    pub(crate) watched_only_dirs: FxHashSet<AbsPathBuf>,
    /// Exact watch-only manifest paths discovered dynamically for newly appeared
    /// sibling directories under `watched_only_dirs` so stepwise creation
    /// (`mkdir ext` → `mkdir DT-INF` → `write PROJECT.PMF`) is observed without
    /// recursive walks.
    pub(crate) dynamic_watch_only_entries: RefCell<FxHashSet<AbsPathBuf>>,
    pub(crate) dynamic_watch_only_ci_by_parent: RefCell<FxHashMap<PathBuf, Vec<String>>>,
    pub(crate) dynamic_watch_only_dirs: RefCell<FxHashSet<AbsPathBuf>>,
    pub(crate) watched_dir_entries: Vec<loader::Directories>,
    /// Behind a `RefCell` because registration happens from inside the scan, where
    /// the actor is borrowed immutably by the closures reporting progress — and
    /// registering as the scan reaches each path is the whole point: a path
    /// registered afterwards is blind to everything written in between.
    pub(crate) watcher: Option<(RefCell<WatchState>, Receiver<NotifyEvent>)>,
    /// Paths from file-system events whose content the pause gate refused to read. Re-routed
    /// through the same classification as a live event once their root is open again, so the
    /// consumer converges without a restart. Behind `RefCell` for the same reason as `watcher`:
    /// the directory scan that defers runs with the actor borrowed immutably.
    pub(crate) deferred_events: RefCell<FxHashSet<AbsPathBuf>>,
    /// Subtree removals refused while paused. Kept apart from the deduplicated event set:
    /// a later creation of the same path re-enters as an appeared directory, and both the
    /// removal of the old subtree and the scan of the new one must still be delivered.
    pub(crate) deferred_removed_subtrees: RefCell<FxHashSet<AbsPathBuf>>,
    /// Deferred event paths that named an appeared directory (`Create`/`Rename`), whose
    /// moved-in contents must be scanned when the pause lifts.
    pub(crate) deferred_appeared: RefCell<FxHashSet<AbsPathBuf>>,
    /// Paths of explicit `invalidate` requests refused the same way; read as asked, with no
    /// classification, once open.
    pub(crate) deferred_invalidations: RefCell<FxHashSet<AbsPathBuf>>,
    /// Source roots registered on this actor's behalf for the active config.
    pub(crate) owned_roots: RefCell<FxHashSet<AbsPathBuf>>,
    /// Logical watch paths refused on macOS with `ErrorKind::MaxFilesWatch` when no
    /// local consolidation could free slots. Stored as logical paths (not resolved parent
    /// directories or old modes) so retry re-evaluates `watch_target` and exclusions fresh.
    #[cfg(target_os = "macos")]
    pub(crate) pending_budget_paths: RefCell<FxHashSet<PathBuf>>,
    #[cfg(target_os = "macos")]
    pub(crate) budget_retry_delay: std::cell::Cell<Duration>,
    #[cfg(target_os = "macos")]
    pub(crate) budget_retry_at: std::cell::Cell<Option<Instant>>,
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
        pending.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
        let mut any_recovered = false;
        for path in pending {
            if !self.logical_path_is_requested(&path) {
                continue;
            }
            let ok = self.watch_visiting_inner(&path, &mut FxHashSet::default(), false);
            if ok && !self.pending_budget_paths.borrow().contains(&path) {
                any_recovered = true;
            }
        }
        if any_recovered {
            self.send(loader::Message::RescanRequired);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::bounded;
    use notify::RecursiveMode;
    use std::fs;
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
        let found = test_utils::read_gate::unmarked_raw_reads(&src, &[]);
        assert!(
            found.is_empty(),
            "raw content reads that neither use stdx::read_gate nor say `gate-exempt: <why>`:\n{}",
            found.join("\n")
        );
        let defects = test_utils::read_gate::exemption_defects(&src, &[]);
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
