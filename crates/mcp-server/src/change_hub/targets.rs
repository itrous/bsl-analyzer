use super::*;

/// One watch target: a directory watched recursively (a scan root) or
/// non-recursively (the workspace root, for the analyzer config files that live
/// directly in it). Watching the DIRECTORY — never the config files themselves —
/// is load-bearing twice over: an editor's atomic save replaces the file's inode
/// (killing a file watch while the canonical set looks unchanged), and a config
/// file that does not exist yet cannot be watched at all, so its creation would
/// go unseen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WatchTarget {
    pub(crate) path: PathBuf,
    pub(crate) recursive: bool,
}

impl WatchTarget {
    pub(crate) fn recursive(path: PathBuf) -> Self {
        Self { path, recursive: true }
    }

    pub(in crate::change_hub) fn mode(&self) -> RecursiveMode {
        if self.recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        }
    }
}

/// Why a watch is in place, and therefore what may take it away.
///
/// The declared set is not everything the backend ends up holding. A directory an event
/// reveals can be a door out of every declared tree — a symlink, a mount point — and the
/// arm that follows it registers a subtree the declaration does not name. Recording both
/// kinds without telling them apart produces one of two opposite defects: a re-arm that
/// disarms what nothing will ever arm again, or coverage that outlives the topology which
/// justified it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ArmOrigin {
    /// The declared set asks for this target. It is what a declaration is compared
    /// against, what is published as a watched root, and what a re-arm may disarm.
    Declared,
    /// An event revealed the directory while no armed recursive watch reached it. The
    /// declaration never names it, so a re-arm cannot arm it back and must not take it
    /// away with the declared targets; it lives exactly as long as the scope still walks
    /// the path it was armed on.
    Incidental,
}

/// One watch the backend is actually holding.
///
/// In its own module so the resolved spelling cannot be written from outside, for the same
/// reason [`ResolvedTargets`] hides its fields: three separate comparisons read that
/// spelling, the rule for it was once applied in two different ways, and the two agree on
/// every path whose leaf resolves — so a producer that reverts to the other rule breaks
/// nothing a test can see. The constructor is the guarantee; a convention is not.
pub(super) mod arming {
    use std::path::{Path, PathBuf};

    use super::{resolve_as_far_as_it_goes, ArmOrigin, WatchTarget};

    fn birth_of(path: &Path) -> Option<std::time::SystemTime> {
        std::fs::metadata(path).ok().and_then(|meta| meta.created().ok())
    }

    #[cfg(unix)]
    pub(in crate::change_hub) fn symlink_identity(path: &Path) -> Option<(u64, u64)> {
        use std::os::unix::fs::MetadataExt;
        // Strip trailing separators / `.` so POSIX `lstat` inspects the symlink itself
        // rather than following it to the target directory.
        let normalized: PathBuf = path.components().collect();
        let meta = std::fs::symlink_metadata(&normalized).ok()?;
        meta.file_type().is_symlink().then(|| (meta.dev(), meta.ino()))
    }

    #[derive(Debug, Clone)]
    pub(in crate::change_hub) struct ArmedTarget {
        target: WatchTarget,
        resolved: PathBuf,
        /// When the thing at `resolved` came into being, as far as the file system will
        /// say. Best-effort by nature — a file system without a birth time reports none for
        /// every target, and there this simply never disagrees — which is the same bargain
        /// [`Fingerprint`] makes for a declared root.
        born: Option<std::time::SystemTime>,
        /// On Unix, `(dev, ino)` of the symlink itself when `target.path` is a symlink.
        /// Atomic `rename` over a watched symlink drops the backend watch in notify 9
        /// even when the new symlink points to the same target directory.
        #[cfg(unix)]
        link_id: Option<(u64, u64)>,
        /// Set when an incidental door's arm failed (e.g. walk-error rollback) so the
        /// next `coverage_tick` retries it even if its target did not move.
        needs_rearm: bool,
        origin: ArmOrigin,
    }

