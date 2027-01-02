use super::*;

/// Apply a declaration and report whether the hub covers it.
///
/// Three outcomes, and which one a declaration gets is decided HERE rather than by its
/// sender. A declaration equal to the one in force is answered from what the hub already
/// holds: nothing is armed, nothing is re-pictured, nothing is owed. One that moves no
/// coverage is recorded without a re-arm. Only a real move re-arms, and only then does a
/// consumer owe a reconcile.
///
/// The sender's belief about coverage is not trusted: it compared on ITS thread, and a
/// target absorbed by an ancestor at that moment can be standing on its own by the time
/// this runs. The snapshot is therefore taken FIRST — before the cover is recomputed — so a
/// retarget inside that window reads as movement instead of being recorded as the
/// starting state, and the decision to arm uses the same rule the tick uses.
pub(super) fn apply_declaration(
    inner: &Arc<HubInner>,
    watcher: &mut Watch,
    armed: &mut Vec<ArmedTarget>,
    declared: &mut Vec<WatchTarget>,
    snapshot: &mut Snapshot,
    targets: Vec<WatchTarget>,
) -> bool {
    let resolved = ResolvedTargets::here(targets);
    let resolved_complete = resolved.is_complete();
    let next = resolved.as_slice().to_vec();
    if same_declaration(&next, declared) {
        // The second barrier, and the one that holds even when a caller asks directly. The
        // first is `ensure_roots`, which does not send this message at all for a repeat.
        return declared_coverage(declared, resolved_complete, armed);
    }
    // Merged, not replaced: a drift that already happened to a surviving target must
    // survive this update, and a target seen for the first time gets described now.
    let current = snapshot_of(&next, snapshot);
    // Both movement checks read one declared set against two snapshots, so neither can see
    // the declaration itself hand the cover from one alias to another: that is what the
    // third asks, against the watch as it really stands.
    let moved = coverage_moved(declared, snapshot, &current)
        || coverage_moved(&next, snapshot, &current)
        || cover_differs_from_armed(&cover_from_snapshot(&next, &current), armed);
    *snapshot = current;
    *declared = next;
    inner.set_scope(inner.scope_from(&resolved));
    if moved {
        // Denies coverage on an unplaced target itself, so the branch below is the only
        // one left without that report.
        apply_rearm(inner, watcher, armed, resolved);
        inner.rearms.fetch_add(1, Ordering::Relaxed);
    } else {
        if !resolved.is_complete() || !declared_coverage(declared, true, armed) {
            // A declaration this pass did not arm in full — a target that could not be
            // placed, or one that names a directory which does not exist — silently narrows
            // what the hub can see, and the caller already counts the declaration as
            // delivered. So it is reported here, like at every other placement point, rather
            // than left to look like agreement.
            //
            // Reported on the CHANGE only: this branch is past the equality check above, so a
            // repeat of the same declaration says nothing a second time. That is the whole
            // difference between announcing a gap and re-announcing it on every rebuild.
            inner.note_unplaced_targets();
        }
        // Only on this branch, and only because nothing was armed on it: a scope can narrow
        // without the cover moving at all — a root carved back out of an exclusion is
        // absorbed by its recursive ancestor and never reaches the cover — and a door
        // inside what the scope has stopped walking is a registration nothing else will
        // ever drop. On the other branch `apply_rearm` has already done it, and doing it
        // again there would put an unwatch AFTER the defensive pass, which on inotify
        // strips exactly what that pass had just restored.
        let dropped = drop_doors_the_scope_stopped_reaching(watcher, armed, &inner.scope());
        // And its own defensive pass, because this branch has no other. A recursive unwatch
        // takes the registrations beneath it by SPELLING on inotify, and a declared root can
        // be spelled under a door while resolving somewhere else entirely — which is exactly
        // why it stands as a registration of its own instead of being absorbed. Its record
        // survives the strip, so nothing downstream would ever notice: the blind set reads
        // the set, not the backend.
        if !dropped.is_empty() && a_kept_target_must_be_re_armed() {
            let mut lost: Vec<PathBuf> = Vec::new();
            let mut restored: Vec<ArmedTarget> = Vec::with_capacity(armed.len());
            for entry in armed.drain(..) {
                if !entry.is_declared() {
                    restored.push(entry);
                    continue;
                }
                match watcher.arm(&entry.target().path, entry.target().mode()) {
                    Ok(()) => restored.push(entry),
                    // DROPPED on failure, exactly as the same pass drops one in
                    // `apply_rearm`: the set is read as "already covered", so a record left
                    // over a watch that may be gone keeps the blind set silent and the retry
                    // away for ever. Dropping it is what lets the refresh below report the
                    // root and the periodic check put it back.
                    Err(error) => {
                        tracing::warn!(root = ?entry.target().path, "workspace change hub lost a root while restoring it after dropping a watch above it: {error}");
                        // And the registration goes with the record (github#185), once the
                        // pass knows what it ends with — the twin of `apply_rearm`'s drop.
                        lost.push(entry.target().path.clone());
                    }
                }
            }
            unwatch_the_lost(watcher, &lost);
            *armed = restored;
            // Republished because the set changed here: `ensure_roots` compares the live
            // list against what it is about to declare, and a root left in it after its
            // record was dropped would answer the next identical declaration "already
            // covered" over a subtree nothing is watching.
            inner.publish_watched_roots(armed);
        }
        let discovered = discover_doors_from_declared(inner, watcher, armed, declared, false);
        if !dropped.is_empty() || discovered {
            // The unwatch above took whatever lay beneath it and the pass put it back, or
            // newly uncovered carved-out roots gained symlink doors that were previously
            // unwatched — owed to listeners like any re-arm.
            inner.lock_acc().enter_rescan_for_listeners(DegradeReason::Rearmed);
            inner.notify();
        }
    }
    // On BOTH branches. A declaration that re-arms nothing is exactly how a blind target
    // leaves the set: outside the cover, so dropping it moves no coverage at all, and a
    // set reconciled only inside `apply_rearm` would hold ill health over it forever.
    refresh_blind_targets(inner, declared, snapshot, armed);
    // Only now, and only by the thread: from here an identical declaration is answered
    // without a message. Recorded after the arming above, so a repeat can never be answered
    // "already declared" over a set this pass has not finished placing.
    inner.accept_declaration(declared);
    // Read off the declaration as it now stands: `apply_rearm` consumed the resolved set, and
    // re-resolving here would answer about a tree that may have moved since.
    declared_coverage(declared, resolved_complete, armed)
}

