use super::*;

/// A raised-once stop with a wait on it, shared by a thread and whoever stops it.
#[derive(Default)]
pub(super) struct StopFlag {
    raised: Mutex<bool>,
    wake: Condvar,
    /// Work is waiting: the current wait ends early, once, and the stop is not raised by it.
    poked: std::sync::atomic::AtomicBool,
}

impl StopFlag {
    pub(super) fn raise(&self) {
        *self.raised.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.wake.notify_all();
    }

    /// End the current wait (or the next one) early, without stopping anything.
    pub(super) fn poke(&self) {
        let _raised = self.raised.lock().unwrap_or_else(PoisonError::into_inner);
        self.poked.store(true, Ordering::SeqCst);
        self.wake.notify_all();
    }

    pub(super) fn is_raised(&self) -> bool {
        *self.raised.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait up to `timeout`, or until poked; says whether the stop was raised.
    pub(super) fn wait(&self, timeout: Duration) -> bool {
        let raised = self.raised.lock().unwrap_or_else(PoisonError::into_inner);
        let raised = self
            .wake
            .wait_timeout_while(raised, timeout, |raised| {
                !*raised && !self.poked.load(Ordering::SeqCst)
            })
            .unwrap_or_else(PoisonError::into_inner)
            .0;
        self.poked.store(false, Ordering::SeqCst);
        *raised
    }
}

/// The poll of blind roots: declared, present, and not watched while everything else is.
///
/// The hub thread keeps the target set current and takes each newly blind root's first
/// picture itself, BEFORE the reconcile that announces the blindness — so a consumer's
/// rescan reads everything the picture missed and every later change is a poll record. The
/// periodic polls run on a thread of their own, so an event stream still flowing for the
/// watched roots is never held up by a walk.
#[derive(Default)]
pub(super) struct BlindPoll {
    pub(super) state: Mutex<BlindPollState>,
    pub(super) stop: Arc<StopFlag>,
    pub(super) running: AtomicBool,
    /// Refuses to start the poll thread, so a test can see what a hub that promised an
    /// observation and never made one reports. Per hub, never global: these tests run beside
    /// others that need a working poll.
    #[cfg(test)]
    pub(super) cannot_start: bool,
    /// `reconcile_owed`, readable without the poller's lock: a cursor subscribed while the
    /// first reading is under way is not handed a reconcile of its own ahead of the baseline —
    /// the announcement that follows the baseline flags it like everyone else.
    pub(super) reconcile_pending: AtomicBool,
    /// Holds each poll of this hub's blind roots until a test lets it run.
    #[cfg(test)]
    pub(super) gate: Option<Arc<PollGate>>,
    /// Parks the announcement of a blind root's reconcile where a test asks.
    #[cfg(test)]
    pub(super) announce: Option<Arc<AnnounceBarrier>>,
}

/// The test seams of a hub's blind poll, fixed when the hub is built so the poll thread cannot
/// run before they are in place.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct BlindPollSeam {
    pub(super) cannot_start: bool,
    pub(super) gate: Option<Arc<PollGate>>,
    pub(super) announce: Option<Arc<AnnounceBarrier>>,
}

#[cfg(test)]
impl BlindPollSeam {
    #[cfg(unix)]
    pub(crate) fn refusing_to_start() -> Self {
        Self { cannot_start: true, gate: None, announce: None }
    }
}

/// A barrier in front of every blind poll: a poll runs only on a permit, and each arrival is
/// counted, so a test can say "exactly this many polls have completed". Stop-aware, so a hub
/// shut down while a poll waits here is not held by it.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct PollGate {
    counts: Mutex<(usize, usize)>,
    moved: Condvar,
}

#[cfg(test)]
impl PollGate {
    fn arrive(&self, stop: &StopFlag) {
        let mut counts = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
        counts.1 += 1;
        self.moved.notify_all();
        let mut patience = test_support::Patience::new(
            test_support::STATE_CEILING,
            std::time::Duration::from_millis(20),
        );
        while counts.0 == 0 && !stop.is_raised() {
            let (next, go) = test_support::wait_step(
                &self.moved,
                counts,
                Duration::from_millis(20),
                &mut patience,
            );
            counts = next;
            if !go {
                break;
            }
        }
        counts.0 = counts.0.saturating_sub(1);
    }