    impl ArmedTarget {
        /// The ONE place an armed target's resolved spelling is decided, and it is decided
        /// by [`resolve_as_far_as_it_goes`]: a whole-path `canonicalize` with a fallback to
        /// the raw spelling answers differently for exactly the path whose leaf cannot be
        /// resolved, and under a symlinked ancestor the raw spelling and the resolved one
        /// are two different paths that no comparison will ever bring together.
        ///
        /// Read BEFORE the backend is asked to take the watch, never after. A link
        /// retargeted in that instant is a race either way — the backend does its own
        /// resolution inside `watch` — but the two readings fail differently. Recorded
        /// beforehand, the record disagrees with the snapshot taken later, the coverage
        /// check calls that movement, and the race costs one extra re-arm. Recorded
        /// afterwards, the record and the snapshot agree on the NEW target while the
        /// backend is still watching the old one, so nothing ever contradicts anything and
        /// the watch stays where nobody is looking. The snapshot is taken before arming for
        /// exactly this reason; this is the same trade on the same race.
        pub(in crate::change_hub) fn arming(target: WatchTarget, origin: ArmOrigin) -> Self {
            let resolved = resolve_as_far_as_it_goes(&target.path);
            let born = birth_of(&resolved);
            #[cfg(unix)]
            let link_id = symlink_identity(&target.path);
            Self {
                target,
                resolved,
                born,
                #[cfg(unix)]
                link_id,
                needs_rearm: false,
                origin,
            }
        }

        pub(in crate::change_hub) fn target(&self) -> &WatchTarget {
            &self.target
        }

        pub(in crate::change_hub) fn resolved(&self) -> &Path {
            &self.resolved
        }

        /// Whether the declaration owns this watch. The declared entries are the whole of
        /// what a declaration is compared against; the rest is coverage nobody asked for
        /// by name.
        pub(in crate::change_hub) fn is_declared(&self) -> bool {
            matches!(self.origin, ArmOrigin::Declared)
        }

        /// The same watch, named by the spelling the declaration now uses.
        ///
        /// A re-arm keeps a target the backend is already holding, and the new declaration
        /// may name it by a DIFFERENT spelling of the same directory — two links to one
        /// tree, a link declared beside its target. The registration has not moved, so the
        /// resolution is carried as it stands and no rule is applied here; the spelling
        /// must follow the declaration, because that is the one the scope now accepts and
        /// the one the backend reports under once the defensive pass re-arms it. A set left
        /// on the dropped spelling describes a root the scope has stopped taking events
        /// for, and reads as different from the declaration for ever after — a full re-arm,
        /// and the reconcile it costs everyone, on every declaration of the same set.
        pub(in crate::change_hub) fn under(&self, target: WatchTarget) -> Self {
            #[cfg(unix)]
            let link_id = symlink_identity(&target.path);
            Self {
                target,
                resolved: self.resolved.clone(),
                born: self.born,
                #[cfg(unix)]
                link_id,
                needs_rearm: self.needs_rearm,
                origin: self.origin,
            }
        }

        pub(in crate::change_hub) fn needs_rearm(&self) -> bool {
            self.needs_rearm
        }

        pub(in crate::change_hub) fn mark_needs_rearm(&mut self) {
            self.needs_rearm = true;
        }

        pub(in crate::change_hub) fn clear_needs_rearm(&mut self) {
            self.needs_rearm = false;
        }

        /// Whether two records name the SAME watch: the same mode, the same place, and the
        /// same object at that place.
        ///
        /// The object is the half a path comparison cannot see. A directory removed and
        /// recreated under one name resolves identically, so a re-arm matching on the path
        /// alone would carry the old record forward and leave the backend watching what is
        /// gone — the very case the periodic check has just detected, since the snapshot
        /// fingerprints birth time for exactly this reason.
        pub(in crate::change_hub) fn names_the_same_watch_as(&self, other: &ArmedTarget) -> bool {
            self.target.recursive == other.target.recursive
                && self.resolved == other.resolved
                && self.born == other.born
        }

