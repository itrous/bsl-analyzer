use super::*;

/// Resolved directories already traversed from the enclosing declared scan root down to
/// `dir` (inclusive), stopping at the scan root boundary, any excluded hole, or a `..`
/// traversal component. Used when walking from an incidental nested door; a declared root
/// starts its own walk with `[resolve_as_far_as_it_goes(root)]` alone.
pub(super) fn walked_ancestors_within(scope: &Scope, dir: &Path) -> Vec<PathBuf> {
    let mut ancestors = vec![resolve_as_far_as_it_goes(dir)];
    for ancestor in dir.ancestors().skip(1) {
        let resolved = resolve_as_far_as_it_goes(ancestor);
        // When an ancestor ends in `..` (`file_name().is_none()`), `Path::starts_with`
        // can falsely match an enclosing root like `P/ws` for `P/ws/..` even though `P`
        // is outside `P/ws`. Accept it only if `resolved` itself is walkable OR its
        // syntactic parent is not walkable (meaning `ancestor` itself is the declared
        // root, even if it didn't exist yet when `Scope` was built).
        let dotdot_spurious = ancestor.file_name().is_none()
            && !scope.may_walk(&resolved)
            && ancestor.parent().is_some_and(|parent| scope.may_walk(parent));
        if !scope.may_walk(ancestor) || dotdot_spurious {
            break;
        }
        if !ancestors.contains(&resolved) {
            ancestors.push(resolved);
        }
        if ancestor.file_name().is_none() {
            break;
        }
    }
    ancestors
}

/// Discover non-excluded symlink-to-directory doors inside `root`, stopping on symlink
/// cycles and walking each physical target directory at most once.
pub(super) fn discover_doors_under(
    root: &Path,
    scope: &Scope,
    excluded: &ExcludedPaths,
    initial_ancestors: Vec<PathBuf>,
) -> Vec<PathBuf> {
    if excluded.is_excluded_resolved(root) {
        return Vec::new();
    }
    let mut descended: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    descended.insert(resolve_as_far_as_it_goes(root));
    let mut stack: Vec<(PathBuf, Vec<PathBuf>)> = vec![(root.to_path_buf(), initial_ancestors)];
    let mut doors: Vec<PathBuf> = Vec::new();
    while let Some((dir, ancestors)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            let is_dir = ft.is_dir();
            let is_symlink = ft.is_symlink();
            if !is_dir && !is_symlink {
                continue;
            }
            let path = entry.path();
            if is_symlink && !std::fs::metadata(&path).is_ok_and(|meta| meta.is_dir()) {
                continue;
            }
            let canon = resolve_as_far_as_it_goes(&path);
            if scope.is_excluded(&path)
                || scope.is_excluded(&canon)
                || excluded.is_excluded_resolved(&path)
            {
                continue;
            }
            if is_dir {
                if descended.insert(canon.clone()) {
                    let mut next = ancestors.clone();
                    next.push(canon);
                    stack.push((path, next));
                }
            } else {
                if ancestors.contains(&canon) {
                    continue;
                }
                doors.push(path.clone());
                if descended.insert(canon.clone()) {
                    let mut next = ancestors.clone();
                    next.push(canon);
                    stack.push((path, next));
                }
            }
        }
    }
    doors
}

/// Arm every non-excluded symlink-to-directory door already present under `root` that is
/// not already recorded or covered by a standing declared recursive watch. Returns whether
/// at least one new door watch was placed.
pub(super) fn arm_discovered_doors(
    inner: &HubInner,
    watcher: &mut Watch,
    armed: &mut Vec<ArmedTarget>,
    root: &Path,
    scope: &Scope,
    from_declared_root: bool,
) -> bool {
    let excluded = inner.user_excluded();
    let initial_ancestors = if from_declared_root {
        vec![resolve_as_far_as_it_goes(root)]
    } else {
        walked_ancestors_within(scope, root)
    };
    let mut armed_any = false;
    for door_path in discover_doors_under(root, scope, &excluded, initial_ancestors) {
        if armed.iter().any(|entry| entry.target().recursive && entry.target().path == door_path) {
            continue;
        }
        let mut candidate =
            ArmedTarget::arming(WatchTarget::recursive(door_path.clone()), ArmOrigin::Incidental);
        if an_armed_recursive_watch_reaches(armed, candidate.resolved()) {
            continue;
        }
        match watcher.arm(&door_path, RecursiveMode::Recursive) {
            Ok(()) => {
                record_arm(armed, candidate);
                armed_any = true;
            }
            Err(error) => {
                tracing::debug!(root = ?door_path, "workspace change hub could not arm discovered symlink door: {error}");
                candidate.mark_needs_rearm();
                record_arm(armed, candidate);
                inner.note_rewatch_failed(&door_path, &error);
            }
        }
    }
    armed_any
}