    /// Wait until the poll has reached the gate at least `arrivals` times.
    #[cfg(unix)]
    pub(crate) fn wait_arrivals(&self, arrivals: usize) {
        let mut counts = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
        let mut patience = test_support::Patience::new(
            test_support::STATE_CEILING,
            std::time::Duration::from_millis(20),
        );
        while counts.1 < arrivals {
            let (next, go) = test_support::wait_step(
                &self.moved,
                counts,
                Duration::from_millis(20),
                &mut patience,
            );
            counts = next;
            if !go {
                break;
            }
        }
        assert!(counts.1 >= arrivals, "the blind poll never reached its gate {arrivals} times");
    }

    /// Let `polls` more polls run, without waiting for any of them.
    #[cfg(unix)]
    pub(crate) fn allow(&self, polls: usize) {
        let mut counts = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
        counts.0 += polls;
        self.moved.notify_all();
    }

    /// Let `polls` polls run, and return once each of them has come back to the gate.
    #[cfg(unix)]
    pub(crate) fn run_polls(&self, polls: usize) {
        let target = {
            let mut counts = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
            counts.0 += polls;
            self.moved.notify_all();
            counts.1 + polls
        };
        self.wait_arrivals(target);
    }
}

/// Where the announcement of a blind root's reconcile can be parked.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnnouncePoint {
    /// The first moment another thread can act after the poll decided to announce.
    BeforeIssue,
    /// The first moment another thread can act after the reconcile was issued.
    AfterIssue,
}

/// A barrier inside the announcement: armed for one point, the poll parks there once until the
/// test releases it. Stop-aware and bounded, so a failing stand does not hold the hub.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct AnnounceBarrier {
    /// The armed point, whether the poll is parked, and whether it has been released.
    pub(super) state: Mutex<(Option<AnnouncePoint>, bool, bool)>,
    moved: Condvar,
}

#[cfg(test)]
impl AnnounceBarrier {
    #[cfg(unix)]
    pub(crate) fn arm(&self, point: AnnouncePoint) {
        *self.state.lock().unwrap_or_else(PoisonError::into_inner) = (Some(point), false, false);
    }

    fn reach(&self, point: AnnouncePoint, stop: &StopFlag) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.0 != Some(point) {
            return;
        }
        state.0 = None;
        state.1 = true;
        self.moved.notify_all();
        let mut patience = test_support::Patience::new(
            test_support::STATE_CEILING,
            std::time::Duration::from_millis(20),
        );
        while !state.2 && !stop.is_raised() {
            let (next, go) = test_support::wait_step(
                &self.moved,
                state,
                Duration::from_millis(20),
                &mut patience,
            );
            state = next;
            if !go {
                break;
            }
        }
        state.1 = false;
        self.moved.notify_all();
    }

    #[cfg(unix)]
    pub(crate) fn wait_parked(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut patience = test_support::Patience::new(
            test_support::STATE_CEILING,
            std::time::Duration::from_millis(20),
        );
        while !state.1 {
            let (next, go) = test_support::wait_step(
                &self.moved,
                state,
                Duration::from_millis(20),
                &mut patience,
            );
            state = next;
            if !go {
                break;
            }
        }
        assert!(state.1, "the announcement never reached its barrier");
    }

    #[cfg(unix)]
    pub(crate) fn release(&self) {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).2 = true;
        self.moved.notify_all();
    }
}

#[derive(Default)]
pub(super) struct BlindPollState {
    targets: Vec<WatchTarget>,
    pub(super) poller: Poller,
    /// Moved on every retarget, so a walk taken against an older set is not applied.
    epoch: u64,
    /// A root turned blind and its reconcile is not announced yet: the poll announces it once
    /// the first reading of every blind file is done.
    reconcile_owed: bool,
}

