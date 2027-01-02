use super::*;

pub(super) struct HubInner {
    pub(super) disk_gate: ide_host_core::WorkspaceDiskGate,
    pub(super) deferred_disk_epoch: AtomicU64,
    pub(super) acc: Mutex<Accumulator>,
    /// Signalled when there is new work to drain, or setup has settled.
    pub(super) wake: Condvar,
    /// How many times sinks were woken. A wake that carries no new work costs a
    /// consumer a full drain-and-apply pass, and the cost is invisible in the
    /// accumulator: a wake without a generation bump leaves no trace there. The
    /// counter is the only observable that separates "nothing was recorded" from
    /// "nothing was recorded and nobody was disturbed".
    pub(super) notifications: AtomicU64,
    /// Subtrees the hub does not speak for, fixed when the hub is created.
    ///
    /// On the inner, not in the watch targets: `Scope` is rebuilt from the targets on
    /// every re-arm, and `ensure_roots` is called by consumers that know the scan
    /// roots but nothing about the cache layout (the graph builder, the diagnostics
    /// lifecycle). Carrying the exclusions in the target list would let any of them
    /// drop the exclusions by simply not knowing to pass them.
    pub(super) excluded: Vec<PathBuf>,
    /// The user's `[source].exclude`. Unlike `excluded`, it follows the project: a
    /// consumer that re-declares the roots re-declares these with them
    /// ([`WorkspaceChangeHub::ensure_scope`]), and the backend door reads it on every arm.
    pub(super) user_excluded: Arc<RwLock<ExcludedPaths>>,
    /// Events dropped because they landed in an excluded subtree. Diagnostic only:
    /// a workspace whose cache is being written constantly is otherwise
    /// indistinguishable from a quiet one.
    pub(super) excluded_events: AtomicU64,
    /// Set once the recursive watch is armed; false until the hub thread finishes
    /// setup (or forever, if setup failed).
    pub(super) watching: AtomicBool,
    /// Set by the notify callback when the bounded channel is full: events were
    /// dropped, so the hub thread must trigger a reconcile. Non-locking, so the
    /// callback never blocks.
    pub(super) channel_overflow: AtomicBool,
    /// Set when events were deferred across a disk transaction or dropped on
    /// overflow/rescan so the next `coverage_tick` reconciles watches and re-discovers
    /// symlink doors under standing recursive roots.
    pub(super) watches_reconcile_needed: AtomicBool,
    /// `(canonical path, recursive)` of the currently-armed watch targets,
    /// published by the hub thread at setup and after every re-arm, so a consumer
    /// can compare a project snapshot's targets against the live set without a
    /// control roundtrip.
    pub(super) watched_roots: Mutex<Vec<(PathBuf, bool)>>,
    /// What the hub takes into work. Set before the thread starts (events may
    /// arrive before setup finishes) and re-derived on every re-arm.
    pub(super) scope: Mutex<Scope>,
    /// How often the hub re-checks that its declared coverage is still live. A field,
    /// not a constant: a test that waited the production interval would be unusable,
    /// and a globally swappable constant would be shared state between parallel tests.
    pub(super) tick_period: Duration,
    /// Coverage ticks that ran, and re-arms they caused. Both are needed: a tick that
    /// merely happens proves nothing, and a re-arm that never happens is exactly the
    /// failure this node exists to prevent.
    pub(super) ticks: AtomicU64,
    pub(super) rearms: AtomicU64,
    /// The fallback poll's cadence and read budget, and what it has done (see [`run_polling`]).
    pub(super) poll: PollConfig,
    pub(super) polling: AtomicBool,
    pub(super) poll_state: Mutex<PollStatus>,
    /// The poll of declared roots that exist and are not watched, while the rest is.
    pub(super) blind_poll: BlindPoll,
    /// The declaration the THREAD stands on, published by it after every declaration it
    /// applies. `ensure_roots` compares against this, not against the armed set: a target the
    /// backend could not take is a gap the hub repairs itself, and comparing coverage would
    /// make every rebuild re-declare, re-arm and hand every consumer a reconcile — one
    /// rebuild per reconcile, for ever. Compared by placed spelling AND mode: an alias swap
    /// keeps the canonical path and would otherwise pass unnoticed.
    pub(super) declared_published: Mutex<Vec<WatchTarget>>,
    /// From when the hub owes an observation it has not made yet: the moment it entered the
    /// fallback poll, or the moment a declared root went blind. A poll that was promised and
    /// never happened is overdue exactly like one that stopped happening — without this, a
    /// poller whose thread never started reads as "fresh" for ever.
    pub(super) poll_expected_since: Mutex<Option<Instant>>,
    /// Declared targets that exist and are not watched. DERIVED from the declaration and
    /// the armed set on every change to either, never accumulated: a target can leave the
    /// declaration without ever arming (a topology rebuild drops an extension, and a
    /// re-arm only ever arms what is now desired), and an accumulated set would keep the
    /// hub degraded for the life of the daemon over a root nobody declares any more.
    pub(super) blind_targets: Mutex<Vec<PathBuf>>,
    /// A [`WorkspaceChangeHub::start_manual`] hub: no thread stands behind its declaration.
    #[cfg(test)]
    pub(super) manual: bool,
}

