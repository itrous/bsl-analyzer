#[cfg(target_os = "macos")]
use std::fs;
use std::path::{Path, PathBuf};

use notify::{RecommendedWatcher, RecursiveMode, Watcher};
#[cfg(target_os = "macos")]
use rustc_hash::{FxHashMap, FxHashSet};

#[cfg(target_os = "macos")]
use crate::NotifyActor;

/// A live watcher together with the registrations standing on it. One value because
/// they share a fate: a registration exists only for as long as the watcher holding
/// it, so a dropped watcher must take every record with it.
pub(crate) struct WatchState {
    pub(crate) watcher: RecommendedWatcher,
    pub(crate) registered: std::collections::BTreeMap<PathBuf, RecursiveMode>,
    /// Canonical target recorded when each path was watched on macOS, so retargeting a
    /// symlink can still unwatch the previous canonical FSEvents key and events reported
    /// under one alias spelling can be mapped back to sibling watched spellings.
    #[cfg(target_os = "macos")]
    pub(crate) canonical_at_watch: FxHashMap<PathBuf, PathBuf>,
    /// Ancestor directories watched recursively on macOS after consolidating sibling
    /// watches to stay within `notify 9`'s `RLIMIT_NOFILE / 12` FSEvents path budget.
    #[cfg(target_os = "macos")]
    pub(crate) consolidated_roots: FxHashSet<PathBuf>,
}

#[cfg(target_os = "macos")]
pub(crate) enum WatchRecordResult {
    Watched(Vec<PathBuf>),
    BudgetExhausted(Vec<PathBuf>),
    Gone,
    Failed,
}

impl WatchState {
    pub(crate) fn new(watcher: RecommendedWatcher) -> Self {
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
    pub(crate) fn watch_and_record(&mut self, target: PathBuf, mode: RecursiveMode) {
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
    pub(crate) fn watch_and_record(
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
                    .is_err_and(|io_err| NotifyActor::is_not_found_or_eloop(&io_err))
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
    pub(crate) fn unwatch_macos_entry(&mut self, target: &Path) -> notify::Result<()> {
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

    pub(crate) fn unwatch_and_remove(&mut self, target: &Path) {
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

pub(crate) fn log_notify_error<T>(res: notify::Result<T>) -> Option<T> {
    res.map_err(|err| tracing::warn!("notify error: {}", err)).ok()
}