impl BlindPoll {
    /// Poll `targets` from now on. Roots joining the set are mapped here, on the calling
    /// (hub) thread; roots leaving it take their files with them.
    pub(super) fn retarget(inner: &Arc<HubInner>, targets: Vec<WatchTarget>) {
        let Ok(_disk_read) = inner.disk_gate.try_read() else { return };
        let scope = inner.scope();
        {
            let mut state = inner.blind_poll.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.targets == targets {
                return;
            }
            // Two walks, and both are needed: `joining` is the picture the reconcile stands
            // for — files under a root that has just become blind are recorded as they are
            // now, so they are not reported as changes — while `keep` says which of the files
            // already recorded survive the new set. Deriving the first from the second by
            // path containment would add a ninth place comparing paths (`one_path_rule`), and
            // deriving it by "not seen before" would silently absorb a file that appeared
            // under a SURVIVING root since the last walk, which is a change and must be
            // reported. Both walks are over the BLIND roots, never over the watched tree.
            let joining: Vec<WatchTarget> =
                targets.iter().filter(|target| !state.targets.contains(target)).cloned().collect();
            let fresh = Poller::walk(&joining, &scope);
            let keep = Poller::walk(&targets, &scope);
            state.poller.files.retain(|key, _| keep.files.contains_key(key));
            state.poller.hashes.retain(|key, _| keep.files.contains_key(key));
            state.poller.unpictured.retain(|key| keep.files.contains_key(key));
            // The joining files ARE the picture the reconcile announcing the blindness stands
            // for. Their content cannot be hashed here — this runs on the hub thread, and the
            // root may be any size — so the poll's first reading of each takes the baseline,
            // silently, and the reconcile is announced only once that reading is done.
            // Anything after that is news.
            state.poller.unpictured.extend(fresh.files.keys().cloned());
            state.poller.files.extend(fresh.files);
            state.poller.pictured = true;
            state.targets = targets;
            state.epoch += 1;
            if state.targets.is_empty() {
                // Nothing is blind any more: nothing is owed, and a stale expectation would
                // keep reporting an overdue poll over a set nobody polls.
                inner.expect_poll_from(None);
                // Except the reconcile a blindness that has now ended still owes: there is
                // nothing left to read first, so it is announced here rather than forgotten.
                let owed = state.reconcile_owed;
                if owed {
                    Self::issue_reconcile(inner, &mut state);
                }
                drop(state);
                if owed {
                    inner.notify();
                }
                return;
            }
            // Owed from now. If the poll thread below never starts, this is what keeps the
            // blindness visible instead of reading as a tree in good order.
            inner.expect_poll_from(Some(Instant::now()));
        }
        if !inner.blind_poll.running.swap(true, Ordering::SeqCst) {
            let weak = Arc::downgrade(inner);
            let stop = Arc::clone(&inner.blind_poll.stop);
            let period = inner.poll.period;
            #[cfg(test)]
            if inner.blind_poll.cannot_start {
                tracing::warn!("workspace change hub cannot poll its blind roots: refused by test");
                inner.blind_poll.running.store(false, Ordering::SeqCst);
                return;
            }
            let spawned = std::thread::Builder::new()
                .name("bsl-workspace-blind-poll".to_owned())
                .spawn(move || Self::run(weak, stop, period));
            if let Err(error) = spawned {
                tracing::warn!("workspace change hub cannot poll its blind roots: {error}");
                inner.blind_poll.running.store(false, Ordering::SeqCst);
            }
        }
    }

    /// Owe the reconcile of a root that has just turned blind to the poll, which announces it
    /// once every blind file has been read once. `false` when there is no poll to do that — the
    /// thread could not start — and the caller announces at once.
    pub(super) fn defer_reconcile(inner: &HubInner) -> bool {
        let mut state = inner.blind_poll.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.targets.is_empty() || !inner.blind_poll.running.load(Ordering::SeqCst) {
            return false;
        }
        state.reconcile_owed = true;
        inner.blind_poll.reconcile_pending.store(true, Ordering::SeqCst);
        drop(state);
        // The first reading starts now, not a whole idle period from now: what the reconcile
        // waits for is that reading, and each poll still reads no more than its budget.
        inner.blind_poll.stop.poke();
        true
    }

    /// Issue the reconcile the blind roots are owed, and publish that it is made — under
    /// `state`, the lock a retarget takes to add unread files and a newly blind root takes to
    /// owe another announcement, so neither can come between the decision and the reconcile.
    /// The accumulator is taken inside it, the one order these two locks are ever held in.
    ///
    /// The publication is made before the accumulator is released: a subscription lands either
    /// before the reconcile, which flags it, or after the publication, which it reads as made
    /// and is owed a reconcile of its own. Released in between, a newcomer with no open window
    /// to inherit would read the announcement as still to come and never be told.
    fn issue_reconcile(inner: &HubInner, state: &mut BlindPollState) {
        state.reconcile_owed = false;
        let mut acc = inner.lock_acc();
        acc.enter_rescan(false, DegradeReason::RewatchFailed);
        inner.blind_poll.reconcile_pending.store(false, Ordering::SeqCst);
        drop(acc);
    }

