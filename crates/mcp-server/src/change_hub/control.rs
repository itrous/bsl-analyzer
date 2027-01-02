use super::*;

impl WorkspaceChangeHub {
    /// Declare `targets` as of now — a test-side convenience. Production always states the
    /// age of its composition ([`Self::rearm_with_epoch`]), because a declaration with no
    /// age cannot be ordered against the one in force (github#184).
    #[cfg(test)]
    pub(crate) fn rearm(&self, targets: Vec<WatchTarget>, timeout: Duration) -> bool {
        self.rearm_with_epoch(targets, next_topology_epoch(), timeout)
    }

    /// Ask the hub thread to re-point the watch set at `targets`, blocking until it
    /// acknowledges or `timeout` elapses. The hub identity is stable across a
    /// re-arm: cursors, health and all clonable handles keep working — only the
    /// covered subtrees change. `timeout` bounds the WHOLE call: the enqueue onto
    /// a possibly-full channel and the wait for the acknowledgement share one
    /// deadline. Returns whether every desired target is actually armed; `false`
    /// for a timeout, a dead hub thread, or partial coverage (an unwatchable
    /// target) — the caller must not treat any of those as covered.
    ///
    /// `epoch` is the age of the composition that chose `targets` ([`next_topology_epoch`]).
    /// A caller whose snapshot predates a newer one must say so, or the thread cannot tell
    /// its declaration from a fresh one and a slow build finishing last would roll the hub
    /// back onto the roots the newer build left (github#184).
    pub(crate) fn rearm_with_epoch(
        &self,
        targets: Vec<WatchTarget>,
        epoch: u64,
        timeout: Duration,
    ) -> bool {
        self.handshake(|ack| HubMsg::Rearm { targets, epoch, ack }, timeout)
    }

    /// [`Self::rearm`] with no bound on the wait. The hub answers every declaration it reads,
    /// and an answer that is never sent is dropped together with its channel, so the wait ends
    /// on an event either way and never on a clock.
    #[cfg(test)]
    pub(crate) fn rearm_unbounded(&self, targets: Vec<WatchTarget>) -> bool {
        let (ack, answer) = std::sync::mpsc::sync_channel(1);
        self.control().send(HubMsg::Rearm { targets, epoch: next_topology_epoch(), ack }).is_ok()
            && answer.recv().unwrap_or(false)
    }