/// Take a new `[source].exclude` and re-place every registration under it.
///
/// The declared set does not move, so nothing in [`apply_declaration`] would re-arm it,
/// yet the coverage it stands for has: a recursive watch that was fine may now reach
/// an exclusion, and a narrowed one may no longer need to be. Every standing registration
/// is dropped and placed again through the backend door, which narrows by the new list;
/// a watch no declaration names is kept only while the new scope still walks it. The
/// window between the two is owed to the listeners like any re-arm.
pub(super) fn apply_rescope(
    inner: &Arc<HubInner>,
    watcher: &mut Watch,
    armed: &mut Vec<ArmedTarget>,
    declared: &[WatchTarget],
    snapshot: &Snapshot,
    user_excluded: ExcludedPaths,
) -> bool {
    *inner.user_excluded.write().unwrap_or_else(PoisonError::into_inner) = user_excluded;
    let resolved = ResolvedTargets::here(declared.to_vec());
    let placed = resolved.is_complete();
    let scope = inner.scope_from(&resolved);
    inner.set_scope(scope.clone());
    for entry in armed.iter() {
        if let Err(error) = watcher.disarm(&entry.target().path) {
            tracing::debug!(root = ?entry.target().path, "workspace change hub unwatch on rescope: {error}");
        }
    }
    // Arm declared targets before incidental doors so a non-recursive declared watch on
    // a symlink door never overwrites a co-located recursive door watch.
    let (declared_entries, door_entries): (Vec<_>, Vec<_>) =
        armed.drain(..).partition(ArmedTarget::is_declared);
    let mut kept: Vec<ArmedTarget> =
        Vec::with_capacity(declared_entries.len() + door_entries.len());
    for mut entry in declared_entries.into_iter().chain(door_entries) {
        if !entry.is_declared() {
            if !the_scope_still_reaches(&scope, &entry) {
                continue;
            }
            let current_resolved = resolve_as_far_as_it_goes(&entry.target().path);
            if !current_resolved.is_dir()
                || scope.is_excluded(entry.resolved())
                || scope.is_excluded(&current_resolved)
                || scope.paths.exclusions().is_excluded_resolved(&entry.target().path)
            {
                // All watches were disarmed above; mark the skipped door `needs_rearm` so
                // the next tick re-arms it if it returns to its previous in-scope target
                // (or clears `needs_rearm` with the updated resolved path if still excluded).
                entry.mark_needs_rearm();
                kept.push(entry);
                continue;
            }
        }
        match watcher.arm(&entry.target().path, entry.target().mode()) {
            Ok(()) => {
                entry.clear_needs_rearm();
                kept.push(entry);
            }
            Err(error) => {
                tracing::warn!(root = ?entry.target().path, "workspace change hub lost a watch on rescope: {error}");
                if !entry.is_declared() {
                    entry.mark_needs_rearm();
                    kept.push(entry);
                    inner.note_rewatch_failed(&kept.last().unwrap().target().path, &error);
                }
            }
        }
    }
    *armed = kept;
    inner.watches_reconcile_needed.store(false, Ordering::Release);
    discover_doors_from_declared(inner, watcher, armed, declared, true);
    inner.publish_watched_roots(armed);
    refresh_blind_targets(inner, declared, snapshot, armed);
    inner.lock_acc().enter_rescan_for_listeners(DegradeReason::Rearmed);
    inner.notify();
    declared_coverage(declared, placed, armed)
}

/// Whether every declared target is placed and armed. The same question `ensure_roots` asks
/// of the published list, asked here against the live one.
pub(super) fn declared_coverage(
    declared: &[WatchTarget],
    placed: bool,
    armed: &[ArmedTarget],
) -> bool {
    if !placed {
        return false;
    }
    dedup_targets(declared.to_vec()).into_iter().all(|(target, canonical)| {
        armed.iter().any(|entry| {
            entry.is_declared()
                && entry.resolved() == canonical
                && entry.target().recursive == target.recursive
        })
    })
}