    pub(super) fn run(inner: std::sync::Weak<HubInner>, stop: Arc<StopFlag>, period: Duration) {
        Self::poll_until_stopped(&inner, &stop, period);
        // Left for good: the claim that a poller exists goes with the poller.
        if let Some(inner) = inner.upgrade() {
            inner.blind_poll.running.store(false, Ordering::SeqCst);
        }
    }

    fn poll_until_stopped(
        inner: &std::sync::Weak<HubInner>,
        stop: &Arc<StopFlag>,
        period: Duration,
    ) {
        if let Some(inner) = inner.upgrade() {
            let mut state = inner.blind_poll.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.poller.stop = Some(Arc::clone(stop));
        }
        while !stop.wait(period) {
            let Some(inner) = inner.upgrade() else { return };
            let Ok(_disk_read) = inner.disk_gate.try_read() else { continue };
            let (targets, epoch) = {
                let state = inner.blind_poll.state.lock().unwrap_or_else(PoisonError::into_inner);
                (state.targets.clone(), state.epoch)
            };
            if targets.is_empty() {
                continue;
            }
            #[cfg(test)]
            if let Some(gate) = &inner.blind_poll.gate {
                gate.arrive(stop);
            }
            let now = Poller::walk(&targets, &inner.scope());
            // The content check reads whole files — up to `verify_bytes`, which is 32 MB in
            // production — and it needs the poller, which `retarget` needs too, on the hub
            // thread. Taken in one hold, that read is how long the hub waits to declare a root
            // blind. So the budget is spent a SLICE at a time and the lock is dropped between
            // slices: the poller already carries an interrupted read across calls, so this
            // changes what is held and for how long, not what is read.
            let mut records = {
                let mut state =
                    inner.blind_poll.state.lock().unwrap_or_else(PoisonError::into_inner);
                if state.epoch != epoch {
                    continue;
                }
                state.poller.take(now, VERIFY_SLICE.min(inner.poll.verify_bytes), false)
            };
            let mut spent = VERIFY_SLICE.min(inner.poll.verify_bytes);
            while spent < inner.poll.verify_bytes {
                let slice = VERIFY_SLICE.min(inner.poll.verify_bytes - spent);
                let mut state =
                    inner.blind_poll.state.lock().unwrap_or_else(PoisonError::into_inner);
                if state.epoch != epoch {
                    break;
                }
                state.poller.verify(slice, &mut records);
                drop(state);
                spent += slice;
            }
            if !records.is_empty() {
                let mut acc = inner.lock_acc();
                for (canonical, raw, kind) in records {
                    acc.record(canonical, raw, kind);
                }
                drop(acc);
                inner.notify();
            }
            let announced = {
                let mut state =
                    inner.blind_poll.state.lock().unwrap_or_else(PoisonError::into_inner);
                inner.note_poll(&state.poller);
                // Read under the lock a retarget takes to add its files: a root that joined
                // since this poll's walk is already among the files not yet read.
                let ready = state.reconcile_owed && state.poller.baseline_complete();
                if ready {
                    // Inside the hold, on both sides of the reconcile: what a stand can do
                    // from another thread here — subscribe, declare, drain — is exactly what
                    // the hold has to keep from landing in between.
                    #[cfg(test)]
                    if let Some(barrier) = &inner.blind_poll.announce {
                        barrier.reach(AnnouncePoint::BeforeIssue, stop);
                    }
                    Self::issue_reconcile(&inner, &mut state);
                    #[cfg(test)]
                    if let Some(barrier) = &inner.blind_poll.announce {
                        barrier.reach(AnnouncePoint::AfterIssue, stop);
                    }
                }
                ready
            };
            if announced {
                inner.notify();
            }
        }
    }
}