        /// Whether the spelling still leads where this record says the registration went.
        ///
        /// Asked to decide whether a registration must be RE-POINTED, never to claim one. A
        /// record that answers `true` is not evidence that the backend still delivers from
        /// there: nothing re-arms a door between events, and a stale record allowed to claim
        /// coverage would suppress exactly the arm that would have made it true again.
        ///
        /// And a `false` is not grounds to FORGET the record either. A door whose target has
        /// stepped aside for a moment — a rebuild renaming a directory and putting it back —
        /// answers `false` while the link itself never changed and will never fire another
        /// event, so the record is the only thing left that can re-point it.
        pub(in crate::change_hub) fn still_leads_where_recorded(&self) -> bool {
            // The same PLACE and the same THING. A directory removed and recreated under
            // one name keeps the spelling while the registration stays on the object that
            // is gone, so comparing where the path leads would call a dead registration
            // live — and nothing else in the module would ever notice, because the link
            // itself never changed and fires no event.
            let same_link = {
                #[cfg(unix)]
                {
                    symlink_identity(&self.target.path) == self.link_id
                }
                #[cfg(not(unix))]
                {
                    true
                }
            };
            resolve_as_far_as_it_goes(&self.target.path) == self.resolved
                && birth_of(&self.resolved) == self.born
                && same_link
        }
    }
}

use arming::ArmedTarget;

/// The full watch-target set for a workspace: the drift-scan roots (recursive)
/// plus the workspace root itself, non-recursively, so config-file
/// creation/edit/atomic-replace is event-delivered even in a nested layout
/// where the workspace root is NOT a scan root. A non-recursive root already
/// covered by a recursive scan root is deduplicated at arm time.
#[cfg(test)]
pub(crate) fn watch_targets_for(workspace_root: &Path, scan_roots: &[PathBuf]) -> Vec<WatchTarget> {
    let auto_discover =
        crate::project::at(workspace_root).map_or(true, |p| p.auto_discovers_topology());
    watch_targets_for_scoped(workspace_root, scan_roots, &ExcludedPaths::default(), auto_discover)
}

pub(crate) fn watch_targets_for_scoped(
    workspace_root: &Path,
    scan_roots: &[PathBuf],
    exclusions: &ExcludedPaths,
    auto_discover_extensions: bool,
) -> Vec<WatchTarget> {
    let mut targets: Vec<WatchTarget> =
        scan_roots.iter().cloned().map(WatchTarget::recursive).collect();
    targets.push(WatchTarget { path: workspace_root.to_path_buf(), recursive: false });
    let mut push_nr_unique = |dir: PathBuf| {
        if !targets.iter().any(|t| t.path == dir) {
            targets.push(WatchTarget { path: dir, recursive: false });
        }
    };
    for dir in
        project_model::unnormalized_src_watch_dirs_scoped(workspace_root, scan_roots, exclusions)
    {
        push_nr_unique(dir);
    }
    if auto_discover_extensions {
        for dt_inf in
            project_model::edt_sibling_manifest_dirs_scoped(workspace_root, scan_roots, exclusions)
        {
            push_nr_unique(dt_inf);
        }
    }
    targets
}

/// What one `stat` of a watch target says about it, at three levels rather than two.
///
/// `Absent` is a PROVEN absence and nothing weaker: the same allow-list the workspace
/// walker uses (`project-model/src/workspace_walk.rs`), because a denied or interrupted
/// call describes a path that is still there, and calling it gone would re-arm the whole
/// tree twice — once on the failure, once on the recovery.
///
/// `Unknown` is that weaker case. It equals itself, so a persistent failure never reads
/// as movement, and it carries no canonical path, so such a target stays out of the
/// cover until a `stat` succeeds.
///
/// `created` is best-effort by nature: a filesystem without a birth time (NFSv3, some
/// FUSE mounts) reports none for every target, and there a root deleted and recreated at
/// the same path fingerprints identically, so an isolated one — no watched ancestor to
/// report its re-creation — stays uncovered until something re-arms. Nothing cheaper
/// answers better: the inode is reused across an immediate re-create on ext4, so it would
/// read as unchanged too. What remains is the consumers' own reconcile, one round later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Fingerprint {
    Absent,
    Unknown,
    Present {
        canonical: PathBuf,
        created: Option<SystemTime>,
        #[cfg(unix)]
        link_id: Option<(u64, u64)>,
    },
}