/// Drop every watch no declaration names whose SPELLING (or an incidental ancestor
/// spelling) has gone from disk, and say whether any went.
///
/// A door is reached only through its own spelling: no declaration names it, and a re-arm
/// builds only from what is declared. Once the link itself is gone nothing will ever
/// deliver an event under it again, so the registration it left behind is one only this can
/// name — and a link put back in its place fires a create, which arms and records it
/// afresh. Dropping incidental descendants of a provably absent root ensures removing a
/// whole nested subtree (`rm -rf`) releases every record beneath it too.
///
/// ABSENCE is the test, deliberately, and not where the spelling leads. A door whose tree
/// merely moved out from under it is still a door: forgetting it there would leave nothing
/// able to name that registration when the tree came back, and no event would ever say so,
/// because the link itself never changed.
pub(super) fn drop_doors_that_are_gone(watcher: &mut Watch, armed: &mut Vec<ArmedTarget>) -> bool {
    let gone_roots: Vec<PathBuf> = armed
        .iter()
        .filter(|entry| !entry.is_declared() && the_spelling_is_gone(&entry.target().path))
        .map(|entry| entry.target().path.clone())
        .collect();
    if gone_roots.is_empty() {
        return false;
    }
    let mut gone: Vec<PathBuf> = Vec::new();
    armed.retain(|entry| {
        if entry.is_declared()
            || !gone_roots.iter().any(|root| entry.target().path.starts_with(root))
        {
            return true;
        }
        gone.push(entry.target().path.clone());
        false
    });
    for path in &gone {
        if let Err(error) = watcher.disarm(path) {
            tracing::debug!(root = ?path, "workspace change hub unwatch of a watch whose path is gone: {error}");
        }
    }
    !gone.is_empty()
}

/// Re-point every watch no declaration names whose door no longer leads where its record
/// says, or whose previous arm failed and needs a retry.
///
/// The registration stands on what the door reached when it was armed. A link re-pointed
/// with nothing to say so, or a target removed and recreated under one name, leaves it there
/// while the door leads somewhere else — and nothing else would ever notice, because no
/// declaration names a door and a link that merely stands there fires no event. This is the
/// only pass that can put it right.
///
/// A door leading NOWHERE is left exactly as it stands: the arm would fail, and the record
/// is both the only handle to the registration and the only thing that will notice when the
/// tree comes back.
pub(super) fn rearm_doors_that_moved(
    inner: &HubInner,
    watcher: &mut Watch,
    armed: &mut Vec<ArmedTarget>,
    declared: &[WatchTarget],
) {
    let moved: Vec<WatchTarget> = armed
        .iter()
        .filter(|entry| {
            !entry.is_declared() && (entry.needs_rearm() || !entry.still_leads_where_recorded())
        })
        .map(|entry| entry.target().clone())
        .collect();
    if moved.is_empty() {
        return;
    }
    let fresh_scope = inner.scope_from(&ResolvedTargets::here(declared.to_vec()));
    let mut rearmed_any = false;
    for target in &moved {
        if let Err(error) = watcher.disarm(&target.path) {
            tracing::debug!(root = ?target.path, "workspace change hub unwatch of a door being re-pointed: {error}");
        }
        // The record stays across the attempt, for the reason the event branch keeps it:
        // stale is what makes the next check try again, and a successful arm replaces it.
        let candidate = ArmedTarget::arming(target.clone(), ArmOrigin::Incidental);
        if !candidate.resolved().is_dir()
            || fresh_scope.is_excluded(candidate.resolved())
            || fresh_scope.paths.exclusions().is_excluded_resolved(&target.path)
        {
            // The door leads nowhere a watch may be placed — a dangling link, a file, or
            // an excluded directory. The old registration is dropped all the same, and the
            // RECORD stays describing where the door currently leads so the next check
            // notices and re-arms the moment it moves back to an in-scope directory.
            record_arm(armed, candidate);
            inner.note_arming_window(&target.path);
            rearmed_any = true;
            continue;
        }
        match watcher.arm(&target.path, target.mode()) {
            Ok(()) => {
                record_arm(armed, candidate);
                restore_watches_beneath(inner, watcher, armed, &target.path);
                if target.recursive {
                    arm_discovered_doors(inner, watcher, armed, &target.path, &fresh_scope, false);
                    rearmed_any = true;
                }
                // Noted AFTER both the door and any nested doors discovered beneath it are
                // armed, so a consumer scanning on `rescan_required` cannot miss writes
                // landing while those watches were being placed.
                inner.note_arming_window(&target.path);
            }
            Err(error) => {
                for entry in armed.iter_mut() {
                    if !entry.is_declared() && entry.target().path == target.path {
                        entry.mark_needs_rearm();
                    }
                }
                // The arm that would have re-walked what lies under this spelling is the one
                // that failed, so nothing else will put back what the unwatch took from
                // beneath it.
                restore_watches_beneath(inner, watcher, armed, &target.path);
                // Logged, not reported. The transition into this state was reported once
                // already, where the door first failed to move; repeating it every period
                // would buy every consumer a full walk each period for as long as the
                // obstacle lasts — the precise cost `refresh_blind_targets` refuses for the
                // same reason. The record stays, so the next check tries again.
                tracing::debug!(root = ?target.path, "workspace change hub still cannot re-point a watch no declaration names: {error}");
            }
        }
    }
    if rearmed_any && discover_doors_from_declared(inner, watcher, armed, declared, true) {
        // A re-pointed intermediate door may have revealed a declared root nested behind
        // an intermediate excluded layer (e.g. `ws/link/layer/ext` inside `ws/cache`).
        inner.note_arming_window(Path::new(""));
    }
}

