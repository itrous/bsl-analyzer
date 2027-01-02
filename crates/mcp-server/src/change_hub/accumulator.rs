use super::*;

/// Per-cursor state held by the accumulator.
pub(super) struct CursorState {
    /// The last sequence number this cursor has drained through.
    pub(super) pos: u64,
    /// This cursor's own outstanding reconcile debt, WITH the reason it was incurred;
    /// delivered once on the next drain, then cleared. Carrying the reason here rather
    /// than only in the shared window is what lets a debt exist for one consumer alone —
    /// a debt nobody can name is a debt no health can report.
    pub(super) pending: Option<DegradeReason>,
    /// The identity of the loss `pending` is about, issued when the debt was incurred. Held
    /// per cursor because that is where the two kinds differ: one shared window gives every
    /// cursor the same number, and a cursor cut out of its own entries gets one nobody else
    /// carries.
    pub(super) loss: Option<u64>,
    /// The loss of the reconcile batch this cursor's consumer has taken and not acknowledged.
    ///
    /// A consumer records a loss between taking its batch and acknowledging it, and a newer
    /// window renames `loss` in that interval. Without this, a loss still in a consumer's hands
    /// would read as one no cursor can deliver any more.
    pub(super) delivered: Option<u64>,
}

/// Bounded, seq-tagged accumulator. Entries coalesce by canonical path so the map
/// is bounded by the number of distinct *undrained* dirty paths, not the event
/// rate or the daemon's lifetime.
pub(super) struct Accumulator {
    pub(super) entries: HashMap<PathBuf, ChangeEntry>,
    pub(super) cursors: HashMap<u64, CursorState>,
    next_cursor_id: u64,
    pub(super) cap: usize,
    /// Next sequence number to assign. Monotonic across the hub's lifetime; a
    /// path's seq moves forward on every update so a lagging cursor still sees
    /// its latest state.
    pub(super) next_seq: u64,
    /// Bumped when there is new work for sinks to drain (a recorded change, an
    /// entered-rescan transition, or setup completion), so sink threads sleep on
    /// the condvar and wake only when needed — never per dropped overflow event.
    pub(super) generation: u64,
    /// Monotonic count of raw watcher events observed, for observability.
    pub(super) events_seen: u64,
    /// The active reconcile reason, or `None` when healthy. Set when the hub
    /// enters a rescan; cleared once every live cursor has acknowledged.
    pub(super) degrade_reason: Option<DegradeReason>,
    /// Set once if the watcher could not be set up. Permanent for the hub's life.
    pub(super) setup_failed: bool,
    /// Every reconcile REQUEST, not every reconcile a consumer sees. `enter_rescan`
    /// collapses repeats inside an open window, and `drain` closes that window, so
    /// external state cannot tell one request per tick from one per target — while
    /// the cost is real: a consumer answers each with a full tree walk.
    pub(super) rescans_requested: u64,
    /// Losses issued: reconcile windows raised, and cursors cut out of entries they had not
    /// drained. Distinct from `rescans_requested`, which counts what was ASKED for — a lag is
    /// nobody's request and still costs the cursor it hit a full reconcile.
    pub(super) losses_issued: u64,
    /// The identity of the shared window that is open, as its cursors were handed it. A
    /// newcomer that inherits the window inherits THIS, never the counter: the counter also
    /// moves for losses of single cursors, and one loss under two names is two events to a
    /// consumer.
    window_loss: Option<u64>,
    /// The daemon is going away: every wait returns at once instead of sleeping out its
    /// timeout, so an owner parked here learns of the stop immediately.
    pub(super) closing: bool,
}

impl Accumulator {
    pub(super) fn new(cap: usize) -> Self {
        Self {
            entries: HashMap::new(),
            cursors: HashMap::new(),
            next_cursor_id: 1,
            cap,
            next_seq: 1,
            generation: 0,
            events_seen: 0,
            degrade_reason: None,
            setup_failed: false,
            rescans_requested: 0,
            losses_issued: 0,
            window_loss: None,
            closing: false,
        }
    }

    pub(super) fn max_seq(&self) -> u64 {
        self.next_seq - 1
    }

