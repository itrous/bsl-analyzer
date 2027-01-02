use super::*;

/// Run on the hub thread immediately before the watch is armed. `None` in production.
pub(super) type BeforeArm = Arc<dyn Fn() + Send + Sync>;

/// The seams a test puts between the hub and its backend. `None` in production, where only
/// the backend decides and nothing needs the record.
///
/// Both ends of a watch in one object, because a test that sees only the arms cannot tell a
/// registration that was dropped from one that was never placed — and `notify` reports
/// neither.
pub(super) struct WatchSeams {
    /// Consulted before every arm: a path it answers `true` for refuses to arm.
    pub(super) refuses: Box<dyn Fn(&Path) -> bool + Send + Sync>,
    /// Told about every unwatch, and never consulted — a refusal makes a watch fail, and
    /// there is no such thing as a registration that refuses to go.
    pub(super) disarmed: Box<dyn Fn(&Path) + Send + Sync>,
}

pub(super) type WatchRefusal = Arc<WatchSeams>;

/// A seam that lets no watch arm: the hub's setup fails and it polls instead.
#[cfg(test)]
pub(super) fn refuse_every_watch() -> WatchRefusal {
    Arc::new(WatchSeams { refuses: Box::new(|_| true), disarmed: Box::new(|_| {}) })
}

#[cfg(test)]
thread_local! {
    /// Set by a test that boots a whole backend and needs its hub to poll: the hub is
    /// created on the calling thread, deep inside the boot, where no parameter reaches.
    pub(crate) static POLL_INSTEAD_OF_WATCHING: std::cell::Cell<Option<PollConfig>> =
        const { std::cell::Cell::new(None) };
}

/// Holds a hub's thread short of arming until released.
#[cfg(test)]
pub(crate) struct HubHold {
    held: Mutex<bool>,
    released: Condvar,
}

#[cfg(test)]
impl HubHold {
    pub(super) fn new() -> Self {
        Self { held: Mutex::new(true), released: Condvar::new() }
    }

    pub(super) fn wait(&self) {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        while *held {
            held = self.released.wait(held).unwrap_or_else(PoisonError::into_inner);
        }
    }

    pub(crate) fn release(&self) {
        *self.held.lock().unwrap_or_else(PoisonError::into_inner) = false;
        self.released.notify_all();
    }
}

/// The watch the hub holds, and the only way this module places one.
///
/// A root that cannot be watched is the condition half of this file exists to survive — an
/// exhausted inotify limit, a denied permission, a path that is not a directory — and it
/// cannot be built from a test out of the file system alone. Permission bits are the
/// tempting way and the wrong one: they mean nothing to a process with CAP_DAC_READ_SEARCH,
/// so the same `chmod` that blinds a hub on a developer's machine leaves it fully sighted
/// in a root container, and every assertion about blindness there passes over a hub that
/// is not blind. So the refusal is DECLARED instead, and declared refusal and backend
/// refusal take the same branch at every call site because there is only one call site
/// each: [`Self::arm`].
pub(super) struct ActiveWalkError {
    pub(super) root: PathBuf,
    pub(super) first: Option<(PathBuf, String)>,
}

pub(super) type WalkErrorSlot = Arc<Mutex<Option<ActiveWalkError>>>;

pub(super) struct Watch {
    backend: RawWatcher,
    seams: Option<WatchRefusal>,
    /// The user's `[source].exclude`, shared with [`HubInner`] so a rescope reaches the
    /// backend door too.
    user_excluded: Arc<RwLock<ExcludedPaths>>,
    /// Directories armed non-recursively because an exclusion lies below them, each with
    /// the children armed in its place.
    narrowed: HashMap<PathBuf, Vec<PathBuf>>,
    /// Active recursive `backend.watch` root and the first subdirectory walk error
    /// delivered synchronously through notify's callback while that call is in flight.
    walk_error: WalkErrorSlot,
    /// Canonical target recorded at arm time on macOS. `notify 9`'s FSEvents backend keys
    /// watches by canonical target and `unwatch(link)` canonicalizes the live link first,
    /// so retargeting `link` from `old` to `new` misses `old` unless the previously armed
    /// canonical path is unwatched too.
    #[cfg(target_os = "macos")]
    armed_canonical: HashMap<PathBuf, (PathBuf, RecursiveMode)>,
}

impl Watch {
    pub(super) fn new(
        backend: RawWatcher,
        seams: Option<WatchRefusal>,
        inner: &HubInner,
        walk_error: WalkErrorSlot,
    ) -> Self {
        Self {
            backend,
            seams,
            user_excluded: Arc::clone(&inner.user_excluded),
            narrowed: HashMap::new(),
            walk_error,
            #[cfg(target_os = "macos")]
            armed_canonical: HashMap::new(),
        }
    }