/// Place again every watch recorded UNDER a path that was just replaced or unwatched.
///
/// On Linux/Android, notify 9's `IN_MOVED_TO` / `IN_DELETE` handling calls
/// `remove_watch(path, true)`, removing explicit descendant watches beneath the replaced
/// ancestor even though explicit `unwatch` preserves them. Declared records that fail to
/// restore are dropped so `retry_blind_targets` recovers them; incidental doors stay
/// recorded with `needs_rearm` so `rearm_doors_that_moved` retries them once their target
/// returns.
pub(super) fn restore_watches_beneath(
    inner: &HubInner,
    watcher: &mut Watch,
    armed: &mut Vec<ArmedTarget>,
    dropped: &Path,
) {
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = (inner, watcher, armed, dropped);
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let mut lost_declared: Vec<PathBuf> = Vec::new();
        for entry in armed.iter_mut() {
            let path = entry.target().path.clone();
            if path == dropped || !path.starts_with(dropped) {
                continue;
            }
            if let Err(error) = watcher.arm(&path, entry.target().mode()) {
                tracing::warn!(root = ?path, "workspace change hub lost a watch that lay under one it dropped: {error}");
                if entry.is_declared() {
                    lost_declared.push(path);
                } else {
                    entry.mark_needs_rearm();
                }
            } else {
                entry.clear_needs_rearm();
            }
        }
        if lost_declared.is_empty() {
            return;
        }
        armed
            .retain(|entry| !(entry.is_declared() && lost_declared.contains(&entry.target().path)));
        // Republished because the set changed: `ensure_roots` compares the live list against
        // what it is about to declare, and a root left in it after its record was dropped would
        // answer the next identical declaration "already covered" over a subtree nothing is
        // watching.
        inner.publish_watched_roots(armed);
    }
}

/// Where a spelling itself lies, with the leaf left as written.
///
/// Not where it LEADS. A door is a link, and following it answers with the tree behind it;
/// what is asked here is whether the door itself is still inside a declared tree. A root
/// re-declared under an equivalent spelling — another link to the same directory — moves
/// that answer only when it is read physically, and a door judged on the dropped spelling
/// alone is dropped with it while the tree behind it stays perfectly reachable and
/// perfectly unwatched.
pub(super) fn where_the_spelling_lies(path: &Path) -> PathBuf {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => resolve_as_far_as_it_goes(parent).join(name),
        _ => resolve_as_far_as_it_goes(path),
    }
}

/// Whether the scope still leads to a watch no declaration names, and the watch is still
/// nameable at all.
///
/// Two questions, and NOT a third. Where the spelling now leads is deliberately not asked:
/// a door whose target has stepped aside for a moment — a rebuild renaming a directory and
/// putting it back — would answer no, and dropping it there destroys the only record able to
/// re-point it, while the link itself never changed and will never fire another event. That
/// state is the periodic check's to mend, and it mends it by re-pointing rather than by
/// forgetting. What a re-arm does own is the spelling that is GONE: nothing will ever
/// deliver under it again, so the registration behind it is one only this can still name.
pub(super) fn the_scope_still_reaches(scope: &Scope, entry: &ArmedTarget) -> bool {
    let path = &entry.target().path;
    if the_spelling_is_gone(path) {
        return false;
    }
    if scope.may_walk(path) || scope.may_walk(&where_the_spelling_lies(path)) {
        return true;
    }
    // Non-recursive incidental watches are placed outside recursive scan roots for
    // stepwise EDT sibling/config discovery (up to 4 levels under a sibling parent, or
    // `<config_dir>/src`); keep them while their owning parent remains in scope.
    if !entry.target().recursive && !scope.is_excluded(path) {
        let under_sibling_parent = path
            .ancestors()
            .skip(1)
            .take(4)
            .any(|ancestor| scope.sibling_parents.iter().any(|sp| sp.is(ancestor)));
        let under_config_dir =
            path.parent().is_some_and(|parent| scope.config_dirs.iter().any(|cfg| cfg.is(parent)));
        return under_sibling_parent || under_config_dir;
    }
    false
}