/// Discover doors under every declared recursive target currently covered by `armed`,
/// including carved-out roots inside an excluded cache that `dedup_targets` absorbed into
/// an outer recursive root. Returns whether at least one new door watch was placed.
pub(super) fn discover_doors_from_declared(
    inner: &HubInner,
    watcher: &mut Watch,
    armed: &mut Vec<ArmedTarget>,
    declared: &[WatchTarget],
    publish_scope: bool,
) -> bool {
    // Recompute a fresh scope against current disk state so a declared alias whose target
    // inside a soft excluded cache appeared after startup (e.g. during arming) is carved
    // out, while non-declared paths entering an excluded cache via `up -> ..` stay pruned.
    let fresh_scope = inner.scope_from(&ResolvedTargets::here(declared.to_vec()));
    if publish_scope {
        inner.set_scope(fresh_scope.clone());
    }
    let mut armed_any = false;
    for target in declared {
        if target.recursive && an_armed_recursive_target_covers(armed, &target.path) {
            armed_any |=
                arm_discovered_doors(inner, watcher, armed, &target.path, &fresh_scope, true);
        }
    }
    armed_any
}

/// Arm the watch over every target and pump events (and control messages) until
/// shutdown. Runs on its own thread so `start` returns without blocking on the
/// initial (potentially huge) directory walks.
pub(super) fn run_hub_thread(
    inner: Arc<HubInner>,
    targets: Vec<WatchTarget>,
    event_tx: std::sync::mpsc::SyncSender<HubMsg>,
    rx: std::sync::mpsc::Receiver<HubMsg>,
    before_arm: Option<BeforeArm>,
    watch_refusal: Option<WatchRefusal>,
) {
    let Some(setup_read) =
        inner.disk_gate.read_until_cancelled(&|| inner.blind_poll.stop.is_raised())
    else {
        return;
    };
    let callback_inner = Arc::clone(&inner);
    let walk_error: WalkErrorSlot = Arc::new(Mutex::new(None));
    let callback_walk_error = Arc::clone(&walk_error);
    let watcher = RawWatcher::new(
        move |res: watch_backend::Result<Event>| {
            if let Err(ref err) = res {
                let mut active = callback_walk_error.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(active) = active.as_mut() {
                    if let Some(failed) =
                        err.paths.iter().find(|p| p.starts_with(active.root.as_path()))
                    {
                        let scope = callback_inner.scope();
                        let excluded_walk = scope.is_excluded(failed)
                            || scope.is_excluded(&resolve_as_far_as_it_goes(failed))
                            || callback_inner.user_excluded().is_excluded_resolved(failed);
                        if !excluded_walk {
                            active.first.get_or_insert_with(|| (failed.clone(), err.to_string()));
                        }
                        return;
                    }
                }
            }
            // Never block the notify thread: drop-and-flag on a full channel and
            // let the hub thread fold that into a reconcile.
            if event_tx.try_send(HubMsg::Event(res)).is_err() {
                callback_inner.channel_overflow.store(true, Ordering::Relaxed);
            }
        },
        watch_backend::default_config(),
    );

    let mut watcher = match watcher {
        Ok(backend) => Watch::new(backend, watch_refusal, &inner, walk_error),
        Err(error) => {
            tracing::warn!("workspace change hub failed to create watcher: {error}");
            let targets = ResolvedTargets::here(targets);
            inner.set_scope(inner.scope_from(&targets));
            inner.mark_polling_setup_failed();
            drop(setup_read);
            run_polling(&inner, targets.into_inner(), &rx);
            return;
        }
    };

    // `armed` holds each successfully-watched target with its canonical path
    // CAPTURED AT WATCH TIME — later comparisons must never re-canonicalize a raw
    // spelling (a retargeted symlink would then claim coverage it lost). A target
    // whose `watch()` failed is deliberately NOT recorded, so a later re-arm onto
    // the same set retries it instead of assuming coverage.
    // Re-derive the scope here, on the thread that is about to arm the watch, from
    // targets whose relative spellings are already placed: the backend receives an
    // absolute path and never reads the process-wide current directory again, so
    // the scope cannot end up describing a different tree than the one armed.
    let mut armed: Vec<ArmedTarget> = Vec::new();
    let targets = ResolvedTargets::here(targets);
    if !targets.is_complete() {
        inner.note_unplaced_targets();
    }
    inner.set_scope(inner.scope_from(&targets));
    // The declared set, kept for the life of the thread: `dedup_targets` below drops
    // whatever a recursive ancestor absorbs or a canonical duplicate collapses, and
    // either can become a target in its own right when a link is retargeted. A set
    // rebuilt from the survivors could never bring those back.
    let mut declared = targets.as_slice().to_vec();
    // Taken BEFORE anything is armed. A snapshot taken afterwards would describe the
    // tree the watcher ended up on, so a retarget racing the arming pass would read as
    // agreement forever; taken before, the same race costs one extra re-arm.
    let mut snapshot = snapshot_of(&declared, &Snapshot::new());
    if let Some(before_arm) = before_arm {
        before_arm();
    }
    for (target, _) in dedup_targets(targets.into_inner()) {
        let candidate = ArmedTarget::arming(target, ArmOrigin::Declared);
        match watcher.arm(&candidate.target().path, candidate.target().mode()) {
            Ok(()) => {
                tracing::info!(root = ?candidate.target().path, recursive = candidate.target().recursive, "workspace change hub watching root");
                // No debt for the window between one arm and the next, though on FSEvents
                // that window is real: arming the second target restarts the stream the
                // first one started. Nothing was lost that anybody has to go looking for —
                // a consumer reaching the hub at startup has no baseline yet and builds one
                // by walking the tree, which covers this window and every earlier moment
                // besides. Owing a reconcile here would turn every boot with two declared
                // targets into a cold one, which is what
                // `a_second_boot_over_a_matching_cache_declares_every_source_root_to_the_hub`
                // measures and refuses.
                armed.push(candidate);
            }
            // A single unwatchable root (a missing extension dir, an inotify-limit) leaves
            // that subtree to the reconciler rather than failing the whole hub.
            Err(error) => {
                tracing::warn!(root = ?candidate.target().path, "workspace change hub failed to watch root: {error}")
            }
        }
    }
    if armed.is_empty() {
        drop(watcher);
        inner.mark_polling_setup_failed();
        drop(setup_read);
        run_polling(&inner, declared, &rx);
        return;
    }
    discover_doors_from_declared(&inner, &mut watcher, &mut armed, &declared, true);
    inner.publish_watched_roots(&armed);
    // The declaration this thread now stands on: a caller asking for the same set again is
    // answered without a message, however much of it the backend managed to take.
    inner.accept_declaration(&declared);
    // Before readiness is announced, so a consumer that waits for it and subscribes is
    // told to reconcile the window it was never watching over.
    refresh_blind_targets(&inner, &declared, &snapshot, &armed);
    inner.mark_watching();

    // The deadline is checked BEFORE reading a message, not derived from a receive
    // timeout: `recv_timeout` hands over whatever is already queued regardless of how
    // long the deadline has been past, so a storm of events would starve the tick
    // indefinitely — on exactly the tree where losing coverage costs the most.
    let mut due = Instant::now() + inner.tick_period;
    // The age of the stand this thread holds: the set it started on is the world as of
    // startup, so anything a message carries is newer than it.
    let mut applied_epoch: u64 = 0;
    // Set when a rename (`Modify(Name)`) hits a declared target spelling so the next
    // `coverage_tick` re-arms even if the symlink inode or trailing slash hid the move.
    let mut declared_needs_rearm = false;
    drop(setup_read);
    loop {
        inner.drain_channel_overflow();
        let now = Instant::now();
        if now >= due {
            coverage_tick(
                &inner,
                &mut watcher,
                &mut armed,
                &declared,
                &mut snapshot,
                &mut declared_needs_rearm,
            );
            due = Instant::now() + inner.tick_period;
            continue;
        }
        let msg = match rx.recv_timeout(due - now) {
            Ok(msg) => msg,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
        };
        match msg {
            HubMsg::Event(res) => {
                let Ok(_disk_read) = inner.disk_gate.try_read() else {
                    inner.defer_disk_classification();
                    continue;
                };
                // Check raw rename/removal event paths BEFORE `ingest_event_targets` filters
                // them: a declared non-scan parent (or nested root beneath it) may not appear
                // in `rewatch`, yet notify 9 drops watches by prefix on `MOVED_FROM`/`MOVED_TO`
                // and `DELETE`.
                match &res {
                    Ok(event) => {
                        if event.need_rescan() {
                            inner.watches_reconcile_needed.store(true, Ordering::Release);
                        }
                        if matches!(
                            event.kind,
                            EventKind::Modify(watch_backend::event::ModifyKind::Name(_))
                                | EventKind::Remove(_)
                        ) {
                            for ev_path in &event.paths {
                                for entry in armed.iter_mut() {
                                    if entry.target().path == *ev_path
                                        || entry.target().path.starts_with(ev_path)
                                    {
                                        if entry.is_declared() {
                                            declared_needs_rearm = true;
                                        } else {
                                            entry.mark_needs_rearm();
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Err(_) => {
                        inner.watches_reconcile_needed.store(true, Ordering::Release);
                    }
                }
                let is_name_event = matches!(
                    &res,
                    Ok(event)
                        if matches!(
                            event.kind,
                            EventKind::Modify(watch_backend::event::ModifyKind::Name(_))
                        )
                );
                let mut pending_targets: std::collections::VecDeque<WatchTarget> =
                    inner.ingest_event_targets(res).into();
                let initial_targets = pending_targets.len();
                let mut handled = 0usize;
                while let Some(target) = pending_targets.pop_front() {
                    let from_name_event = is_name_event && handled < initial_targets;
                    handled += 1;
                    // Placed first, so the directory is resolved ONCE and by the one rule:
                    // three decisions turn on where it lies, and they must not answer
                    // differently.
                    let mode = target.mode();
                    let is_recursive = target.recursive;
                    let candidate = ArmedTarget::arming(target, ArmOrigin::Incidental);
                    let dir = candidate.target().path.clone();

                    // A spelling the DECLARATION holds is the declaration's to re-point,
                    // and the periodic check does that whole: the old registration dropped
                    // before the new one is placed, the record corrected, the defensive
                    // pass, the debt. Doing half of it from here leaves a door's record
                    // beside a declared one that still names the tree it used to reach,
                    // after which the check reads the set as a retarget and pays for the
                    // swap a second time. What it costs to wait is bounded by
                    // `COVERAGE_TICK_PERIOD`, which is the bound this module already
                    // accepts for a root re-pointed in place.
                    if armed.iter().any(|held| {
                        held.is_declared()
                            && held.target().path == dir
                            && (!is_recursive || held.target().recursive)
                    }) {
                        if from_name_event {
                            declared_needs_rearm = true;
                        }
                        continue;
                    }

                    // A door whose spelling no longer leads where its record says names a
                    // registration nothing reaches through it any more, and this is the only
                    // moment anything can still name it: the kernel keys a watch by inode,
                    // so the same path over a new target takes a new descriptor while
                    // `notify` keys its own map by path and forgets the old one. Dropped
                    // BEFORE the question of whether a new watch is worth placing — whether
                    // the new target happens to be covered already says nothing about the
                    // old registration. The record goes with it: from here on it names
                    // nothing.
                    let replacing = armed.iter().any(|entry| {
                        !entry.is_declared()
                            && entry.target().path == dir
                            && (from_name_event
                                || entry.needs_rearm()
                                || !entry.still_leads_where_recorded())
                    });
                    if replacing {
                        if let Err(error) = watcher.disarm(&dir) {
                            tracing::debug!(root = ?dir, "workspace change hub unwatch of a door being replaced: {error}");
                        }
                        // The record is NOT dropped here. It is stale on purpose from this
                        // moment: it names where the door used to lead, which is what makes
                        // the periodic check see a difference and try again. Dropping it
                        // would leave a failed arm with nothing to retry from — no
                        // declaration names a door, and a link that merely stands there
                        // fires no event, so the watch would be lost for the life of the
                        // daemon. A successful arm replaces it a few lines below.
                        //
                        // Paid HERE, not after the arm. The registration is already gone —
                        // on FSEvents the unwatch rebuilt the stream from "now" and on
                        // inotify the descriptors went — while whether a new watch is worth
                        // placing is a later question that may end this round without ever
                        // reaching the arm.
                        inner.note_arming_window(&dir);
                    }

                    // Skip subdirectories already covered by an armed non-narrowed recursive
                    // watch: notify 9 watches created subdirectories natively under their
                    // parent recursive watch, and skipping avoids FSEvents stream restarts on
                    // macOS and redundant explicit watches on Linux/Windows.
                    let covered = is_recursive
                        && an_armed_recursive_watch_reaches(&armed, candidate.resolved())
                        && !watcher.is_in_narrowed(&dir);
                    if covered {
                        continue;
                    }
                    match watcher.arm(&dir, mode) {
                        Ok(()) => {
                            record_arm(&mut armed, candidate);
                            if replacing {
                                restore_watches_beneath(&inner, &mut watcher, &mut armed, &dir);
                            }
                            let discovered_nested = if is_recursive {
                                let fresh_scope =
                                    inner.scope_from(&ResolvedTargets::here(declared.clone()));
                                arm_discovered_doors(
                                    &inner,
                                    &mut watcher,
                                    &mut armed,
                                    &dir,
                                    &fresh_scope,
                                    false,
                                )
                            } else {
                                for follow in inner.reprobe_edt_sibling_dir(&dir) {
                                    pending_targets.push_back(follow);
                                }
                                false
                            };
                            // Noted AFTER both `dir` and any nested doors discovered beneath
                            // it are armed, so a consumer scanning on `rescan_required`
                            // cannot miss writes landing while those doors were being placed.
                            if arming_restarts_the_stream()
                                || (is_recursive && !replacing)
                                || discovered_nested
                            {
                                inner.note_arming_window(&dir);
                            }
                        }
                        Err(error) => {
                            // Keep a failed first arm recorded with `needs_rearm` so the
                            // next `coverage_tick` retries it once the transient obstacle
                            // (such as an unreadable subdirectory) clears.
                            if replacing {
                                for entry in armed.iter_mut() {
                                    if !entry.is_declared() && entry.target().path == dir {
                                        entry.mark_needs_rearm();
                                    }
                                }
                                restore_watches_beneath(&inner, &mut watcher, &mut armed, &dir);
                            } else {
                                let mut failed = candidate;
                                failed.mark_needs_rearm();
                                record_arm(&mut armed, failed);
                            }
                            inner.note_rewatch_failed(&dir, &error);
                        }
                    }
                }
            }
            HubMsg::Rescope { user_excluded, epoch, ack } => {
                let Ok(_disk_read) = inner.disk_gate.try_read() else {
                    let _ = ack.try_send(false);
                    continue;
                };
                if epoch < applied_epoch {
                    tracing::info!(
                        epoch,
                        applied = applied_epoch,
                        "workspace change hub ignoring a rescope older than the applied one"
                    );
                    let _ = ack.try_send(false);
                    continue;
                }
                applied_epoch = epoch;
                let covered = apply_rescope(
                    &inner,
                    &mut watcher,
                    &mut armed,
                    &declared,
                    &snapshot,
                    user_excluded,
                );
                let _ = ack.try_send(covered);
            }
            HubMsg::Rearm { targets, epoch, ack } => {
                let Ok(_disk_read) = inner.disk_gate.try_read() else {
                    let _ = ack.try_send(false);
                    continue;
                };
                if epoch < applied_epoch {
                    // A slow build finishing after a newer one: its composition is older
                    // than the one in force, and applying it would roll the hub back onto
                    // the roots the newer build left behind (github#184). The caller-side
                    // freshness guard has already let it through — check-then-send is a
                    // race by construction — so the ordering has to be decided here, on
                    // the one thread that owns the watch set. "Not covered" is the honest
                    // answer: the declaration was not applied.
                    tracing::info!(
                        epoch,
                        applied = applied_epoch,
                        "workspace change hub ignoring a declaration older than the applied one"
                    );
                    let _ = ack.try_send(false);
                    continue;
                }
                applied_epoch = epoch;
                // One path for every declaration the thread receives. `apply_declaration`
                // decides what the declaration is worth: an unchanged one costs nothing, one
                // that moves no coverage is recorded without a re-arm, and only a real move
                // re-arms and owes the reconcile that comes with it.
                let covered = apply_declaration(
                    &inner,
                    &mut watcher,
                    &mut armed,
                    &mut declared,
                    &mut snapshot,
                    targets,
                );
                // `try_send`, not `send`: the requester may have timed out and
                // dropped its receiver; the hub thread must never block on it.
                let _ = ack.try_send(covered);
            }
            #[cfg(test)]
            HubMsg::Tick => {
                coverage_tick(
                    &inner,
                    &mut watcher,
                    &mut armed,
                    &declared,
                    &mut snapshot,
                    &mut declared_needs_rearm,
                );
                due = Instant::now() + inner.tick_period;
            }
            HubMsg::Shutdown => return,
        }
    }
}

/// Re-check that the declared coverage is still the coverage in force, and re-arm the
/// whole set when it is not.
///
/// The tick decides, `apply_rearm` acts. Splitting it the other way — unwatching and
/// watching target by target — was tried and abandoned: a recursive `unwatch` takes
/// descendant registrations with it, and a nested target's removal punches a hole in a
/// kept ancestor, so any per-target sequence has to rebuild the guarantees
/// `apply_rearm` already provides by arming additions before removals and defensively
/// re-watching everything it keeps.
pub(super) fn coverage_tick(
    inner: &Arc<HubInner>,
    watcher: &mut Watch,
    armed: &mut Vec<ArmedTarget>,
    declared: &[WatchTarget],
    snapshot: &mut Snapshot,
    declared_needs_rearm: &mut bool,
) {
    let Ok(_disk_read) = inner.disk_gate.try_read() else { return };
    // First, before a single arm in this tick: a watch dropped after one would take, on
    // inotify, the registrations that arm had just placed beneath it. Counted as movement,
    // so the re-arm below pays for the window the unwatch cost and puts back whatever it
    // stripped — the same bargain `apply_rearm` makes for every other unwatch it issues.
    let doors_gone = drop_doors_that_are_gone(watcher, armed);
    rearm_doors_that_moved(inner, watcher, armed, declared);
    let current = snapshot_of(declared, snapshot);
    // A door that went costs a re-arm only where the unwatch cost the stream: there the
    // window has to be paid for and whatever the swap dropped put back. Where it does not,
    // the only registrations it took were reachable through the very path that is gone, so
    // nothing is owed and nothing needs restoring.
    // Always consume `declared_needs_rearm` and `watches_reconcile_needed` before
    // short-circuiting on `coverage_moved`, so a rename or deferred disk transaction that
    // also moved the fingerprint never triggers a second re-arm next tick.
    let rename_invalidated = std::mem::take(declared_needs_rearm);
    let watches_reconcile = inner.watches_reconcile_needed.swap(false, Ordering::AcqRel);
    let moved =
        coverage_moved(declared, snapshot, &current) || rename_invalidated || watches_reconcile;
    // Stored on BOTH branches. "Coverage did not move" is a statement about the targets
    // IN the cover; the ones outside it can still have changed, and blindness is read off
    // this snapshot. A target first described as undescribable and later proven gone moves
    // no coverage either way, so keeping the old description would leave it blind for ever
    // over a path that no longer exists. Nothing else drifts: when the check says the
    // cover did not move, every fingerprint inside it is equal by definition.
    *snapshot = current;
    if moved {
        // Already absolute, so placing them again cannot move them; going through the
        // one constructor keeps that the only way a target reaches the watcher.
        apply_rearm(inner, watcher, armed, ResolvedTargets::here(declared.to_vec()));
        // Counted AFTER the watch is in place, for the same reason as the tick below:
        // a test that waits for this counter and then makes a one-shot change would
        // otherwise make it inside the window where the new target is not armed yet.
        inner.rearms.fetch_add(1, Ordering::Relaxed);
    } else {
        retry_blind_targets(inner, watcher, armed, declared, snapshot);
        let rediscovered =
            doors_gone && discover_doors_from_declared(inner, watcher, armed, declared, false);
        if rediscovered || (doors_gone && unwatching_restarts_the_stream()) {
            inner.note_arming_window(Path::new(""));
        }
    }
    refresh_blind_targets(inner, declared, snapshot, armed);
    // Counted LAST, after every effect above is visible: a test that waits for this
    // counter is told the tick finished, not that it started.
    inner.ticks.fetch_add(1, Ordering::Relaxed);
}

/// Try again on the declared targets the watcher does not hold, without disturbing the
/// ones it does.
///
/// A separate path, not a re-arm: the obstacles that leave a target unwatched — a denied
/// permission, an exhausted inotify limit — clear without touching a single fingerprint,
/// so the coverage check sees nothing to react to and would never retry at all. Going
/// through `apply_rearm` instead would be worse than useless here: it unwatches, and a
/// recursive `unwatch` of an overlapping root strips descendant registrations, so a
/// periodic re-arm would keep paying that risk for a target that is merely missing.
/// This path only ever ADDS, so it takes nothing away from what is already covered.
///
/// Success is new coverage after a blind window — everything under the target changed
/// unobserved for as long as it stayed blind — and is worth exactly one reconcile for the
/// whole batch. Failure leaves nothing at all behind: no reconcile, no publication, no
/// repeat of a report consumers already have.
pub(super) fn retry_blind_targets(
    inner: &HubInner,
    watcher: &mut Watch,
    armed: &mut Vec<ArmedTarget>,
    declared: &[WatchTarget],
    snapshot: &Snapshot,
) {
    let mut armed_any = false;
    for (target, _) in blind_targets(declared, snapshot, armed) {
        // Placed through the one constructor, like every other arming path: a target the
        // snapshot could not describe has no resolved path to carry, and one it could may
        // have moved since, so the truthful spelling is the one taken now — by the rule
        // the three comparisons that read it all expect.
        let candidate = ArmedTarget::arming(target, ArmOrigin::Declared);
        let mode = if !candidate.target().recursive
            && armed.iter().any(|entry| {
                !entry.is_declared()
                    && entry.target().recursive
                    && !entry.needs_rearm()
                    && entry.target().path == candidate.target().path
            }) {
            RecursiveMode::Recursive
        } else {
            candidate.target().mode()
        };
        match watcher.arm(&candidate.target().path, mode) {
            Ok(()) => {
                tracing::info!(root = ?candidate.target().path, recursive = candidate.target().recursive, "workspace change hub watching root (retry)");
                record_arm(armed, candidate);
                armed_any = true;
            }
            Err(error) => {
                tracing::debug!(root = ?candidate.target().path, "workspace change hub retry still cannot watch root: {error}")
            }
        }
    }
    if armed_any {
        discover_doors_from_declared(inner, watcher, armed, declared, true);
    }
    if !armed_any {
        return;
    }
    inner.publish_watched_roots(armed);
    // Owed to whoever was listening across the blind window: a cursor taken after the retry
    // begins where that window ended.
    inner.lock_acc().enter_rescan_for_listeners(DegradeReason::Rearmed);
    inner.notify();
}