/// A link cycle belongs in `Absent` by the same argument as `NotADirectory`, but it
/// cannot be named: `ErrorKind::FilesystemLoop` is unstable on the toolchain this crate
/// builds with, and matching a raw errno would differ per platform. It therefore lands
/// in `Unknown`, which errs toward keeping the watch rather than dropping a live tree.
pub(super) fn target_cannot_exist(kind: std::io::ErrorKind) -> bool {
    matches!(kind, std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory)
}

/// Read one target's fingerprint. `previous` is consulted only for the `Unknown` case:
/// a target already described keeps its description, so a transient failure costs
/// nothing, while a target seen for the first time records `Unknown` as itself.
pub(super) fn fingerprint_of(path: &Path, previous: Option<&Fingerprint>) -> Fingerprint {
    match std::fs::metadata(path) {
        Ok(meta) => match path.canonicalize() {
            Ok(canonical) => Fingerprint::Present {
                canonical,
                created: meta.created().ok(),
                #[cfg(unix)]
                link_id: arming::symlink_identity(path),
            },
            Err(error) if target_cannot_exist(error.kind()) => Fingerprint::Absent,
            Err(_) => previous.cloned().unwrap_or(Fingerprint::Unknown),
        },
        Err(error) if target_cannot_exist(error.kind()) => Fingerprint::Absent,
        Err(_) => previous.cloned().unwrap_or(Fingerprint::Unknown),
    }
}

/// Fingerprints of every DECLARED target, keyed by its declared spelling.
pub(super) type Snapshot = HashMap<PathBuf, Fingerprint>;

/// Take a fresh snapshot, carrying each target's previous description into a failed
/// `stat` (see [`Fingerprint::Unknown`]). Targets that left the declared set are dropped;
/// new ones are described as they are now.
pub(super) fn snapshot_of(declared: &[WatchTarget], previous: &Snapshot) -> Snapshot {
    declared
        .iter()
        .map(|target| {
            let fingerprint = fingerprint_of(&target.path, previous.get(&target.path));
            (target.path.clone(), fingerprint)
        })
        .collect()
}

/// The minimal cover derived FROM A SNAPSHOT — never by canonicalizing again.
///
/// [`dedup_targets`] re-reads the filesystem and collapses every error to the raw path,
/// so a denied `stat` on a symlink's parent would swap that target's canonical path for
/// its declared one and read as a composition change: a full re-arm every tick for as
/// long as the failure lasts. The snapshot already holds the canonical paths, and a
/// target without one (absent or unknown) is simply not part of what can be watched.
pub(super) fn cover_from_snapshot(
    declared: &[WatchTarget],
    snapshot: &Snapshot,
) -> Vec<(WatchTarget, PathBuf)> {
    let mut pairs: Vec<(PathBuf, WatchTarget)> = declared
        .iter()
        .filter_map(|target| match snapshot.get(&target.path) {
            Some(Fingerprint::Present { canonical, .. }) => {
                Some((canonical.clone(), target.clone()))
            }
            _ => None,
        })
        .collect();
    pairs.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.recursive.cmp(&a.1.recursive)));
    pairs.dedup_by(|a, b| a.0 == b.0);

    let mut kept: Vec<(WatchTarget, PathBuf)> = Vec::new();
    for (canonical, target) in pairs {
        if kept.iter().any(|(k, kc)| k.recursive && canonical.starts_with(kc)) {
            continue;
        }
        kept.push((target, canonical));
    }
    kept
}