impl HubInner {
    pub(super) fn defer_disk_classification(&self) {
        self.watches_reconcile_needed.store(true, Ordering::Release);
        let epoch = self.disk_gate.epoch();
        if self.deferred_disk_epoch.swap(epoch, Ordering::SeqCst) == epoch {
            return;
        }
        if self.lock_acc().enter_rescan_for_listeners(DegradeReason::Rearmed) {
            self.notify();
        }
    }

    /// Publish the armed targets' `(resolved-at-arm, recursive)` pairs for cheap
    /// comparisons by [`WorkspaceChangeHub::ensure_roots`]. Targets whose
    /// `watch()` failed are not included, so a retry re-arms them.
    ///
    /// DECLARED targets only. `ensure_roots` compares this list against the set it is
    /// about to declare, and a watch the declaration does not name — a door an event
    /// revealed — would read as a permanent difference: a re-arm, and the rescan it costs
    /// every consumer, on every call for as long as the door stands.
    pub(super) fn publish_watched_roots(&self, armed: &[ArmedTarget]) {
        let pairs: Vec<(PathBuf, bool)> = armed
            .iter()
            .filter(|entry| entry.is_declared())
            .map(|entry| (entry.resolved().to_path_buf(), entry.target().recursive))
            .collect();
        *self.watched_roots.lock().unwrap_or_else(PoisonError::into_inner) = pairs;
    }