    pub(super) fn watch_backend(
        &mut self,
        path: &Path,
        mode: RecursiveMode,
    ) -> watch_backend::Result<()> {
        self.backend.watch(path, mode)?;
        #[cfg(target_os = "macos")]
        {
            self.armed_canonical
                .insert(path.to_path_buf(), (resolve_as_far_as_it_goes(path), mode));
        }
        Ok(())
    }

    pub(super) fn unwatch_backend(&mut self, path: &Path) -> watch_backend::Result<()> {
        #[cfg(target_os = "macos")]
        if let Some((old_canon, _)) = self.armed_canonical.remove(path) {
            // Checked BEFORE unwatching: if another live registration shares this
            // canonical FSEvents key, unwatching `path` (even after deletion, via
            // `reported_path`) would strip the surviving alias. Re-anchor FSEvents on the
            // surviving spelling instead.
            if let Some((survivor, mode)) = self
                .armed_canonical
                .iter()
                .find(|(p, (canon, _))| {
                    canon == &old_canon
                        && p.symlink_metadata().is_ok()
                        && resolve_as_far_as_it_goes(p) == old_canon
                })
                .map(|(p, (_, mode))| (p.clone(), *mode))
            {
                let _ = self.backend.watch(&survivor, mode);
                return Ok(());
            }
            // When `path` still exists on disk and now resolves elsewhere (e.g. a
            // retargeted symlink `link -> new`), `fsevent.rs::watched_path(path)` would
            // canonicalize `path` to `new` instead of matching `reported_path`, missing
            // `old_canon` and risking unwatching an unrelated watch on `new`. Unwatch
            // `old_canon` directly only if `old_canon` still resolves to itself.
            if path.symlink_metadata().is_ok() && resolve_as_far_as_it_goes(path) != old_canon {
                if resolve_as_far_as_it_goes(&old_canon) == old_canon {
                    return self.backend.unwatch(&old_canon);
                }
                return Ok(());
            }
        }
        self.backend.unwatch(path)
    }

    pub(super) fn is_narrowed(&self, path: &Path) -> bool {
        self.narrowed.contains_key(path)
    }

    /// Place a registration, never one that reaches into a user exclusion.
    ///
    /// Everything above decides coverage as if a recursive watch covered its whole tree;
    /// this is the one door to the backend, so the exclusions are honoured here: an
    /// excluded directory is not armed at all, and a recursive watch that would reach an
    /// exclusion — existing or yet to be created — is placed non-recursively instead,
    /// with each permitted child directory armed in turn. Only the branches leading to an
    /// exclusion are listed; the excluded directory itself never is.
    ///
    /// Every child armed in a narrowed registration passes the same refusal check and
    /// backend as the path itself, and a child that cannot be armed — or a directory
    /// that cannot be listed — fails the whole registration: a narrowed watch with a
    /// branch missing would claim coverage of a subtree nothing watches, so it is
    /// reported the way any failed arm is, and retried from there.
    pub(super) fn arm(&mut self, path: &Path, mode: RecursiveMode) -> watch_backend::Result<()> {
        let excluded = self.user_excluded.read().unwrap_or_else(PoisonError::into_inner).clone();
        self.arm_within(path, mode, &excluded, &mut Vec::new())
    }