/// Whether a path is PROVABLY absent, as against merely impossible to look at.
///
/// A parent made unsearchable for a moment answers `PermissionDenied`, and taking that for a
/// removal would drop the only handle to a live registration over a link that never changed
/// — after which no event would ever say so. The distinction `fingerprint_of` draws, for the
/// same reason.
pub(super) fn the_spelling_is_gone(path: &Path) -> bool {
    // And the absence has to be about THIS spelling. A `NotFound` on a nested path proves
    // only that something on the way is missing — an ancestor link whose target has stepped
    // aside answers exactly that — and forgetting the record there destroys the only thing
    // able to re-point it once the way back opens. So the parent must be reachable, THROUGH
    // its links, before the leaf's absence means anything.
    let reached = path.parent().is_some_and(|parent| parent.metadata().is_ok());
    reached && path.symlink_metadata().is_err_and(|error| target_cannot_exist(error.kind()))
}

/// Drop every watch no declaration names that the scope has stopped reaching, and hand
/// each one to `unwatch`. Gives back what it dropped.
///
/// A door lives on two conditions, and losing either ends it: the scope must still walk the
/// spelling — that is what a declaration reaching a door means — and the spelling must still
/// be there at all, because nothing will ever deliver under one that is gone. Where the
/// spelling now LEADS is deliberately not among them; [`the_scope_still_reaches`] says why,
/// and the periodic check is what mends that state, by re-pointing rather than forgetting.
pub(super) fn drop_doors_the_scope_stopped_reaching(
    watcher: &mut Watch,
    armed: &mut Vec<ArmedTarget>,
    scope: &Scope,
) -> Vec<PathBuf> {
    let mut dropped: Vec<PathBuf> = Vec::new();
    armed.retain(|entry| {
        if entry.is_declared() || the_scope_still_reaches(scope, entry) {
            return true;
        }
        dropped.push(entry.target().path.clone());
        false
    });
    for path in &dropped {
        if let Err(error) = watcher.disarm(path) {
            tracing::debug!(root = ?path, "workspace change hub unwatch of a watch no declaration names: {error}");
        }
    }
    dropped
}

/// Whether a target the watcher IS holding recursively already reaches `path`.
///
/// One implementation, because two callers ask it and they must not answer differently:
/// the blind set decides whether a declared target it cannot describe is nonetheless
/// being watched, and the re-watch decides whether a directory that just appeared needs
/// arming at all. The same armed set, the same question — and a disagreement would mean
/// one of them reporting a subtree as unwatched while the other declines to watch it.
///
/// Asked of where the two paths LIE, not of how they are written. A recursive watch
/// covers a file-system subtree, and neither backend follows links out of it: a symlink
/// (or a mount point) created inside a watched root is a door into another tree, and
/// everything behind it is unwatched however plainly the spelling reads as "inside".
/// Measured, not assumed — a write in the target of such a link is delivered only once
/// the link itself has been armed. Resolving the candidate first is also what makes the
/// two spellings of the root a non-question: a path written through the root's declared
/// name resolves to the same place as one written through its resolved name.
///
/// The root's side is the resolution CAPTURED AT WATCH TIME and is never re-derived: a
/// root retargeted since then no longer matches, which is the conservative answer —
/// coverage it has actually lost is not claimed.
///
/// Read off the DECLARED watches only. A declared target's resolution is policed: the
/// periodic check re-fingerprints the declaration and re-arms the whole set the moment it
/// moves, so a record of one is a statement about now. Nothing polices a door — no
/// declaration names it, and a symlink that merely stands there fires no event — so a
/// record of one is a statement about the moment it was armed and may since have become
/// false. Letting that answer here would suppress exactly the arm that would have made it
/// true again: the cost of arming a tree twice is one stream swap, the cost of not arming
/// it is every change in it, for ever.
pub(super) fn an_armed_recursive_target_covers(armed: &[ArmedTarget], path: &Path) -> bool {
    an_armed_recursive_watch_reaches(armed, &resolve_as_far_as_it_goes(path))
}

/// The same question asked of a path already placed, for the caller that has the
/// resolution in hand and must not read it a second time.
pub(super) fn an_armed_recursive_watch_reaches(armed: &[ArmedTarget], lies_at: &Path) -> bool {
    armed.iter().any(|entry| {
        entry.is_declared() && entry.target().recursive && lies_at.starts_with(entry.resolved())
    })
}

/// Whether arming a path costs the stream that was already running, and therefore owes a
/// rescan debt on platforms where `watch` restarts the event stream.
///
/// FSEvents: yes. `fsevent::watch_inner` stops the running stream, rebuilds it over the
/// widened path list and starts the new one from `kFSEventStreamEventIdSinceNow`, so every
/// change ANYWHERE in the watched tree between the stop and the start is dropped and never
/// reported again. Nobody can name what was lost — that is what makes it a window and not
/// an event — so the only honest answer is the one a reconcile gives.
///
/// inotify: no. A registration is added beside the ones already in place; nothing is torn
/// down and nothing is lost. Owing a reconcile here would cost every consumer a full tree
/// walk for each of the thousands of directories a checkout creates, to describe a window
/// that never existed.
#[cfg(target_os = "macos")]
pub(super) fn arming_restarts_the_stream() -> bool {
    true
}

#[cfg(not(target_os = "macos"))]
pub(super) fn arming_restarts_the_stream() -> bool {
    false
}