    /// The declaration the thread stands on right now.
    pub(super) fn accepted_declaration(&self) -> Vec<WatchTarget> {
        self.declared_published.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Publish the declaration the thread has just applied. The ONLY writer is the thread:
    /// a declaration recorded before the thread accepted it would let the next identical
    /// request answer "already declared" over a set nothing stands on.
    pub(super) fn accept_declaration(&self, declared: &[WatchTarget]) {
        *self.declared_published.lock().unwrap_or_else(PoisonError::into_inner) = declared.to_vec();
    }

    /// Record (or clear) the moment from which an observation is owed but not yet made.
    pub(super) fn expect_poll_from(&self, at: Option<Instant>) {
        *self.poll_expected_since.lock().unwrap_or_else(PoisonError::into_inner) = at;
    }

    pub(super) fn poll_expected_since(&self) -> Option<Instant> {
        *self.poll_expected_since.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn lock_acc(&self) -> std::sync::MutexGuard<'_, Accumulator> {
        self.acc.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn scope(&self) -> Scope {
        self.scope.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Wake the sinks. The single door: a bare `wake.notify_all()` elsewhere would
    /// not be counted, and an uncounted wake is exactly the one that spins a sink.
    /// The only way a `Scope` is built after construction: it carries the hub's own
    /// exclusions, so a caller that re-arms with a new root set cannot drop them.
    pub(super) fn scope_from(&self, targets: &ResolvedTargets) -> Scope {
        Scope::from_targets_scoped(targets, &self.excluded, &self.user_excluded())
    }

    pub(super) fn user_excluded(&self) -> ExcludedPaths {
        self.user_excluded.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Note an event dropped for landing in an excluded subtree.
    pub(super) fn note_excluded(&self, path: &Path) {
        let total = self.excluded_events.fetch_add(1, Ordering::Relaxed) + 1;
        tracing::trace!(path = %path.display(), total, "change hub dropped an event inside an excluded root");
        if total.is_multiple_of(1024) {
            tracing::debug!(total, "change hub keeps dropping events inside an excluded root");
        }
    }

    pub(super) fn notify(&self) {
        self.notifications.fetch_add(1, Ordering::Relaxed);
        self.wake.notify_all();
    }

    pub(super) fn set_scope(&self, scope: Scope) {
        *self.scope.lock().unwrap_or_else(PoisonError::into_inner) = scope;
    }

    /// If the notify callback reported a dropped-event overflow, fold it into the
    /// reconcile path once.
    pub(super) fn drain_channel_overflow(&self) {
        if self.channel_overflow.swap(false, Ordering::Relaxed) {
            self.watches_reconcile_needed.store(true, Ordering::Release);
            self.lock_acc().enter_rescan(true, DegradeReason::Overflow);
            self.notify();
        }
    }

    /// A newly-created subtree could not be added to the recursive watch, so it
    /// may miss further changes. Ask consumers to reconcile (recoverable, like a
    /// runtime error) rather than silently going blind. Entries stay: what is
    /// already tracked is still valid; only the un-watched subtree is at risk.
    pub(super) fn note_rewatch_failed(&self, dir: &Path, error: &watch_backend::Error) {
        tracing::warn!(
            ?dir,
            "change hub could not extend watch to new subtree; drift there may be missed: {error}"
        );
        self.lock_acc().enter_rescan(false, DegradeReason::RewatchFailed);
        self.notify();
    }

    /// The watch was extended over a directory an event revealed, and the backend charged
    /// the stream that was already running for it: everything that happened anywhere in the
    /// watched tree between that stream's stop and the new one's start was dropped and will
    /// never be delivered.
    ///
    /// A successful arm, and still a loss — which is why no other reporter here covers it.
    /// The blind set answers the OPPOSITE case, a target that failed to arm, and it reports
    /// only the transition into blindness; a re-arm pays its own debt at the end of
    /// `apply_rearm`; and the arm itself, being a success, tells nobody anything.
    /// Owed to whoever was listening ACROSS the window: a cursor taken afterwards begins
    /// where the window ended, and a hub nobody has subscribed to has lost nothing for
    /// anyone. Asked and answered under one hold of the accumulator, so the last cursor
    /// cannot leave between the question and the debt.
    pub(super) fn note_arming_window(&self, dir: &Path) {
        if !self.lock_acc().enter_rescan_for_listeners(DegradeReason::Rearmed) {
            return;
        }
        tracing::debug!(
            ?dir,
            "change hub restarted the watch stream to reach a new subtree; \
             consumers reconcile the window that cost"
        );
        self.notify();
    }

    /// A target that could not be placed leaves a subtree unwatched under a path
    /// nobody downstream can even name, unlike a root that merely failed to arm —
    /// there the path is known and a later re-arm retries it.
    ///
    /// What this buys is ONE forced reconcile, not standing ill health: `drain`
    /// clears the reason once every cursor has acknowledged that round, while the
    /// dropped target stays dropped. Standing ill health has exactly one carrier
    /// here, `setup_failed`, and it means the hub is unusable — spending it on a
    /// partial drop would cost every consumer the event stream it still has, to
    /// describe a subtree the periodic reconcile already covers. So: nothing
    /// derived before the drop is trusted, and coverage afterwards is the
    /// reconciler's, the same bargain an unarmable root gets.
    pub(super) fn note_unplaced_targets(&self) {
        self.lock_acc().enter_rescan(false, DegradeReason::WatcherSetup);
        self.notify();
    }

    /// Is anything declared, present and unwatched right now?
    pub(super) fn is_partially_blind(&self) -> bool {
        !self.blind_targets.lock().unwrap_or_else(PoisonError::into_inner).is_empty()
    }

    /// Blind, and the reconcile announcing it already issued. A newcomer is handed a reconcile
    /// of its own only then; before, the announcement that follows the first reading flags it.
    pub(super) fn is_blind_and_announced(&self) -> bool {
        self.is_partially_blind() && !self.blind_poll.reconcile_pending.load(Ordering::SeqCst)
    }

    pub(super) fn note_poll(&self, poller: &Poller) {
        let mut state = self.poll_state.lock().unwrap_or_else(PoisonError::into_inner);
        state.last = Some(Instant::now());
        state.polls += 1;
        state.bytes = poller.bytes();
    }

    pub(super) fn mark_setup_failed(&self) {
        self.lock_acc().setup_failed = true;
        self.notify();
    }

    /// Hand the hub to its poll thread and announce the failure in ONE order: the poll flag
    /// first, the failure second. A waiter waking on `setup_failed` is being handed to the
    /// poll, and an instant where the failure is visible while the poll is not reads as "no
    /// watch and no poll" — which is the state a sink must never enable watcher mode over
    /// (github#186, github#187). The one failure that truly has no poll behind it — a thread
    /// the OS refused to start — keeps [`Self::mark_setup_failed`] alone.
    pub(super) fn mark_polling_setup_failed(&self) {
        self.polling.store(true, Ordering::SeqCst);
        self.mark_setup_failed();
    }

    pub(super) fn mark_watching(&self) {
        self.watching.store(true, Ordering::SeqCst);
        // Bump generation under the lock so `wait_until_watching` wakers re-check.
        self.lock_acc().generation += 1;
        self.notify();
    }
}

impl HubInner {
    pub(super) fn new(
        placed: &ResolvedTargets,
        cap: usize,
        tick_period: Duration,
        excluded: Vec<PathBuf>,
        user_excluded: ExcludedPaths,
        poll: PollConfig,
        #[cfg(test)] blind_poll_seam: BlindPollSeam,
    ) -> Arc<Self> {
        Arc::new(HubInner {
            disk_gate: Default::default(),
            deferred_disk_epoch: AtomicU64::new(u64::MAX),
            acc: Mutex::new(Accumulator::new(cap)),
            wake: Condvar::new(),
            notifications: AtomicU64::new(0),
            watching: AtomicBool::new(false),
            channel_overflow: AtomicBool::new(false),
            watches_reconcile_needed: AtomicBool::new(false),
            watched_roots: Mutex::new(Vec::new()),
            // A starting value only; the hub thread re-derives it right before
            // arming, so the relative spellings are resolved against the same
            // current directory the backend will use.
            scope: Mutex::new(Scope::from_targets_scoped(placed, &excluded, &user_excluded)),
            excluded,
            user_excluded: Arc::new(RwLock::new(user_excluded)),
            excluded_events: AtomicU64::new(0),
            tick_period,
            ticks: AtomicU64::new(0),
            rearms: AtomicU64::new(0),
            poll,
            polling: AtomicBool::new(false),
            poll_state: Mutex::new(PollStatus::default()),
            poll_expected_since: Mutex::new(None),
            blind_poll: BlindPoll {
                #[cfg(test)]
                cannot_start: blind_poll_seam.cannot_start,
                #[cfg(test)]
                gate: blind_poll_seam.gate,
                #[cfg(test)]
                announce: blind_poll_seam.announce,
                ..BlindPoll::default()
            },
            // Placed, like every later declaration: the record is compared against
            // those, and a raw spelling would never equal its own placed form.
            declared_published: Mutex::new(placed.as_slice().to_vec()),
            blind_targets: Mutex::new(Vec::new()),
            #[cfg(test)]
            manual: false,
        })
    }
}