    /// `visited` holds the resolved directories a narrowed descent has entered, so a
    /// symlink leading back into one of them — a loop — is not descended again.
    pub(super) fn arm_within(
        &mut self,
        path: &Path,
        mode: RecursiveMode,
        excluded: &ExcludedPaths,
        visited: &mut Vec<PathBuf>,
    ) -> watch_backend::Result<()> {
        if self.seams.as_ref().is_some_and(|seams| (seams.refuses)(path)) {
            return Err(watch_backend::Error::generic("the watch of this path is refused"));
        }
        if excluded.is_excluded_resolved(path) {
            return Ok(());
        }
        if mode == RecursiveMode::Recursive && excluded.has_exclusion_below_resolved(path) {
            let resolved = resolve_as_far_as_it_goes(path);
            if visited.contains(&resolved) {
                return Ok(());
            }
            visited.push(resolved);
            self.watch_backend(path, RecursiveMode::NonRecursive)?;
            let mut children = Vec::new();
            let mut failure = None;
            match std::fs::read_dir(path) {
                Ok(entries) => {
                    for entry in entries.flatten() {
                        let child = entry.path();
                        if !entry.file_type().is_ok_and(|ft| ft.is_dir())
                            || excluded.is_excluded_resolved(&child)
                        {
                            continue;
                        }
                        match self.arm_within(&child, RecursiveMode::Recursive, excluded, visited) {
                            Ok(()) => children.push(child),
                            Err(error) => {
                                tracing::warn!(dir = ?child, "workspace change hub could not watch a directory beside an exclusion: {error}");
                                failure.get_or_insert(error);
                            }
                        }
                    }
                }
                Err(error) => {
                    failure = Some(watch_backend::Error::io(error).add_path(path.to_path_buf()))
                }
            }
            if let Some(error) = failure {
                // All or nothing: the caller records no registration for a failed arm,
                // so nothing placed here may outlive it unnamed.
                let previous = self.narrowed.remove(path).unwrap_or_default();
                for child in children.into_iter().chain(previous) {
                    let _ = self.disarm(&child);
                }
                let _ = self.unwatch_backend(path);
                return Err(error);
            }
            if let Some(previous) = self.narrowed.insert(path.to_path_buf(), children.clone()) {
                for child in previous.into_iter().filter(|child| !children.contains(child)) {
                    let _ = self.disarm(&child);
                }
            }
            return Ok(());
        }
        if let Some(previous) = self.narrowed.remove(path) {
            for child in previous {
                let _ = self.disarm(&child);
            }
        }
        if mode != RecursiveMode::Recursive {
            return self.watch_backend(path, mode);
        }
        *self.walk_error.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(ActiveWalkError { root: path.to_path_buf(), first: None });
        let result = self.watch_backend(path, mode);
        let reported = self
            .walk_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .and_then(|active| active.first);
        result?;
        if let Some((failed_path, message)) = reported {
            let _ = self.unwatch_backend(path);
            return Err(watch_backend::Error::generic(&message).add_path(failed_path));
        }
        Ok(())
    }

    /// Whether `dir` lies directly in a directory armed non-recursively because of an
    /// exclusion below it — where no recursive watch covers a newcomer, whatever the
    /// records above say.
    ///
    /// Asked under the resolved spelling too, by the same rule the coverage check it
    /// corrects uses: a backend may report a newcomer under another spelling than the
    /// one its parent was armed with (a root declared through a link, `/tmp` reported
    /// as `/private/tmp`).
    pub(super) fn is_in_narrowed(&self, dir: &Path) -> bool {
        let Some(parent) = dir.parent() else { return false };
        if self.narrowed.contains_key(parent) {
            return true;
        }
        if self.narrowed.is_empty() {
            return false;
        }
        let resolved = resolve_as_far_as_it_goes(parent);
        self.narrowed.keys().any(|armed| resolve_as_far_as_it_goes(armed) == resolved)
    }

    /// Drop a registration. Announced to the seam but never gated by it: a refusal makes a
    /// watch fail, and un-watching what was never armed is the backend's own no-op to
    /// report. A narrowed registration takes the children armed in its place with it.
    pub(super) fn disarm(&mut self, path: &Path) -> watch_backend::Result<()> {
        if let Some(seams) = self.seams.as_ref() {
            (seams.disarmed)(path);
        }
        if let Some(children) = self.narrowed.remove(path) {
            for child in children {
                let _ = self.disarm(&child);
            }
        }
        self.unwatch_backend(path)
    }
}

/// One end of a watch the hub asked for.
#[cfg(all(test, unix))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WatchCallKind {
    Arm,
    Disarm,
}

/// The paths a test has declared unwatchable, and the switch that clears them.
///
/// Compared by canonical path with a fallback to the raw one: the hub arms whichever
/// spelling it was declared with, and a refusal keyed by a different spelling of the same
/// directory would silently never fire — a seam that cannot refuse is worse than none,
/// because the tests built on it go green over the behaviour they meant to pin.
#[cfg(all(test, unix))]
#[derive(Default)]
pub(crate) struct RefusedWatches {
    paths: Mutex<Vec<PathBuf>>,
    /// Everything the hub told the watcher to do, in order — both ends of every watch.
    /// This is the only handle a test has on that, since `notify` reports no such thing,
    /// and the ORDER is part of it: a re-arm that unwatches after it has re-armed what it
    /// keeps strips on inotify exactly what it had just restored.
    asked: Mutex<Vec<(WatchCallKind, PathBuf)>>,
}