    pub(super) fn subscribe(&mut self, force: Option<DegradeReason>) -> u64 {
        let id = self.next_cursor_id;
        self.next_cursor_id += 1;
        // A cursor born during an active rescan window must still be told to
        // reconcile; one born while healthy starts clean. `force` carries the standing
        // reasons the window does not — a declared root nothing is watching outlives the
        // window that announced it.
        //
        // Only the SHARED window is inherited. A debt belonging to one lagging cursor is
        // not a loss of the stream: nothing was dropped before this cursor existed that
        // anyone else still holds, so charging it a full reconcile would be charging it
        // for somebody else's silence.
        //
        // And only while somebody is still INSIDE it. A window raised over an empty cursor
        // set belongs to nobody: there was no consumer to lose anything, and nobody who
        // could acknowledge it away, so handing it to whoever arrives next would charge a
        // full reconcile for a window that ended before they existed. The reason itself
        // stands — `health` reports the hub's condition to a status caller whether or not
        // anyone is there to be owed.
        let owed = self.cursors.values().any(|cursor| {
            matches!(&cursor.pending, Some(reason) if *reason != DegradeReason::CursorLagged)
        });
        let forced = force.is_some();
        let pending = force.or_else(|| owed.then(|| self.degrade_reason.clone()).flatten());
        // A debt inherited from the window that is still open is that window's loss, and a
        // debt forced on a newcomer is one of its own.
        let inherited = (owed && !forced).then_some(self.window_loss).flatten();
        let loss = pending.as_ref().map(|_| {
            inherited.unwrap_or_else(|| {
                self.losses_issued += 1;
                self.losses_issued
            })
        });
        self.cursors
            .insert(id, CursorState { pos: self.max_seq(), pending, loss, delivered: None });
        id
    }

    pub(super) fn unsubscribe(&mut self, id: u64) {
        self.cursors.remove(&id);
        self.close_window_if_settled();
        self.reclaim();
    }

    /// What this cursor still owes, if anything, and the identity of that loss.
    pub(super) fn debt_of(&self, id: u64) -> Option<(DegradeReason, Option<u64>)> {
        self.cursors
            .get(&id)
            .and_then(|cursor| cursor.pending.clone().map(|reason| (reason, cursor.loss)))
    }

    /// Put a debt carried over from another cursor on `id`, under the identity it was issued
    /// with: the loss did not happen again because the consumer changed cursors. A batch the
    /// consumer took from the old cursor is still in its hands, and goes along too.
    pub(super) fn carry_debt(&mut self, id: u64, loss: Option<u64>, delivered: Option<u64>) {
        let Some(cursor) = self.cursors.get_mut(&id) else { return };
        if let Some(loss) = loss {
            cursor.loss = Some(loss);
        }
        cursor.delivered = delivered;
    }

    /// Settle the debt carried onto `id` by [`Self::carry_debt`], provided the cursor still
    /// holds EXACTLY that debt — the pair the carry captured. Says whether it did.
    ///
    /// A rebuild that took a fresh cursor and then succeeded has answered the reconcile the
    /// carried debt was for: its baseline scan read the tree. Settling it is what keeps the
    /// following reads on the event stream rather than paying a full walk, window after
    /// window, for a loss the build already covered.
    ///
    /// The pair is the whole guard, and each half refuses a different world:
    ///
    /// - a cursor that owes nothing or one the accumulator never issued holds no pair at all;
    /// - a cursor whose debt has since been REPLACED (a lag, a dropped event, blindness) no
    ///   longer carries the loss — the token names a window this call knows nothing about, and
    ///   settling on it would answer a reconcile nobody performed;
    /// - a cursor whose POSITION has moved is one `make_room` cut out of entries it never read,
    ///   without renaming the debt it already owed. The rebuild's baseline scan cannot contain
    ///   those entries, so this settle is not the one they were owed: it refuses and the debt
    ///   survives.
    ///
    /// Only the debt moves. `pos` stays where the re-subscription put it, so an entry that
    /// landed after the fresh cursor was taken is still delivered by the next drain, and
    /// `delivered` stays as the consumer's hand left it.
    pub(super) fn settle_carried_debt(&mut self, id: u64, carried: &CarriedDebt) -> bool {
        let Some(cursor) = self.cursors.get_mut(&id) else { return false };
        if cursor.pending.is_none()
            || cursor.loss != Some(carried.loss)
            || cursor.pos != carried.pos
        {
            return false;
        }
        cursor.pending = None;
        cursor.loss = None;
        self.close_window_if_settled();
        true
    }

    pub(super) fn loss_horizon(&self) -> LossHorizon {
        let mut live: Vec<u64> = self
            .cursors
            .values()
            .flat_map(|cursor| [cursor.loss, cursor.delivered])
            .flatten()
            .chain(self.window_loss)
            .collect();
        live.sort_unstable();
        live.dedup();
        LossHorizon { issued: self.losses_issued, live }
    }