/// Has the watched world moved since `previous` was taken?
///
/// Two things count, and nothing else. The cover's MEMBERSHIP — compared by declared
/// spelling too, because collapsing canonical duplicates keeps one target and the winner
/// may swap from one alias to another with every fingerprint equal, leaving the watch on
/// a spelling the scope no longer knows. And a fingerprint change on a target that is IN
/// the cover: a target absorbed by a recursive ancestor does not reach `apply_rearm` at
/// all, so paying a full walk for its re-creation would buy nothing — notify re-arms
/// subdirectories of a recursive watch by itself.
pub(super) fn coverage_moved(
    declared: &[WatchTarget],
    previous: &Snapshot,
    current: &Snapshot,
) -> bool {
    let was = cover_from_snapshot(declared, previous);
    let now = cover_from_snapshot(declared, current);
    let key = |cover: &[(WatchTarget, PathBuf)]| -> Vec<(PathBuf, bool, PathBuf)> {
        let mut keys: Vec<(PathBuf, bool, PathBuf)> = cover
            .iter()
            .map(|(t, canonical)| (t.path.clone(), t.recursive, canonical.clone()))
            .collect();
        keys.sort();
        keys
    };
    if key(&was) != key(&now) {
        return true;
    }
    now.iter().any(|(target, _)| previous.get(&target.path) != current.get(&target.path))
}

/// Does the cover a declaration asks for differ from what the watcher actually holds?
///
/// Compared by DECLARED spelling: two aliases of one directory canonicalize the same, so
/// a cover that swapped one for the other is identical everywhere except here, while the
/// backend keeps reporting under the spelling it was armed with — the one the scope has
/// just stopped accepting. `armed` is the only record of that spelling.
///
/// Asked on a declaration and not on the tick: a declaration arrives once per rebuild,
/// whereas the tick runs on a period, and a target whose `watch` keeps failing would then
/// buy every consumer a full walk every period for as long as the obstacle lasts.
pub(super) fn cover_differs_from_armed(
    cover: &[(WatchTarget, PathBuf)],
    armed: &[ArmedTarget],
) -> bool {
    let mut wanted: Vec<(PathBuf, bool)> =
        cover.iter().map(|(t, _)| (t.path.clone(), t.recursive)).collect();
    // Declared entries alone: the question is whether the watch stands where the
    // declaration asks, and a watch no declaration names can never answer it either way.
    let mut held: Vec<(PathBuf, bool)> = armed
        .iter()
        .filter(|entry| entry.is_declared())
        .map(|entry| (entry.target().path.clone(), entry.target().recursive))
        .collect();
    wanted.sort();
    held.sort();
    wanted != held
}

/// The declared targets that exist and are not watched, with the canonical path the
/// cover ranks them by.
///
/// A target that is simply not there is NOT blind: nothing can watch what does not exist,
/// and its creation moves a fingerprint, which the periodic check already answers with a
/// full re-arm. Everything else declared and unwatched is, and it arrives two ways. Most
/// of it through the cover: the target the watcher refused — a permission on the target,
/// an exhausted inotify limit — which stats and canonicalizes perfectly while its subtree
/// goes unobserved. The rest never reaches the cover at all, because it cannot be
/// described: an unreadable PARENT denies every `stat` below it, and so does a symlink
/// cycle. Such a target is neither present nor absent, and reading blindness off the
/// cover alone would leave exactly it unreported, unwatched and never retried.
pub(super) fn blind_targets(
    declared: &[WatchTarget],
    snapshot: &Snapshot,
    armed: &[ArmedTarget],
) -> Vec<(WatchTarget, PathBuf)> {
    // Matched against the DECLARED entries, as is the absorption question below: a record
    // of a door is a statement about the moment it was armed and nothing ever re-reads it,
    // so letting one answer here would call a target covered on the strength of a watch
    // that may since have stopped reaching it. This asks whether the target the
    // declaration named is itself held; the absorption question — is some other declared
    // recursive watch already reaching it — is asked below.
    let mut blind: Vec<(WatchTarget, PathBuf)> = cover_from_snapshot(declared, snapshot)
        .into_iter()
        .filter(|(target, canonical)| {
            !armed.iter().filter(|entry| entry.is_declared()).any(|entry| {
                entry.target().recursive == target.recursive
                    && entry.resolved() == canonical.as_path()
            })
        })
        .collect();
    for target in declared {
        if !matches!(snapshot.get(&target.path), Some(Fingerprint::Unknown)) {
            continue;
        }
        // Matched by DECLARED spelling, the only handle an undescribable target has: it
        // has no canonical path to rank by, which is why the cover cannot hold it. The
        // second test is the absorption the cover would have applied — an armed recursive
        // ancestor watches it already, and calling it blind would degrade the hub for ever
        // over a subtree that is in fact covered.
        let covered = armed.iter().filter(|entry| entry.is_declared()).any(|entry| {
            entry.target().recursive == target.recursive && entry.target().path == target.path
        }) || an_armed_recursive_target_covers(armed, &target.path);
        if !covered {
            blind.push((target.clone(), target.path.clone()));
        }
    }
    blind
}