#[cfg(all(test, unix))]
impl RefusedWatches {
    /// Declared before the hub starts, for a root that must never arm in the first place.
    pub(crate) fn refusing(paths: Vec<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            paths: Mutex::new(paths.iter().map(|p| Self::key(p)).collect()),
            asked: Mutex::default(),
        })
    }

    pub(crate) fn none() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Refusing a path AFTER the hub is running is only observable where something arms a
    /// path it is already holding, and on FSEvents nothing does — the defensive pass is
    /// not run there (see [`a_kept_target_must_be_re_armed`]), and every test that flips a
    /// refusal mid-flight is gated off that platform for the same reason. The seam itself
    /// stays whole on every platform: half a seam is how a test ends up green over the
    /// behaviour it meant to pin.
    #[cfg_attr(
        target_os = "macos",
        allow(dead_code, reason = "no macOS test flips a refusal while the hub runs")
    )]
    pub(crate) fn refuse(&self, path: &Path) {
        let key = Self::key(path);
        let mut paths = self.paths.lock().unwrap_or_else(PoisonError::into_inner);
        if !paths.contains(&key) {
            paths.push(key);
        }
    }

    pub(crate) fn allow(&self, path: &Path) {
        let key = Self::key(path);
        self.paths.lock().unwrap_or_else(PoisonError::into_inner).retain(|p| *p != key);
    }

    /// Record one end of a watch, and give back the key it was recorded under.
    fn note(&self, kind: WatchCallKind, path: &Path) -> PathBuf {
        let key = Self::key(path);
        self.asked.lock().unwrap_or_else(PoisonError::into_inner).push((kind, key.clone()));
        key
    }

    /// How many times the hub has asked to arm `path` since the last [`Self::forget_asks`].
    ///
    /// Two kinds of stand ask it. On FSEvents an arm COSTS something — it rebuilds the
    /// whole stream — so the count itself is the measurement, and those stands are gated to
    /// that platform. Everywhere else it is a barrier: "has the hub asked yet" is the only
    /// signal a test has that an event has been carried all the way to the watcher.
    pub(crate) fn arms_of(&self, path: &Path) -> usize {
        let key = Self::key(path);
        self.asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|(kind, p)| *kind == WatchCallKind::Arm && *p == key)
            .count()
    }

    /// Draw a line under everything asked so far, so a stand can measure one step.
    pub(crate) fn forget_asks(&self) {
        self.asked.lock().unwrap_or_else(PoisonError::into_inner).clear();
    }

    /// Everything the watcher was told, in the order it was told. Unlike the counters this
    /// is asked on every platform: the ordering it exposes is the one an inotify unwatch
    /// makes load-bearing.
    pub(crate) fn calls(&self) -> Vec<(WatchCallKind, PathBuf)> {
        self.asked.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Canonical where the path can be resolved, raw where it cannot — a refused root may
    /// be one nothing can describe, and dropping it from the set on that account would
    /// hand the test the arming it declared away.
    fn key(path: &Path) -> PathBuf {
        path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
    }

    /// The form the hub thread consults. Holds a clone, so a test can flip a refusal after
    /// the hub is running and the next arming pass sees it.
    pub(super) fn as_refusal(self: &Arc<Self>) -> WatchRefusal {
        let refuses = Arc::clone(self);
        let disarmed = Arc::clone(self);
        Arc::new(WatchSeams {
            refuses: Box::new(move |path: &Path| {
                let key = refuses.note(WatchCallKind::Arm, path);
                refuses.paths.lock().unwrap_or_else(PoisonError::into_inner).contains(&key)
            }),
            disarmed: Box::new(move |path: &Path| {
                disarmed.note(WatchCallKind::Disarm, path);
            }),
        })
    }
}

/// The caller's end of a [`HubHold`]: releases the hold when it goes, so a hub still
/// parked when its handles are dropped goes on to arm and can then read the stop message.
///
/// The hold cannot do this itself. The parked thread's own closure owns a clone of it, so
/// a `Drop` on the shared hold would only run once that thread ended — which is precisely
/// what the hold is preventing. Separating the caller's end from the shared one is what
/// makes the release reachable at all.
#[cfg(test)]
pub(crate) struct HubHoldGuard(pub(super) Arc<HubHold>);

#[cfg(test)]
impl HubHoldGuard {
    pub(crate) fn release(&self) {
        self.0.release();
    }

    /// A releaser another thread can own, for a test that releases on a schedule.
    pub(crate) fn shared(&self) -> Arc<HubHold> {
        Arc::clone(&self.0)
    }
}

#[cfg(test)]
impl Drop for HubHoldGuard {
    fn drop(&mut self) {
        self.0.release();
    }
}