    /// Send the message `build` makes around an acknowledgement channel and wait for the
    /// hub thread's answer; `timeout` bounds the enqueue and the wait together.
    pub(super) fn handshake(
        &self,
        build: impl FnOnce(std::sync::mpsc::SyncSender<bool>) -> HubMsg,
        timeout: Duration,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        let (ack_tx, ack_rx) = std::sync::mpsc::sync_channel(1);
        let mut msg = build(ack_tx);
        loop {
            match self.control().try_send(msg) {
                Ok(()) => break,
                Err(std::sync::mpsc::TrySendError::Full(back)) => {
                    if Instant::now() >= deadline {
                        return false;
                    }
                    msg = back;
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => return false,
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        ack_rx.recv_timeout(remaining).unwrap_or(false)
    }

    /// Declare `targets` to the hub, and say whether the hub covers them.
    ///
    /// The comparison is against the declaration the thread STANDS on, never against the
    /// armed set. A target the backend could not take — a blind root, a directory that does
    /// not exist — is a gap the hub repairs on its own schedule; measuring it here would make
    /// every caller re-declare, every re-declaration re-arm, and every re-arm hand each
    /// consumer a reconcile. Each such reconcile makes the graph rebuild, and each rebuild
    /// calls this again: a loop with no external cause, which is why the repeat has to cost
    /// nothing at all rather than merely little.
    ///
    /// An unchanged declaration therefore moves nothing — no re-arm, no reconcile — and
    /// answers from what the hub already holds. It still reaches the hub with its AGE, best
    /// effort and without waiting ([`Self::remark`]): a composition that agrees with the stand
    /// keeps the hub's mark moving, which is what refuses a still older, DIFFERENT
    /// declaration arriving after it (github#184).
    ///
    /// The form without an age is a test-side convenience: production states the age of the
    /// composition it speaks for ([`Self::ensure_roots_with_epoch`]).
    #[cfg(test)]
    pub(crate) fn ensure_roots(&self, targets: &[WatchTarget]) -> bool {
        self.ensure_roots_with_epoch(targets, next_topology_epoch())
    }

    /// [`Self::ensure_roots`] under the epoch of the composition that produced `targets`:
    /// the sender states how old the world it speaks for is, and the thread refuses to
    /// apply a declaration older than the one it already stands on (github#184).
    pub(crate) fn ensure_roots_with_epoch(&self, targets: &[WatchTarget], epoch: u64) -> bool {
        // Resolved before comparing, exactly as the hub thread will: the declaration travels
        // and is remembered in PLACED spellings, and one relative spelling names two
        // different targets under two different current directories.
        let resolved = ResolvedTargets::here(targets.to_vec());
        let declaration = resolved.as_slice().to_vec();
        if same_declaration(&self.inner.accepted_declaration(), &declaration) {
            // Nothing is waited on — that is the point of the barrier — but the declaration
            // still travels with its AGE: the mark has to hear that a newer composition
            // agreed with the stand, or a still older, DIFFERENT declaration would apply
            // after it and take the hub off a world the newer one had confirmed
            // (github#184). Sent once, without waiting: the mark is best effort, and a full
            // channel under an event storm must not delay a caller that used to send nothing
            // at all.
            self.remark(targets.to_vec(), epoch);
            // The rest of the answer is about coverage, and coverage is not knowable while
            // the watch is still being armed: the accepted declaration is recorded before
            // the thread has armed anything, so a caller asking in that window would be
            // told "not covered" about a watch that arms a moment later. Waiting for the
            // hub to settle costs the arming time once, which is what the acknowledgement
            // of a re-arm used to cost anyway.
            let _ = self.watch_readiness_or(REARM_ACK_TIMEOUT, || false);
            return self.covers(&resolved);
        }
        tracing::info!(?targets, "workspace change hub declaring new scan roots");
        self.rearm_with_epoch(targets.to_vec(), epoch, REARM_ACK_TIMEOUT)
    }

    /// Send an unchanged declaration as what it is — a declaration, at its age — without
    /// waiting for an answer. "Unchanged" was read on the caller's thread, and the stand can
    /// move before the thread hears it; `apply_declaration` weighs it against what stands
    /// when it arrives, so an agreeing word costs nothing there and an overtaken one applies.
    pub(super) fn remark(&self, targets: Vec<WatchTarget>, epoch: u64) {
        // Nobody waits on the answer: the receiver is dropped here, and the thread's
        // `try_send` of the acknowledgement fails quietly.
        let (ack, _) = std::sync::mpsc::sync_channel(1);
        let _ = self.control().try_send(HubMsg::Rearm { targets, epoch, ack });
    }

    /// [`Self::ensure_roots`] together with the user's `[source].exclude` the roots were
    /// resolved under. Unchanged exclusions cost what `ensure_roots` costs; changed ones
    /// re-place every registration, because the same roots no longer mean the same
    /// coverage, and owe consumers the reconcile any re-arm owes. `epoch` is the age of the
    /// composition both were taken from, and rides both declarations.
    pub(crate) fn ensure_scope(
        &self,
        targets: &[WatchTarget],
        user_excluded: &ExcludedPaths,
        epoch: u64,
    ) -> bool {
        let Ok(_disk_read) = self.inner.disk_gate.try_read() else { return false };
        #[cfg(test)]
        if self.inner.manual {
            return self.ensure_manual_scope(targets, user_excluded);
        }
        // The roots are declared whatever the rescope answered: a hub that polls answers
        // "not covered" to everything, and the new roots must reach it all the same.
        let rescoped = self.inner.user_excluded() == *user_excluded || {
            tracing::info!("workspace change hub re-scoping to a new [source].exclude");
            self.rescope(user_excluded.clone(), epoch, REARM_ACK_TIMEOUT)
        };
        let covered = self.ensure_roots_with_epoch(targets, epoch);
        rescoped && covered
    }

    pub(super) fn rescope(
        &self,
        user_excluded: ExcludedPaths,
        epoch: u64,
        timeout: Duration,
    ) -> bool {
        self.handshake(|ack| HubMsg::Rescope { user_excluded, epoch, ack }, timeout)
    }

    /// Whether every declared target is placed and armed right now. A verdict read off what
    /// the hub already holds — it starts nothing.
    pub(super) fn covers(&self, resolved: &ResolvedTargets) -> bool {
        if !resolved.is_complete() {
            return false;
        }
        let mut desired: Vec<(PathBuf, bool)> = dedup_targets(resolved.as_slice().to_vec())
            .into_iter()
            .map(|(target, canonical)| (canonical, target.recursive))
            .collect();
        desired.sort();
        let mut current =
            self.inner.watched_roots.lock().unwrap_or_else(PoisonError::into_inner).clone();
        current.sort();
        current == desired
    }

    /// The targets this hub currently stands declared on — what it was ASKED to
    /// watch, not what the watcher managed to take. The distinction is the point:
    /// an unwatchable root leaves the declaration alone, so a reader of this set
    /// sees its caller's intent even on a machine whose inotify limit is spent.
    #[cfg(test)]
    pub(crate) fn declared_targets(&self) -> Vec<WatchTarget> {
        self.inner.declared_published.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Terminate the hub's threads and join what can be joined. Cursors keep draining
    /// whatever was accumulated; no further events arrive. Idempotent, and reached from two
    /// directions: explicitly by the daemon's shutdown, and from the last handle's [`Drop`].
    ///
    /// `closing` FIRST, and that is the point: an owner parked in `wait_for_change_or`
    /// returns on a new generation, on `closing`, or on its own predicate — never on a bare
    /// wake — so stopping the threads without it would leave that owner asleep for its whole
    /// timeout over a hub that has already gone. The blind poll is raised here too: its stop
    /// flag otherwise lives only in `Drop`, and a daemon that shuts down while a handle is
    /// still held would keep walking blind roots.
    pub(crate) fn shutdown(&self) {
        self.interrupt_waiters();
        self.thread.stop_all();
    }

    /// Register a cursor positioned at "everything up to now already seen": a fresh
    /// subscriber only receives changes that land after it subscribes (plus a
    /// pending reconcile flag if it subscribes during an open rescan window, or while
    /// a declared root is unwatched — the window closes as soon as the cursors that
    /// existed at the time acknowledge it, and the blindness it announced does not).
    /// Wake every waiter for good: [`Self::wait_for_change`] and [`Self::watch_readiness`]
    /// return at once from now on. Called by the daemon's shutdown so no owner sleeps out a
    /// hub wait after being asked to stop.
    pub(crate) fn interrupt_waiters(&self) {
        self.inner.lock_acc().closing = true;
        self.inner.notify();
    }

    /// The number of the latest fact the hub has taken in. Monotonic; a consumer reads it
    /// before it looks at disk to say which facts that look already covers.
    pub(crate) fn seq(&self) -> u64 {
        self.inner.lock_acc().max_seq()
    }

    /// Wake every waiter to re-check its own condition, without announcing new work: a
    /// waiter on the generation alone goes straight back to sleep.
    pub(crate) fn wake_waiters(&self) {
        let _acc = self.inner.lock_acc();
        self.inner.wake.notify_all();
    }

    /// The hub could not set up a watch and polls the targets instead.
    pub(crate) fn is_polling(&self) -> bool {
        self.inner.polling.load(Ordering::SeqCst)
    }

    /// Bounded telemetry sample: polling, cycle seconds, and overdue qualification.
    pub(crate) fn try_poll_status(&self) -> Option<(bool, Option<u64>, bool)> {
        let polling = self.is_polling() || !self.inner.blind_targets.try_lock().ok()?.is_empty();
        if !polling {
            return Some((false, None, false));
        }
        let state = *self.inner.poll_state.try_lock().ok()?;
        let expected = *self.inner.poll_expected_since.try_lock().ok()?;
        let passes = state.bytes.div_ceil(self.inner.poll.verify_bytes.max(1)).max(1);
        let ticks = passes.saturating_mul(2).saturating_add(3);
        let cycle = self.inner.poll.period.saturating_mul(u32::try_from(ticks).unwrap_or(u32::MAX));
        let owed_since = match (state.last, expected) {
            (Some(last), Some(expected)) => Some(last.max(expected)),
            (last, expected) => last.or(expected),
        };
        let overdue =
            owed_since.is_some_and(|since| since.elapsed() > self.poll_period().saturating_mul(2));
        Some((true, Some(cycle.as_secs()), overdue))
    }

    /// How old the fallback poll's last walk is, and how long an edit that kept its size and
    /// mtime can go unnoticed. `None` while nothing is polled.
    ///
    /// The bound is CONSERVATIVE, and one pass over every polled byte is not it. Verification
    /// reads a budget of bytes per tick and resumes a file where it stopped; a partial read
    /// keeps what it already has while the file's own stamp is unchanged, and the digest is
    /// compared only once the file has been read through. So an edit landing behind the offset
    /// a pass has already passed is not in that pass's bytes at all — it is seen by the NEXT
    /// full read, which is why the pass in flight, a whole pass after it, and the ticks that
    /// start and finish them are all inside the number a consumer is told.
    ///
    /// Two qualifications ride with it and cannot be dropped: the polled set has to stay
    /// finite and readable — a file that cannot be read is not verified at all — and the walk's
    /// own I/O is on top of this, since the number counts ticks rather than disk time.
    pub(crate) fn poll_report(&self) -> Option<(Option<Duration>, Duration)> {
        if !self.is_polling() && !self.is_partially_blind() {
            return None;
        }
        let state = *self.inner.poll_state.lock().unwrap_or_else(PoisonError::into_inner);
        let passes = state.bytes.div_ceil(self.inner.poll.verify_bytes.max(1)).max(1);
        let ticks = passes.saturating_mul(2).saturating_add(3);
        let cycle = self.inner.poll.period.saturating_mul(u32::try_from(ticks).unwrap_or(u32::MAX));
        Some((state.last.map(|last| last.elapsed()), cycle))
    }

    /// Some declared root exists and nothing watches it: it is found by polling.
    pub(crate) fn is_partially_blind(&self) -> bool {
        self.inner.is_partially_blind()
    }

    /// Whether the hub polls — all of the workspace, or its blind roots — and its last walk
    /// is older than twice the poll period: a poll that stopped happening vouches for nothing.
    pub(crate) fn poll_overdue(&self) -> bool {
        if !self.is_polling() && !self.is_partially_blind() {
            return false;
        }
        let last = self.inner.poll_state.lock().unwrap_or_else(PoisonError::into_inner).last;
        // A poll that was promised and never made is overdue exactly like one that stopped:
        // the thread that would have made it may have failed to start, and reading "never
        // walked" as "nothing to report" would vouch for a tree nobody has looked at.
        let owed_since = match (last, self.inner.poll_expected_since()) {
            (Some(last), Some(expected)) => Some(last.max(expected)),
            (last, expected) => last.or(expected),
        };
        owed_since.is_some_and(|since| since.elapsed() > self.poll_period().saturating_mul(2))
    }

    /// The configured poll period, for a reader deciding whether a poll is overdue.
    pub(crate) fn poll_period(&self) -> Duration {
        self.inner.poll.period
    }

    /// A hub that can watch nothing and polls on `poll`'s schedule, held short of setup
    /// until the guard releases it so a test can subscribe first.
    #[cfg(test)]
    pub(crate) fn start_polling(
        targets: Vec<WatchTarget>,
        poll: PollConfig,
    ) -> (Self, HubHoldGuard) {
        let hold = Arc::new(HubHold::new());
        let gate = Arc::clone(&hold);
        let hub = Self::start_seamed(
            targets,
            DEFAULT_CAPACITY,
            COVERAGE_TICK_PERIOD,
            false,
            Some(Arc::new(move || gate.wait())),
            Some(refuse_every_watch()),
            Vec::new(),
            poll,
            #[cfg(test)]
            BlindPollSeam::default(),
        );
        (hub, HubHoldGuard(hold))
    }

    /// Whether `cursor` has been told to reconcile, without acknowledging anything.
    #[cfg(test)]
    pub(crate) fn drain_peek(&self, cursor: SinkCursor) -> bool {
        self.materialize(cursor).rescan_required
    }

    /// Run one poll now and wait for it to finish.
    #[cfg(test)]
    pub(crate) fn poll_now(&self) -> bool {
        let polls = || self.inner.poll_state.lock().unwrap_or_else(PoisonError::into_inner).polls;
        let before = polls();
        if self.control().send(HubMsg::Tick).is_err() {
            return false;
        }
        let mut patience = test_support::Patience::new(
            test_support::STATE_CEILING,
            std::time::Duration::from_millis(5),
        );
        while patience.allows() {
            if polls() > before {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    /// Wait until the reconcile announcing the current blindness has been issued — it follows
    /// the first reading of every blind file.
    #[cfg(all(test, unix))]
    pub(crate) fn wait_until_blindness_announced(&self) {
        assert!(
            test_support::eventually(|| {
                !self.inner.blind_poll.reconcile_pending.load(Ordering::SeqCst)
            }),
            "the reconcile announcing the blind root never came",
        );
    }

    /// Whether [`Self::interrupt_waiters`] has run.
    pub(crate) fn is_closing(&self) -> bool {
        self.inner.lock_acc().closing
    }

    pub(crate) fn subscribe(&self) -> SinkCursor {
        // Read before taking the accumulator, so no path holds one of the two locks
        // while asking for the other.
        let blind = self.inner.is_blind_and_announced().then_some(DegradeReason::RewatchFailed);
        let id = self.inner.lock_acc().subscribe(blind.clone());
        // And read AGAIN, because those two lines are not one moment. A blind set published
        // between them belongs to a hub thread that flagged every cursor it could see — and
        // this one was not there yet — so without the second read a consumer walks away
        // clean over a declared root nothing is watching. Published before the flag, so the
        // orders that matter are covered both ways: either the flag found this cursor, or
        // this finds the publication.
        if blind.is_none() && self.inner.is_blind_and_announced() {
            self.inner.lock_acc().force_rescan(id, DegradeReason::RewatchFailed);
        }
        SinkCursor { id }
    }

    /// Replace one consumer's cursor, carrying whatever it still owes onto the new one, and
    /// report the PAIR that names that debt when there was one.
    ///
    /// Re-subscribing is not leaving. A consumer does it to take a fresh baseline — the
    /// resident does exactly this at the start of a rebuild — and that rebuild can fail,
    /// leaving the old state still being served. Letting the debt die with the old cursor
    /// would be settling it against a baseline that was never taken: the events the window
    /// was opened for are gone, and the only record that they were missed would go with it.
    ///
    /// The token is what a caller that DID take the baseline hands to
    /// [`Self::settle_carried_debt`] once its build succeeds. It is captured under the SAME
    /// hold of the accumulator that performs the carry: the loss is the number `carry_debt`
    /// wrote onto the fresh cursor, and the position is the one the fresh subscription gave
    /// it. Read back after `drop(acc)` instead, the loss could be renamed by a window raised
    /// in the gap, and the token would name a window this rebuild never answered; the second
    /// blind re-arm below moves neither (it writes only when nothing is owed), so it does not
    /// disturb the captured pair.
    pub(crate) fn resubscribe(&self, cursor: SinkCursor) -> (SinkCursor, Option<CarriedDebt>) {
        // Read before taking the accumulator, so no path holds one of the two locks while
        // asking for the other.
        let blind = self.inner.is_blind_and_announced().then_some(DegradeReason::RewatchFailed);
        let mut acc = self.inner.lock_acc();
        let carried = acc.debt_of(cursor.id);
        let delivered = acc.cursors.get(&cursor.id).and_then(|cursor| cursor.delivered);
        acc.unsubscribe(cursor.id);
        let (reason, loss) = carried.map_or((None, None), |(reason, loss)| (Some(reason), loss));
        let id = acc.subscribe(reason.or(blind.clone()));
        acc.carry_debt(id, loss, delivered);
        // Captured HERE, under the same hold as the carry: `loss` is what `carry_debt` wrote
        // and `pos` is where the fresh subscription put the cursor. Taking either back after
        // `drop(acc)` would let a window raised in the gap rename the loss and turn the token
        // into one for a reconcile this rebuild never answered.
        // Infallible: `subscribe` above inserted this cursor under the same hold, so the
        // `None` arm of a silent fallback (a fabricated position) is unreachable — and were
        // it ever reached, a fabricated position would make the token read as settled against
        // a baseline that never covered it: a false SETTLE, the direction that loses events.
        let pos = acc.cursors.get(&id).map(|cursor| cursor.pos).expect("just subscribed");
        let token = loss.map(|loss| CarriedDebt { loss, pos });
        drop(acc);
        // The same second read as in [`Self::subscribe`], for the same gap between the two
        // locks. It moves neither half of the captured pair: a blind re-arm writes only onto a
        // cursor that owes nothing, and this one carries a debt.
        if blind.is_none() && self.inner.is_blind_and_announced() {
            self.inner.lock_acc().force_rescan(id, DegradeReason::RewatchFailed);
        }
        (SinkCursor { id }, token)
    }

    /// Settle a debt [`Self::resubscribe`] carried onto `cursor`, if that cursor still holds
    /// exactly that PAIR — the loss AND the position the carry captured. Says whether it was
    /// settled.
    ///
    /// For the caller whose re-subscription has since been justified — a rebuild that read the
    /// tree whole. The pair is the guard: a loss names the window, and the position says no cut
    /// has widened it since (any movement of the position while a debt is live is a `make_room`
    /// cut, and that debt is not this settle's to close); a window raised after the carry under
    /// a new loss is refused too. Conditional on purpose: see
    /// [`Accumulator::settle_carried_debt`].
    pub(crate) fn settle_carried_debt(&self, cursor: SinkCursor, carried: &CarriedDebt) -> bool {
        self.inner.lock_acc().settle_carried_debt(cursor.id, carried)
    }

    /// Drop a cursor and reclaim any entries it was the last to hold back. For a consumer
    /// that is gone; one that is coming back uses [`Self::resubscribe`].
    pub(crate) fn unsubscribe(&self, cursor: SinkCursor) {
        self.inner.lock_acc().unsubscribe(cursor.id);
    }

    /// Return the changes newer than `cursor`'s last position and advance it.
    /// Cursors are independent: draining one never affects another's view.
    pub(crate) fn drain(&self, cursor: SinkCursor) -> DrainBatch {
        self.inner.lock_acc().drain(cursor.id)
    }

    /// Materialize this cursor's next batch without advancing it. The caller acknowledges the
    /// exact checkpoint only after its fenced apply succeeds.
    pub(crate) fn materialize(&self, cursor: SinkCursor) -> DrainBatch {
        self.inner.lock_acc().materialize(cursor.id)
    }

    pub(crate) fn acknowledge(&self, batch: &DrainBatch) {
        self.inner.lock_acc().acknowledge(batch);
    }

    /// What this hub can still deliver of the losses it has issued.
    pub(crate) fn loss_horizon(&self) -> LossHorizon {
        self.inner.lock_acc().loss_horizon()
    }

    /// Reported health: the accumulator's transient reason, or — once that has been
    /// acknowledged away — the standing fact that something declared is unwatched.
    ///
    /// The transient reason wins while it lasts because it is the more urgent of the
    /// two: it names an unread window, whereas blindness names a subtree the consumer's
    /// own periodic scan already covers. Nothing here holds one lock while taking the
    /// other; the accumulator guard is released by the end of its own statement.
    pub(crate) fn health(&self) -> Health {
        let health = self.inner.lock_acc().health();
        match health {
            Health::Healthy if self.inner.is_partially_blind() => {
                Health::Degraded(DegradeReason::RewatchFailed)
            }
            health => health,
        }
    }

    /// Health as it concerns ONE consumer, for deciding between the event stream and a
    /// full scan.
    ///
    /// The hub's own condition is everyone's: a watch that never armed, or a declared
    /// root nothing is watching, means the stream is incomplete no matter who is asking.
    /// An outstanding reconcile debt is not — it belongs to the cursor that owes it, and
    /// answering it to everybody is how one consumer that stopped draining used to put
    /// every other consumer on the slow path for the life of the daemon.
    ///
    /// [`Self::health`] stays for reporting the hub itself.
    pub(crate) fn health_for(&self, cursor: Option<SinkCursor>) -> Health {
        let health = self.inner.lock_acc().health_for(cursor.map(|cursor| cursor.id));
        match health {
            Health::Healthy if self.inner.is_partially_blind() => {
                Health::Degraded(DegradeReason::RewatchFailed)
            }
            health => health,
        }
    }

    pub(crate) fn events_seen(&self) -> u64 {
        self.inner.lock_acc().events_seen
    }

    /// Ask every live cursor to reconcile: used by a consumer whose periodic scan
    /// found drift the event stream never delivered (a lossy backend). Recoverable
    /// like any other transient miss — health clears once all cursors acknowledge.
    /// Entries are kept; the caller applies the drift it already found.
    pub(crate) fn degrade_external(&self) {
        self.inner.lock_acc().enter_rescan(false, DegradeReason::ReconcileMiss);
        self.inner.notify();
    }

    /// Whether the watch is armed. False means setup is still in flight or failed.
    ///
    /// Point-in-time, for the sink's admission gate (`hub_is_feeding`) and for status
    /// reporting: a caller that has to WAIT for readiness uses [`Self::wait_until_watching`]
    /// instead.
    pub(crate) fn is_watching(&self) -> bool {
        self.inner.watching.load(Ordering::SeqCst)
    }

    /// Block until setup settles (watch armed or failed) or `timeout` elapses, and say
    /// WHICH of the three happened. Sinks call this instead of a bare `is_watching`
    /// check so they do not race the asynchronous setup.
    /// Kept for tests, which drive a hub with no daemon around it. Background code states
    /// its stop: the form without a predicate would let an owner sleep out a whole slice
    /// after it was told to leave.
    #[cfg(test)]
    pub(crate) fn watch_readiness(&self, timeout: Duration) -> WatchReadiness {
        self.watch_readiness_or(timeout, || false)
    }

    /// [`Self::watch_readiness`] that also gives up once `stopped` holds, re-checked on every
    /// wake. An owner whose daemon is leaving has no use for a watch that is still arming, and
    /// the answer to "will this watch arm for me" is then the same `Failed` a hub that cannot
    /// be set up gives. The hub's own `closing` stays the second barrier, not the only one:
    /// whichever of the two is raised first releases the wait.
    pub(crate) fn watch_readiness_or(
        &self,
        timeout: Duration,
        stopped: impl Fn() -> bool,
    ) -> WatchReadiness {
        let deadline = Instant::now() + timeout;
        let mut acc = self.inner.lock_acc();
        loop {
            if self.inner.watching.load(Ordering::SeqCst) {
                return WatchReadiness::Armed;
            }
            if acc.setup_failed || acc.closing || stopped() {
                return WatchReadiness::Failed;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                // Both re-read at the deadline: either can have settled while the last
                // wait was expiring, and reporting `NotYet` over a settled hub would
                // send the caller back to wait for something that already happened.
                return if self.inner.watching.load(Ordering::SeqCst) {
                    WatchReadiness::Armed
                } else if acc.setup_failed {
                    WatchReadiness::Failed
                } else {
                    WatchReadiness::NotYet
                };
            }
            let (guard, _) = self
                .inner
                .wake
                .wait_timeout(acc, remaining)
                .unwrap_or_else(|poison| poison.into_inner());
            acc = guard;
        }
    }

    /// Whether the watch armed. Kept alongside the three-state form because it is what every
    /// test asks: a test drives a hub that arms in milliseconds and has nothing to decide
    /// between "not yet" and "never". The wait is on a condition variable, so it wakes when the
    /// watch arms; the ceiling only bounds a watch that never does.
    #[cfg(test)]
    pub(crate) fn wait_until_watching(&self) -> bool {
        self.watch_readiness(test_support::STATE_CEILING) == WatchReadiness::Armed
    }

    /// [`Self::wait_until_watching`] with no bound on the wait. Setup settles by an event
    /// (armed, failed or closing), and each of those wakes this loop.
    #[cfg(test)]
    pub(crate) fn wait_until_watching_unbounded(&self) -> bool {
        let mut acc = self.inner.lock_acc();
        loop {
            if self.inner.watching.load(Ordering::SeqCst) {
                return true;
            }
            if acc.setup_failed || acc.closing {
                return false;
            }
            acc = self.inner.wake.wait(acc).unwrap_or_else(|poison| poison.into_inner());
        }
    }

    /// The accumulator's generation right now.
    ///
    /// A sink that goes dormant reads this to say what it has already been told about: without
    /// it the generation it waits on is whatever it last happened to observe, and a batch that
    /// arrived before it went dormant would answer as work that arrived after.
    pub(crate) fn generation(&self) -> u64 {
        self.inner.lock_acc().generation
    }

    /// Block until the accumulator advances past `since` or `timeout` elapses,
    /// then return the current generation.
    ///
    /// Kept for tests only, for the same reason as [`Self::watch_readiness`]: a background
    /// sink states the stop it is to leave on, so the predicate-less form has no production
    /// caller left.
    #[cfg(test)]
    pub(crate) fn wait_for_change(&self, since: u64, timeout: Duration) -> u64 {
        self.wait_for_change_or(since, timeout, || false)
    }

    /// [`Self::wait_for_change`] that also returns once `woken` holds, re-checked on every
    /// [`Self::wake_waiters`]. For an owner whose next deadline can move while it sleeps —
    /// work owed by someone else's thread — and who cannot wait out a whole slice for it.
    pub(crate) fn wait_for_change_or(
        &self,
        since: u64,
        timeout: Duration,
        woken: impl Fn() -> bool,
    ) -> u64 {
        let deadline = Instant::now() + timeout;
        let mut acc = self.inner.lock_acc();
        loop {
            if acc.generation > since || acc.closing || woken() {
                return acc.generation;
            }
            // A condition variable may wake without a signal at all, and every
            // signal on this one is shared by every sink. Returning on the wake
            // itself would report "there is work" on a generation that never moved,
            // and the caller's answer to that is a full drain-and-apply pass.
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return acc.generation;
            };
            let (guard, _) = self
                .inner
                .wake
                .wait_timeout(acc, remaining)
                .unwrap_or_else(|poison| poison.into_inner());
            acc = guard;
        }
    }

    /// Wakes delivered to sinks so far. See [`HubInner::notifications`].
    #[cfg(test)]
    pub(crate) fn notifications(&self) -> u64 {
        self.inner.notifications.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(super) fn ingest_for_test(&self, res: Result<Event, watch_backend::Error>) {
        // Re-watch requests are the caller's job; tests that need real subtree
        // watching drive the live watcher through `start` instead.
        let _rewatch = self.inner.ingest_event(res);
    }

    /// Report `path` as gone, exactly as the backend would, and classify it the way a real
    /// event is classified — the kind is re-derived from the disk, not asserted here.
    ///
    /// For a stand that needs ONE named path in the drain and is not itself about whether
    /// the platform reports it. A real removal is reported at the platform's discretion:
    /// under load FSEvents has been measured naming a directory's descendants while never
    /// naming the directory above them, so a stand that removes a tree and waits for the
    /// entry it wants ends up measuring which events the day's scheduling produced. What
    /// the backend does report is pinned where it belongs, by this module's own tests.
    #[cfg(test)]
    pub(crate) fn deliver_vanished_for_test(&self, path: &Path) {
        self.ingest_for_test(Ok(Event {
            kind: EventKind::Remove(watch_backend::event::RemoveKind::Folder),
            paths: vec![path.to_path_buf()],
            attrs: Default::default(),
        }));
    }

    /// Report a content write to `path`, exactly as the backend would, and take it in before
    /// returning: `seq()` has moved past every fact read earlier when this comes back.
    ///
    /// For a stand that needs a fact NEWER than a given read. Waiting on a real write cannot
    /// say which of the write's backend events satisfied the wait, and a late event of an
    /// earlier write would stand in for it.
    #[cfg(test)]
    pub(crate) fn deliver_modified_for_test(&self, path: &Path) {
        self.ingest_for_test(Ok(Event {
            kind: EventKind::Modify(watch_backend::event::ModifyKind::Data(
                watch_backend::event::DataChange::Content,
            )),
            paths: vec![path.to_path_buf()],
            attrs: Default::default(),
        }));
    }

    /// Report a backend error, exactly as the backend would: the stream lapsed, and every
    /// cursor then listening shares the one window that opens.
    #[cfg(test)]
    pub(crate) fn deliver_backend_error_for_test(&self) {
        self.ingest_for_test(Err(watch_backend::Error::generic("the backend lost its stream")));
    }

    /// Number of registered cursors. Used by tests to wait deterministically for a
    /// sink to subscribe instead of sleeping a guessed interval.
    #[cfg(test)]
    pub(crate) fn active_cursor_count(&self) -> usize {
        self.inner.lock_acc().cursors.len()
    }

    /// Whether a blind-root poller thread exists right now.
    #[cfg(all(test, unix))]
    pub(crate) fn blind_poll_running(&self) -> bool {
        self.inner.blind_poll.running.load(Ordering::SeqCst)
    }

    /// How many fallback polls have landed, for a test that must see one stop happening.
    #[cfg(test)]
    pub(crate) fn poll_count(&self) -> u64 {
        self.inner.poll_state.lock().unwrap_or_else(PoisonError::into_inner).polls
    }

    #[cfg(test)]
    pub(crate) fn tick_count(&self) -> u64 {
        self.inner.ticks.load(Ordering::Relaxed)
    }

    /// Re-arms this hub decided on its own — by tick or by declaration, never by an
    /// explicit `rearm` from a caller.
    #[cfg(test)]
    pub(crate) fn self_rearm_count(&self) -> u64 {
        self.inner.rearms.load(Ordering::Relaxed)
    }

    /// Distinct paths held for cursors that have not drained them yet.
    #[cfg(test)]
    pub(crate) fn undrained_paths(&self) -> usize {
        self.inner.lock_acc().entries.len()
    }

    /// Reconcile REQUESTS, including those a consumer never distinguishes: `drain`
    /// closes the idempotence window, so repeats cost a full walk each.
    #[cfg(test)]
    pub(crate) fn rescan_request_count(&self) -> u64 {
        self.inner.lock_acc().rescans_requested
    }

    /// Run one coverage tick and wait for it to finish, without waiting out the
    /// period. Returns false if the hub thread is gone.
    #[cfg(test)]
    pub(crate) fn tick_now(&self) -> bool {
        let before = self.tick_count();
        if self.control().send(HubMsg::Tick).is_err() {
            return false;
        }
        let mut patience = test_support::Patience::new(
            test_support::STATE_CEILING,
            std::time::Duration::from_millis(5),
        );
        while patience.allows() {
            if self.tick_count() > before {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    /// Drive the exact transition the re-watch error branch takes. A real
    /// `watcher.watch` failure cannot be injected without a mock backend, so tests
    /// exercise the state transition directly.
    #[cfg(test)]
    pub(super) fn trigger_rewatch_failure_for_test(&self) {
        self.inner
            .note_rewatch_failed(Path::new("/unwatchable"), &watch_backend::Error::generic("test"));
    }
}