/// Re-derive the blind set and report it to consumers ON THE TRANSITION into blindness.
///
/// Called wherever the declaration or the armed set can have moved, which is what makes
/// membership an intersection with the CURRENT declaration rather than a growing list.
///
/// Reporting only the transition is what makes retrying affordable: every reconcile
/// request costs each consumer a full tree walk, so a target re-tried each period would
/// buy a walk each period for as long as the obstacle lasts — the precise cost the retry
/// exists to avoid. What the repeats do not report, the standing ill health derived from
/// the set says instead, and unlike a reconcile window it is not cleared by `drain`.
pub(super) fn refresh_blind_targets(
    inner: &Arc<HubInner>,
    declared: &[WatchTarget],
    snapshot: &Snapshot,
    armed: &[ArmedTarget],
) {
    let blind = blind_targets(declared, snapshot, armed);
    BlindPoll::retarget(inner, blind.iter().map(|(target, _)| target.clone()).collect());
    let (newly, cleared) = {
        let mut published = inner.blind_targets.lock().unwrap_or_else(PoisonError::into_inner);
        let newly = blind.iter().any(|(target, _)| !published.contains(&target.path));
        let cleared = !published.is_empty() && blind.is_empty();
        *published = blind.iter().map(|(target, _)| target.path.clone()).collect();
        (newly, cleared)
    };
    if newly {
        for (target, _) in &blind {
            tracing::warn!(root = ?target.path, "workspace change hub is not watching a declared root; changes under it are found by polling");
        }
        // Read first, announced after: the poll announces once every file of the newly blind
        // roots has been read once, so no consumer re-reads a root ahead of its baseline.
        if !BlindPoll::defer_reconcile(inner) {
            inner.lock_acc().enter_rescan(false, DegradeReason::RewatchFailed);
            inner.notify();
        }
    } else if cleared {
        // The TRANSITION out of blindness, not merely the absence of it: the obstacle this
        // pass announced has ended, and this is where that becomes knowable, since `drain`
        // closes a window from the consumer's side and a hub nobody has subscribed to has no
        // consumer's side. Read off the transition because `RewatchFailed` has a second
        // producer — a watch this module could not extend over a subtree an event revealed —
        // and a set that was never blind has ended no obstacle at all. A lost stream, an
        // overflow, a reconcile miss are other obstacles again, and a check that never read
        // them has no business answering for them.
        let mut acc = inner.lock_acc();
        if acc.degrade_reason == Some(DegradeReason::RewatchFailed) {
            acc.close_window_if_settled();
        }
    }
}