/// The hub without a watch: poll the declared targets on this thread until shutdown.
///
/// The first walk only takes the picture, and only THEN is every cursor told to reconcile
/// once: a consumer's rescan after that point reads everything the picture missed, and every
/// change after the picture is a poll record. The order the other way round would lose a
/// change landing between a consumer's rescan and the picture.
pub(super) fn run_polling(
    inner: &Arc<HubInner>,
    mut declared: Vec<WatchTarget>,
    rx: &std::sync::mpsc::Receiver<HubMsg>,
) {
    let Some(setup_read) =
        inner.disk_gate.read_until_cancelled(&|| inner.blind_poll.stop.is_raised())
    else {
        return;
    };
    // Raised by the fallback's callers too: `mark_polling_setup_failed` raises it BEFORE the
    // failure is announced, so a waiter that sees `Failed` never reads "no watch and no poll"
    // in the instant between the two. Idempotent, and kept here for any future direct caller.
    inner.polling.store(true, Ordering::SeqCst);
    inner.accept_declaration(&declared);
    // From here an observation is owed. Until the first walk lands, "never polled" must read
    // as overdue rather than as fresh.
    inner.expect_poll_from(Some(Instant::now()));
    let mut poller = Poller::with_stop(Arc::clone(&inner.blind_poll.stop));
    let map = |poller: &mut Poller, declared: &[WatchTarget], reason: DegradeReason| {
        let Ok(_disk_read) = inner.disk_gate.try_read() else {
            inner.defer_disk_classification();
            return;
        };
        poller.poll(declared, &inner.scope(), inner.poll.verify_bytes, true);
        inner.note_poll(poller);
        inner.lock_acc().enter_rescan_for_listeners(reason);
        inner.notify();
    };
    tracing::warn!("workspace change hub has no watch; polling the workspace instead");
    map(&mut poller, &declared, DegradeReason::WatcherSetup);
    // The age of the stand this thread holds: the set it started on is the world as of
    // startup, so anything a message carries is newer than it.
    let mut applied_epoch: u64 = 0;
    let mut due = Instant::now() + inner.poll.period;
    drop(setup_read);
    loop {
        let now = Instant::now();
        if now >= due {
            poll_once(inner, &mut poller, &declared);
            due = Instant::now() + inner.poll.period;
            continue;
        }
        match rx.recv_timeout(due - now) {
            Ok(HubMsg::Shutdown) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return;
            }
            Ok(HubMsg::Rearm { targets, epoch, ack }) => {
                let Ok(_disk_read) = inner.disk_gate.try_read() else {
                    let _ = ack.try_send(false);
                    continue;
                };
                if epoch < applied_epoch {
                    tracing::info!(
                        epoch,
                        applied = applied_epoch,
                        "workspace change hub ignoring a declaration older than the applied one"
                    );
                    let _ = ack.try_send(false);
                    continue;
                }
                applied_epoch = epoch;
                // The same rule the watching thread applies: a declaration equal to the one
                // in force costs nothing. Re-taking the picture would throw away the map the
                // poll compares against and owe every consumer a reconcile for a set that
                // did not move — and that reconcile is what rebuilds the graph, which
                // declares again.
                let resolved = ResolvedTargets::here(targets);
                if !same_declaration(resolved.as_slice(), declared.as_slice()) {
                    declared = repoint_polling(inner, resolved);
                    poller = Poller::with_stop(Arc::clone(&inner.blind_poll.stop));
                    map(&mut poller, &declared, DegradeReason::Rearmed);
                }
                // Never "covered": polling is what the hub does when it could not watch.
                let _ = ack.try_send(false);
            }
            Ok(HubMsg::Rescope { user_excluded, epoch, ack }) => {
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
                *inner.user_excluded.write().unwrap_or_else(PoisonError::into_inner) =
                    user_excluded;
                declared = repoint_polling(inner, ResolvedTargets::here(declared));
                poller = Poller::with_stop(Arc::clone(&inner.blind_poll.stop));
                map(&mut poller, &declared, DegradeReason::Rearmed);
                let _ = ack.try_send(false);
            }
            #[cfg(test)]
            Ok(HubMsg::Tick) => {
                poll_once(inner, &mut poller, &declared);
                due = Instant::now() + inner.poll.period;
            }
            Ok(HubMsg::Event(_)) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

pub(super) fn repoint_polling(inner: &HubInner, resolved: ResolvedTargets) -> Vec<WatchTarget> {
    inner.set_scope(inner.scope_from(&resolved));
    let declared = resolved.into_inner();
    inner.accept_declaration(&declared);
    declared
}

pub(super) fn poll_once(inner: &HubInner, poller: &mut Poller, declared: &[WatchTarget]) {
    let Ok(_disk_read) = inner.disk_gate.try_read() else {
        inner.defer_disk_classification();
        return;
    };
    let records = poller.poll(declared, &inner.scope(), inner.poll.verify_bytes, false);
    if !records.is_empty() {
        let mut acc = inner.lock_acc();
        for (canonical, raw, kind) in records {
            acc.record(canonical, raw, kind);
        }
        drop(acc);
        inner.notify();
    }
    inner.note_poll(poller);
}
