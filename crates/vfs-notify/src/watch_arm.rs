use std::{
    fs,
    path::{Component, Path, PathBuf},
    sync::atomic::Ordering,
};

use notify::RecursiveMode;
#[cfg(any(target_os = "linux", target_os = "android", windows))]
use notify::Watcher;
use paths::{AbsPath, AbsPathBuf, Utf8PathBuf};
use rustc_hash::FxHashSet;
use stdx::read_gate;
use vfs::loader;
use walkdir::WalkDir;

#[cfg(target_os = "macos")]
use crate::loading::abs_as_path;
use crate::loading::{read_or_defer, Gated};
#[cfg(target_os = "macos")]
use crate::watch_state::WatchRecordResult;
use crate::{NotifyActor, LOADED_CHUNK_BYTES, WATCH_ONLY_CHUNK_PATHS};

impl NotifyActor {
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
    pub(crate) fn watch_target(
        &self,
        path: &Path,
    ) -> Option<(std::path::PathBuf, RecursiveMode, bool)> {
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
    pub(crate) fn watch(&self, path: &Path) {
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

    #[cfg(target_os = "macos")]
    pub(crate) fn is_not_found_or_eloop(err: &std::io::Error) -> bool {
        // Darwin `<sys/errno.h>`: `#define ELOOP 62` (`ErrorKind::FilesystemLoop` is unstable).
        const MACOS_ELOOP: i32 = 62;
        matches!(err.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory)
            || err.raw_os_error() == Some(MACOS_ELOOP)
    }

    pub(crate) fn watch_visiting_inner(
        &self,
        path: &Path,
        visited: &mut FxHashSet<PathBuf>,
        #[cfg(target_os = "macos")] log_budget_error: bool,
    ) -> bool {
        #[cfg(target_os = "macos")]
        if fs::metadata(path).is_err_and(|err| !Self::is_not_found_or_eloop(&err)) {
            // Do not treat an exact file or directory as recovered (even when covered by
            // an outer watch) while probing the logical path itself still fails with a
            // transient access or IO error.
            self.queue_pending_macos_path(path.to_path_buf());
            return false;
        }
        let Some((target, mode, is_exact_file)) = self.watch_target(path) else {
            return !self.is_hard_excluded(path);
        };
        #[cfg(target_os = "macos")]
        if fs::metadata(&target).is_err_and(|err| !Self::is_not_found_or_eloop(&err)) {
            self.queue_pending_macos_path(path.to_path_buf());
            return false;
        }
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
                    for entry in entries {
                        let Ok(entry) = entry else {
                            #[cfg(target_os = "macos")]
                            self.queue_pending_macos_path(path.to_path_buf());
                            continue;
                        };
                        let child = entry.path();
                        match fs::metadata(&child) {
                            Ok(meta) if meta.is_dir() && !self.is_hard_excluded(&child) => {
                                let _ = self.watch_visiting_inner(
                                    &child,
                                    visited,
                                    #[cfg(target_os = "macos")]
                                    log_budget_error,
                                );
                            }
                            Ok(_) => {}
                            Err(err) => {
                                // Transient access/IO error (e.g. `EACCES` on a symlink
                                // target or `EIO` on a subdirectory): re-queue under the
                                // child's own path so it cannot block the parent's recovery,
                                // while skipping `NotFound` and cyclic symlinks (`ELOOP`).
                                #[cfg(target_os = "macos")]
                                if !Self::is_not_found_or_eloop(&err) {
                                    self.queue_pending_macos_path(child);
                                }
                                #[cfg(not(target_os = "macos"))]
                                let _ = err;
                            }
                        }
                    }
                }
                Err(err) => {
                    #[cfg(target_os = "macos")]
                    if !Self::is_not_found_or_eloop(&err) {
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
    pub(crate) fn scan_appeared_dir(&self, dir: &AbsPathBuf) {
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
    pub(crate) fn takes_dir(&self, dir: &AbsPathBuf) -> bool {
        self.watched_dir_entries.iter().any(|dirs| dirs.contains_dir(dir))
    }

    /// The include roots strictly below `dir` that are not hard-excluded.
    pub(crate) fn include_roots_below(&self, dir: &AbsPathBuf) -> Vec<AbsPathBuf> {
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

    pub(crate) fn is_hard_excluded(&self, path: &Path) -> bool {
        self.watched_dir_entries.iter().any(|dir| dir.hard_exclude.is_excluded_resolved(path))
    }

    pub(crate) fn has_exclusion_below(&self, dir: &Path) -> bool {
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
    pub(crate) fn release_watch_if_gone(&self, path: &AbsPath) {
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
    pub(crate) fn rearm_replaced_symlink_watches(&self, paths: &[PathBuf]) {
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

    pub(crate) fn release_watches_no_longer_requested(&self) {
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
    pub(crate) fn registration_is_requested(&self, target: &Path) -> bool {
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
}

/// Whether an existing registration covers `target` in `mode`.
///
/// Re-registering physically covered descendants adds native directory handles
/// without adding coverage. Preserve raw spelling through a child link: watching
/// its resolved target instead would change the paths consumers receive.
pub(crate) fn registration_stands(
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
pub(crate) fn forget_registrations_beneath(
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

pub(crate) fn symlink_might_be_cyclic(path: &Path) -> bool {
    let Ok(destination) = std::fs::read_link(path) else {
        return false;
    };

    let is_relative_parent =
        destination.components().all(|c| matches!(c, Component::CurDir | Component::ParentDir));

    is_relative_parent || path.starts_with(destination)
}