/// The path with every link resolved that CAN be resolved, keeping the rest as spelled.
///
/// A whole-path `canonicalize` answers all or nothing, and it answers nothing for
/// reasons that say nothing about where the path lies: the leaf does not exist yet (a
/// declared root created later, a config file about to be written), or a directory on
/// the way has been made unreadable. Every link ABOVE that point still resolves exactly
/// as it did, so falling straight back to the raw spelling throws away a resolution that
/// was available — and through a symlinked ancestor the raw spelling and the resolved
/// one are two different paths that no comparison will ever bring together.
///
/// Resolving the longest ancestor that still answers is also the stricter reading: a
/// missing leaf under a LINK inside a root lands where the link points, so a caller
/// asking "is this inside my root" gets the true answer instead of the one the spelling
/// suggests.
pub(crate) fn resolve_as_far_as_it_goes(path: &Path) -> PathBuf {
    if let Ok(canonical) = path.canonicalize() {
        return canonical;
    }
    let mut tail: Vec<&std::ffi::OsStr> = Vec::new();
    let mut current = path;
    while let (Some(parent), Some(name)) = (current.parent(), current.file_name()) {
        tail.push(name);
        if let Ok(mut resolved) = parent.canonicalize() {
            resolved.extend(tail.iter().rev());
            return resolved;
        }
        current = parent;
    }
    path.to_path_buf()
}

/// Reduce a set of watch targets to the minimal cover: drop any target nested under
/// a RECURSIVE target (a non-recursive ancestor covers only its direct children, so
/// it absorbs nothing), and collapse exact duplicates — a recursive duplicate wins
/// over a non-recursive one. Comparison is by the resolved path
/// ([`resolve_as_far_as_it_goes`], so a target that does not exist yet is still placed
/// against the tree it lies in); the RAW path is what gets watched, so event paths keep
/// the spelling consumers strip against (the search sink strips the non-canonical source
/// root). Returns each kept target with the resolved path used for the decision.
/// Whether two declarations name the same watch, whatever order they name it in.
///
/// A declaration is a SET: the graph and the diagnostics resident derive theirs from the same
/// project and can list the roots in different orders, and reading that as a different
/// declaration would cost a re-arm and a reconcile every time either of them rebuilt — for
/// ever, since neither order is the "right" one.
pub(super) fn same_declaration(left: &[WatchTarget], right: &[WatchTarget]) -> bool {
    let key = |targets: &[WatchTarget]| {
        let mut keys: Vec<(PathBuf, bool)> =
            targets.iter().map(|t| (t.path.clone(), t.recursive)).collect();
        keys.sort();
        keys.dedup();
        keys
    };
    key(left) == key(right)
}

pub(super) fn dedup_targets(targets: Vec<WatchTarget>) -> Vec<(WatchTarget, PathBuf)> {
    let mut pairs: Vec<(PathBuf, WatchTarget)> =
        targets.into_iter().map(|t| (resolve_as_far_as_it_goes(&t.path), t)).collect();
    // Parents sort before descendants; among equal canonicals the recursive one first.
    pairs.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.recursive.cmp(&a.1.recursive)));
    pairs.dedup_by(|a, b| a.0 == b.0);

    let mut kept: Vec<(WatchTarget, PathBuf)> = Vec::new();
    for (canonical, target) in pairs {
        if kept.iter().any(|(k, kc)| k.recursive && canonical.starts_with(kc)) {
            continue;
        }
        kept.push((target, canonical));
    }
    kept
}

/// Record a watch the backend has just taken, replacing whatever stood under the same
/// declared spelling.
///
/// One path is one registration, so it has to be one record. A door re-armed after it was
/// retargeted — a link removed and recreated elsewhere, a mount point replaced — arrives
/// here a second time, and appending would keep the abandoned resolution beside the true
/// one for the life of the daemon.
///
/// Same ORIGIN only. A declared record and a door can name one spelling at once — a
/// declared root that is itself a link, re-pointed while an event describes it — and a
/// door must never take a declaration's place: the declared entries are the whole of what
/// a declaration is compared against, and a set that had quietly demoted one would report
/// an armed root as unwatched.
pub(super) fn record_arm(armed: &mut Vec<ArmedTarget>, entry: ArmedTarget) {
    armed.retain(|standing| {
        standing.is_declared() != entry.is_declared()
            || standing.target().path != entry.target().path
    });
    armed.push(entry);
}