/// Whether handing a path to `unwatch` costs the stream that was already running.
///
/// The same mechanics as [`arming_restarts_the_stream`] read from the other end.
///
/// FSEvents: yes — `fsevent::unwatch_inner` stops the stream, rebuilds it over the narrowed
/// path list and starts the new one from "now", so removing one path costs everything that
/// happened anywhere in the tree during the swap.
///
/// inotify: no. `remove_watch` drops the descriptors whose stored path begins with the one
/// given and touches nothing else — and every one of those was reachable only through the
/// path just removed. Nothing that is still reachable was lost, so charging a reconcile
/// there would turn an ordinary symlink churn into a full workspace walk for every
/// consumer.
#[cfg(target_os = "macos")]
pub(super) fn unwatching_restarts_the_stream() -> bool {
    true
}

#[cfg(not(target_os = "macos"))]
pub(super) fn unwatching_restarts_the_stream() -> bool {
    false
}

/// Whether a target the watcher is ALREADY holding, and which stays in the set, has to
/// be armed a second time after obsolete targets were unwatched.
/// Whether surviving targets must be defensively re-armed after an obsolete root is
/// unwatched on this platform.
///
/// inotify: yes. Registrations are per directory, and a recursive `unwatch` of an
/// obsolete root that overlapped a kept one strips the kept target's descendants along
/// with its own. Arming it again re-registers exactly what was taken, and costs nothing
/// but the walk — no other registration is disturbed.
///
/// FSEvents: no, and it is not merely wasted. There is nothing to restore — an unwatch
/// removes one path from the stream's list and leaves the rest of the subtree covered —
/// while the arm itself rebuilds the whole stream from "now", so every change in the
/// tree during the swap is lost. Measured on a re-arm onto an UNCHANGED set, where this
/// pass is the only watcher call made at all: a directory removed alongside it went
/// undelivered in roughly one run in twelve, with nothing delivered in its place. A
/// re-arm is asked for after every rebuild, so this is a blind window on a schedule.
#[cfg(target_os = "macos")]
pub(super) fn a_kept_target_must_be_re_armed() -> bool {
    false
}

#[cfg(not(target_os = "macos"))]
pub(super) fn a_kept_target_must_be_re_armed() -> bool {
    true
}

/// Unwatch every path in `lost` — records a pass dropped after a refused arm.
///
/// In notify 9 explicit `unwatch` preserves child user watches on every backend, so
/// disarming a lost root never strips staying records beneath it.
pub(super) fn unwatch_the_lost(watcher: &mut Watch, lost: &[PathBuf]) {
    for path in lost {
        if let Err(error) = watcher.disarm(path) {
            tracing::debug!(root = ?path, "workspace change hub unwatch of a lost root: {error}");
        }
    }
}