    pub(super) fn record(&mut self, canonical: PathBuf, raw: PathBuf, kind: ChangeKind) {
        // A brand-new key past the cap means more than `cap` distinct paths are waiting
        // undrained — but they are waiting for SOMEBODY, and the accumulator is held at
        // the slowest cursor. Making room is therefore that cursor's business, not
        // everyone's. Already-tracked keys just refresh below.
        if !self.entries.contains_key(&canonical) && self.entries.len() >= self.cap {
            self.make_room();
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.entries.insert(canonical.clone(), ChangeEntry { canonical, raw, kind, seq });
        self.generation += 1;
    }

    /// Release undrained detail until the accumulator is back inside its cap, charging
    /// the release to the cursors that are actually holding it.
    ///
    /// The floor is the SLOWEST cursor, so the one furthest behind is advanced first and
    /// told it lost detail; everyone level with the stream keeps their exact paths and
    /// owes nothing. Only that one, not every cursor behind the head: with positions 0, 1
    /// and current, freeing what 0 pins is enough, and 1 lost nothing.
    ///
    /// Terminates by construction: each round advances one cursor that was strictly
    /// behind, and once every cursor sits at `max_seq` the reclaim below removes every
    /// entry there is.
    fn make_room(&mut self) {
        self.reclaim();
        while self.entries.len() >= self.cap {
            let max = self.max_seq();
            let Some(id) = self
                .cursors
                .iter()
                .filter(|(_, cursor)| cursor.pos < max)
                .min_by_key(|(_, cursor)| cursor.pos)
                .map(|(id, _)| *id)
            else {
                // Nobody is observing, or everybody is current: whatever is left is
                // nobody's to lose, and the cap has to hold regardless.
                self.entries.clear();
                return;
            };
            // A loss nobody else suffered, so it is issued its own identity — but only when
            // this cursor did not already owe one. A debt it has not yet paid covers this cut
            // too, and re-issuing would make the reconcile it is already about read as new.
            if let Some(cursor) = self.cursors.get_mut(&id) {
                cursor.pos = max;
                // `get_or_insert`, not an overwrite: an open window's reason is the more
                // informative of the two, and this cursor owes one reconcile either way.
                if cursor.pending.is_none() {
                    self.losses_issued += 1;
                    cursor.pending = Some(DegradeReason::CursorLagged);
                    cursor.loss = Some(self.losses_issued);
                }
                self.generation += 1;
            }
            self.reclaim();
        }
    }

    /// Enter a reconcile only if somebody is there to owe it to, deciding and acting under
    /// ONE hold of this lock. Says whether the window was opened.
    ///
    /// The two cannot be separate: the last cursor unsubscribing between them closes every
    /// window that existed and then a debt is written over an empty set — one nobody can
    /// acknowledge, which leaves the hub calling itself degraded and hands the next
    /// subscriber a reconcile for a window it was never inside.
    /// Hand ONE cursor a reconcile, without opening a shared window.
    ///
    /// For the cursor that arrived while blindness was being published: the two states live
    /// under two locks, in that order to keep either path from holding one while asking for
    /// the other, so a subscription can land in the gap between them. Nothing is owed to
    /// anybody else — the window, if there is one, has already flagged whoever was there.
    pub(super) fn force_rescan(&mut self, id: u64, reason: DegradeReason) {
        if let Some(cursor) = self.cursors.get_mut(&id) {
            if cursor.pending.is_none() {
                // A loss of this cursor's own, so an identity of its own. Without one its batch
                // borrowed the last number issued — the one a consumer has usually just acted
                // on, which reads the new debt as a repeat.
                self.losses_issued += 1;
                cursor.pending = Some(reason);
                cursor.loss = Some(self.losses_issued);
                self.generation += 1;
            }
        }
    }

    pub(super) fn enter_rescan_for_listeners(&mut self, reason: DegradeReason) -> bool {
        if self.cursors.is_empty() {
            // Nothing is opened and nothing is ERASED. That nobody is here to be owed a new
            // window says nothing about a reason recorded earlier, which `health` still
            // reports to a status caller; what closes such a reason is the obstacle ending,
            // and that is answered where the obstacle is read.
            return false;
        }
        self.enter_rescan(false, reason);
        true
    }

    /// Enter a reconcile window: optionally clear the (now-untrusted) entries, flag every
    /// live cursor to reconcile once, and record the reason.
    ///
    /// Idempotent in what it SAYS, not in what it owes: a repeated report of an open window
    /// re-logs nothing, so a storm does not fill the log — but every raise is a distinct
    /// loss, moves the generation, and cannot be acknowledged away by a batch taken before
    /// it.
    pub(super) fn enter_rescan(&mut self, clear_entries: bool, reason: DegradeReason) {
        self.rescans_requested += 1;
        // ONE loss, however many cursors it reaches: a consumer that sees it through two
        // cursors is seeing one event, and the identity is what says so.
        self.losses_issued += 1;
        let issued = self.losses_issued;
        self.window_loss = Some(issued);
        let newly = self.degrade_reason.is_none();
        if clear_entries {
            self.entries.clear();
        }
        for cursor in self.cursors.values_mut() {
            // Overwritten, unlike a lag debt: this is the newest thing that went wrong,
            // and it is what a consumer asking why it must reconcile should be told.
            cursor.pending.replace(reason.clone());
            cursor.loss = Some(issued);
        }
        // Moved for every raise while anyone is listening, not only for the first. Two
        // windows in a row carry the same reason and would otherwise be one: a batch taken
        // against the first would still look current, so acknowledging it would clear a
        // debt the consumer's scan ended before — and a sink already waiting on the
        // generation would sleep out its whole timeout over a loss just handed to it.
        // Idempotence stays where it belongs, in the LOGGING below: a storm re-reports
        // nothing.
        let changed = newly || !self.cursors.is_empty();
        self.degrade_reason = Some(reason.clone());
        if changed {
            self.generation += 1;
        }
        if newly {
            tracing::warn!(
                ?reason,
                "workspace change hub entering reconcile; consumers will rescan"
            );
        }
    }

    pub(super) fn materialize(&mut self, id: u64) -> DrainBatch {
        let max = self.max_seq();
        let pos = self.cursors.get(&id).map(|c| c.pos).unwrap_or(max);
        let mut entries: Vec<ChangeEntry> =
            self.entries.values().filter(|e| e.seq > pos).cloned().collect();
        entries.sort_by_key(|e| e.seq);
        let cursor = self.cursors.get(&id);
        let rescan_required = cursor.is_some_and(|cursor| cursor.pending.is_some());
        let batch = DrainBatch {
            entries,
            cursor: SinkCursor { id },
            rescan_required,
            losses: cursor.and_then(|cursor| cursor.loss).unwrap_or(self.losses_issued),
            through_seq: max,
            start_pos: pos,
            generation: self.generation,
        };
        if let Some(cursor) = self.cursors.get_mut(&id) {
            cursor.delivered = batch.loss_token();
        }
        batch
    }

    pub(super) fn acknowledge(&mut self, batch: &DrainBatch) {
        let Some(cursor) = self.cursors.get_mut(&batch.cursor.id) else { return };
        // Whatever the acknowledgement settles, the consumer is done with this batch: it
        // recorded what the batch said before acknowledging it.
        if batch.loss_token().is_some() && cursor.delivered == batch.loss_token() {
            cursor.delivered = None;
        }
        if cursor.pos != batch.start_pos {
            return;
        }
        cursor.pos = batch.through_seq;
        if batch.rescan_required && self.generation == batch.generation {
            cursor.pending.take();
            cursor.loss.take();
        }
        self.close_window_if_settled();
        self.reclaim();
    }

    pub(super) fn drain(&mut self, id: u64) -> DrainBatch {
        let batch = self.materialize(id);
        self.acknowledge(&batch);
        batch
    }

    /// Recover once no live cursor still owes THE WINDOW.
    ///
    /// A private lag debt does not count: it belongs to one cursor, and letting it hold the
    /// window open would put the shared verdict back under one consumer's silence — and
    /// charge every newcomer, which inherits the window, a reconcile it owes to nobody.
    ///
    /// A debt is settled two ways, and the second one is easy to miss: acknowledged by a
    /// drain, or carried off by a cursor that leaves. Leaving is the ordinary end for a
    /// consumer that never started, so a window closed only on drain would outlive everyone
    /// who was ever party to it and be inherited by whoever subscribes next.
    pub(super) fn close_window_if_settled(&mut self) {
        let owes_window = |cursor: &CursorState| matches!(&cursor.pending, Some(reason) if *reason != DegradeReason::CursorLagged);
        if self.degrade_reason.is_some() && !self.cursors.values().any(owes_window) {
            self.degrade_reason = None;
            self.window_loss = None;
        }
    }

    /// Drop entries every live cursor has already advanced past. With no cursors
    /// nothing is being observed, so the map is emptied.
    fn reclaim(&mut self) {
        match self.cursors.values().map(|c| c.pos).min() {
            Some(min_pos) => self.entries.retain(|_, e| e.seq > min_pos),
            None => self.entries.clear(),
        }
    }

    pub(super) fn health(&self) -> Health {
        if self.setup_failed {
            return Health::Degraded(DegradeReason::WatcherSetup);
        }
        match &self.degrade_reason {
            Some(reason) => Health::Degraded(reason.clone()),
            None => Health::Healthy,
        }
    }

    /// Health as it concerns ONE consumer: the hub's own condition plus that cursor's
    /// own outstanding debt — never somebody else's.
    ///
    /// Without a cursor the answer is the shared one: a consumer that has not subscribed
    /// has observed nothing, and nothing observed is no reason to trust the stream.
    pub(super) fn health_for(&self, cursor: Option<u64>) -> Health {
        if self.setup_failed {
            return Health::Degraded(DegradeReason::WatcherSetup);
        }
        let Some(id) = cursor else {
            return self.health();
        };
        match self.cursors.get(&id).and_then(|cursor| cursor.pending.clone()) {
            Some(reason) => Health::Degraded(reason),
            None => Health::Healthy,
        }
    }
}