/// Re-point the watch set at `new_targets`, on the hub thread. Additions are armed
/// BEFORE obsolete targets are unwatched, so a subtree present in both sets has no
/// unwatched window; every surviving target is then defensively re-armed, because a
/// recursive `unwatch` of an overlapping old root can deregister a kept target's
/// descendants on inotify. Comparison uses each armed target's canonical path
/// CAPTURED AT WATCH TIME — a symlink retargeted since then must read as "not
/// covered" and be re-armed, not silently claimed. Every cursor is then flagged to
/// rescan once: anything a consumer derived under the old set predates the new
/// targets' coverage, and events inside a newly-added root from before its arm were
/// never delivered. A watch no declaration names — a door an event revealed — is neither
/// re-armed nor disarmed with the declared targets: it is kept while the new scope still
/// walks it and dropped when it does not. Returns whether EVERY desired target is armed
/// afterwards.
pub(super) fn apply_rearm(
    inner: &HubInner,
    watcher: &mut Watch,
    armed: &mut Vec<ArmedTarget>,
    new_targets: ResolvedTargets,
) -> bool {
    // Scope follows the DESIRED set, before de-duplication: a target absorbed by a
    // recursive ancestor is still part of what the hub watches for.
    //
    // Taking targets already placed, rather than placing them here, is what keeps the
    // caller's snapshot and the armed watch describing one tree.
    // A target that could not be placed is absent from the desired set, so the
    // arming loop below has nothing to fail on: coverage has to be denied here or
    // the caller would read a silent drop as success.
    let mut full_coverage = new_targets.is_complete();
    if !full_coverage {
        inner.note_unplaced_targets();
    }
    // Taken once and used twice: the scope the events are filtered by, and the same
    // question asked of the watches no declaration names — a door is kept exactly while
    // the new declaration still leads to it.
    let scope = inner.scope_from(&new_targets);
    inner.set_scope(scope.clone());
    let declared_targets = new_targets.as_slice().to_vec();
    let desired = dedup_targets(new_targets.into_inner());
    // Spellings this pass has already handed to `unwatch`, before placing the new
    // registration under them. The obsolete loop below matches the same records — their
    // resolutions differ, which is what made them retargets — and unwatching a second time
    // would take away the registration this pass has just placed.
    let mut retargeted: Vec<PathBuf> = Vec::new();
    let held = |list: &[ArmedTarget], wanted: &ArmedTarget| {
        list.iter().any(|entry| entry.is_declared() && entry.names_the_same_watch_as(wanted))
    };

    // Spellings the defensive pass must place again — which is not quite "the spellings this
    // pass unwatched", and the difference is deliberate. The retarget and alias branches
    // unwatch one spelling meaning the watch to end up under ANOTHER, so it is the
    // destination that goes in here; the obsolete loop unwatches and means it, so what it
    // records is its own. What every entry has in common is the only thing the pass asks:
    // this spelling needs a watch and may not have one.
    let mut needs_placing: Vec<PathBuf> = Vec::new();
    let mut next_armed: Vec<ArmedTarget> = Vec::new();
    for (target, _) in &desired {
        let candidate = ArmedTarget::arming(target.clone(), ArmOrigin::Declared);
        if let Some(standing) = armed
            .iter()
            .find(|entry| entry.is_declared() && entry.names_the_same_watch_as(&candidate))
        {
            // The RESOLUTION is carried as it stands — it was captured when the backend
            // took the watch, and re-deriving it here would swap that fact for a fresh
            // reading of a tree that may have moved since. The SPELLING is the declaration's
            // (see [`ArmedTarget::under`]): the match was made on the resolution, so this is
            // the same watch named a second way, and the name has to be the one the scope
            // now accepts.
            if standing.target().path != target.path {
                // The record moves to the declaration's spelling while the registration it
                // names stands under the one it came from, so the new spelling is marked for
                // the defensive pass: the watch has to end up under the name the record now
                // claims, not under one nothing will ever look for again.
                needs_placing.push(target.path.clone());
                // And the registration under the OLD spelling has to go — the backend is
                // keyed by the path it was given, so left in place it would hold the dropped
                // alias for the life of the process, and a run of alias swaps would pile up
                // one per swap. Unless the declaration still NAMES that spelling: then
                // another target in this same pass owns it, and unwatching here would take
                // away exactly what that one placed.
                if !desired.iter().any(|(other, _)| other.path == standing.target().path) {
                    if let Err(error) = watcher.disarm(&standing.target().path) {
                        tracing::debug!(root = ?standing.target().path, "workspace change hub unwatch of an alias the declaration dropped: {error}");
                    }
                }
            }
            next_armed.push(standing.under(target.clone()));
            continue;
        }
        // The spelling is held, but not by the same watch: a RETARGET, not an addition, and
        // this is the last moment anything can name what it used to hold — the same path
        // over a new object takes a new inotify descriptor while `notify` keys its own map
        // by path and forgets the old one. Arming additions before removals exists to spare
        // a subtree that is in BOTH sets an unwatched window, and a retarget is in neither:
        // the tree it used to reach has left the set.
        if armed.iter().any(|entry| entry.is_declared() && entry.target().path == target.path) {
            if let Err(error) = watcher.disarm(&target.path) {
                tracing::debug!(root = ?target.path, "workspace change hub unwatch of a root being retargeted: {error}");
            }
            retargeted.push(target.path.clone());
        }
        match watcher.arm(&candidate.target().path, candidate.target().mode()) {
            Ok(()) => {
                tracing::info!(root = ?target.path, recursive = target.recursive, "workspace change hub watching root (re-arm)");
                next_armed.push(candidate);
            }
            Err(error) => {
                tracing::warn!(root = ?target.path, "workspace change hub failed to watch new root: {error}");
                full_coverage = false;
            }
        }
    }
    // Which DECLARED spellings were handed to `unwatch`, not merely which targets left.
    // The backend is keyed by the path it was given, and one path can be both obsolete and
    // kept at once: a symlinked root retargeted in place keeps its spelling while its
    // resolution moves, so it enters the loop above as a new target (a different canonical)
    // and this one as an obsolete entry (the old canonical) — and the unwatch here takes
    // away the watch that was just armed. Whatever the re-arm policy below, such a target
    // has to be armed again.
    for entry in armed.iter().filter(|entry| entry.is_declared()) {
        if retargeted.contains(&entry.target().path) {
            continue;
        }
        if !held(&next_armed, entry) {
            if let Err(error) = watcher.disarm(&entry.target().path) {
                tracing::debug!(root = ?entry.target().path, "workspace change hub unwatch on re-arm: {error}");
            }
            needs_placing.push(entry.target().path.clone());
        }
    }
    // A watch no declaration names cannot be re-armed from a declared set, and nothing
    // will name it again until an event happens to reveal the same door a second time —
    // which a door that merely stands there never does. So taking it away alongside the
    // obsolete targets would blind the subtree behind it for as long as the daemon runs.
    // It is kept exactly while the NEW scope still walks the path it was armed on, the
    // condition that put it there, and dropped the moment that stops holding, so the
    // registration cannot outlive the topology that justified it either.
    //
    // Decided HERE, among the other unwatches and before the defensive pass below, not
    // after it: a recursive unwatch strips descendant registrations on inotify, so a door
    // dropped after the re-arm would take a kept target that lies behind it with it and
    // leave `armed` claiming a root nothing watches.
    let mut doors: Vec<ArmedTarget> = Vec::new();
    for entry in armed.iter().filter(|entry| !entry.is_declared()) {
        // A spelling the declaration now HOLDS is the declaration's: keeping the door
        // beside it would leave two records over one registration. Read off `next_armed`
        // and not off the desired set — a declared arm that failed placed nothing, and
        // dropping the door on the strength of an intention would leave its registration
        // standing with no record left to name it by.
        if next_armed.iter().any(|held| held.target().path == entry.target().path) {
            continue;
        }
        // Two questions, and the lexical one alone is not enough — see
        // [`the_scope_still_reaches`], which also names the third question this deliberately
        // does not ask and what asking it would cost.
        if the_scope_still_reaches(&scope, entry) {
            doors.push(entry.clone());
            continue;
        }
        if let Err(error) = watcher.disarm(&entry.target().path) {
            tracing::debug!(root = ?entry.target().path, "workspace change hub unwatch of a watch no declaration names: {error}");
        }
        needs_placing.push(entry.target().path.clone());
    }
    // Defensive re-arm of every kept target: on inotify a recursive unwatch of an
    // overlapping obsolete root strips descendant registrations, including a kept
    // target's. Re-watching an already-watched path is idempotent there, and it restores
    // exactly what the unwatch above may have taken away.
    //
    // A target that fails here is DROPPED, exactly as one that fails the first pass:
    // `armed` is what every later decision reads as "already covered", so leaving it
    // there would make the next request for the same set find coverage equal and answer
    // yes over a subtree nothing is watching. Dropping a target whose watch may in fact
    // still stand costs one retry; keeping one that does not costs the events.
    let mut lost: Vec<PathBuf> = Vec::new();
    let mut kept: Vec<ArmedTarget> = Vec::with_capacity(next_armed.len() + doors.len());
    for entry in next_armed {
        if !a_kept_target_must_be_re_armed()
            && !needs_placing.contains(&entry.target().path)
            && !watcher.is_narrowed(&entry.target().path)
        {
            kept.push(entry);
            continue;
        }
        match watcher.arm(&entry.target().path, entry.target().mode()) {
            Ok(()) => kept.push(entry),
            Err(error) => {
                tracing::warn!(root = ?entry.target().path, "workspace change hub lost a kept root on re-arm: {error}");
                // The record is being dropped, so the registration goes with it once the
                // pass knows what it ends with ([`unwatch_the_lost`], below).
                lost.push(entry.target().path.clone());
                full_coverage = false;
            }
        }
    }
    // The surviving doors take the same defensive pass, because the unwatches above can
    // have stripped them for the same reason they strip a kept root. A door that fails is
    // DROPPED rather than kept on trust — `armed` is read as "already covered", and a
    // record over a registration that is gone is how a whole linked subtree goes silent —
    // but it does not deny COVERAGE: the declaration never asked for it, so its loss is
    // not an answer to what the declaration asked.
    for mut entry in doors {
        let current_resolved = resolve_as_far_as_it_goes(&entry.target().path);
        if !current_resolved.is_dir()
            || scope.is_excluded(entry.resolved())
            || scope.is_excluded(&current_resolved)
            || scope.paths.exclusions().is_excluded_resolved(&entry.target().path)
        {
            kept.push(entry);
            continue;
        }
        if !a_kept_target_must_be_re_armed() && !needs_placing.contains(&entry.target().path) {
            kept.push(entry);
            continue;
        }
        if let Err(error) = watcher.arm(&entry.target().path, entry.target().mode()) {
            // KEPT, unlike a declared target that fails the same pass. There the record is a
            // claim of coverage, so holding one over a watch that may be gone would answer
            // the next declaration yes over an unwatched subtree — and the blind set reports
            // the loss and the retry puts it back. A door's record claims nothing and is
            // reached by neither: it is the only handle anything has on the registration,
            // and this pass is defensive, so the watch it names may well still stand — or
            // may have been unwatched after a walk error, so `needs_rearm` tells the next
            // `coverage_tick` to retry it.
            entry.mark_needs_rearm();
            inner.note_rewatch_failed(&entry.target().path, &error);
        } else {
            entry.clear_needs_rearm();
        }
        kept.push(entry);
    }
    // A refused arm of an ALREADY watched path does not take the old registration away, and
    // left behind a dropped record it would outlive every name that could ever unwatch it,
    // feeding events from a root the declaration no longer holds (github#185).
    unwatch_the_lost(watcher, &lost);
    *armed = kept;
    inner.watches_reconcile_needed.store(false, Ordering::Release);
    discover_doors_from_declared(inner, watcher, armed, &declared_targets, true);
    inner.publish_watched_roots(armed);

    // Owed to whoever was listening across the swap, and under one hold of the lock, like
    // every other Rearmed debt: a set re-pointed before any consumer exists has taken
    // nothing from anyone, and a debt over an empty cursor set is one nobody can
    // acknowledge — it would leave the hub calling itself degraded and hand the first
    // subscriber a reconcile for a window it was never inside.
    inner.lock_acc().enter_rescan_for_listeners(DegradeReason::Rearmed);
    inner.notify();
    full_coverage
}
