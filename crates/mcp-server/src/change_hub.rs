//! Daemon-owned filesystem change hub.
//!
//! One [`vfs_notify::raw::RawWatcher`] covers the workspace root recursively and folds raw
//! events into a bounded, typed accumulator keyed by canonical path. Consumers
//! (search today; diagnostics and graph later) each register a cursor and pull
//! the drift they have not yet seen, so a slow or restarting sink never
//! blast-radiuses the others.
//!
//! Reclamation is driven by the cursors: an entry is dropped once every live
//! cursor has advanced past it, so the capacity bounds only *undrained* in-flight
//! paths rather than growing for the daemon's whole lifetime.
//!
//! Two different things can force a reconcile, and they are kept apart because
//! they are owed by different people. If the event stream is lossy — the backend
//! dropped events before the hub saw them — nobody has the detail, so every live
//! cursor is told, exactly once, to reconcile with a full scan. If instead the cap
//! is reached, the accumulator is being held at whichever cursor stopped draining:
//! the detail is released by advancing THAT cursor, and only it is told. A
//! consumer keeping up therefore pays nothing for one that stopped — it keeps its
//! exact paths — and asks about health through its own cursor rather than through
//! a shared verdict somebody else's silence would spoil.

use project_model::{ExcludedPaths, PathScope, Spellings};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime};
use vfs_notify::raw::{self as watch_backend, Event, EventKind, RawWatcher, RecursiveMode};
use walkdir::WalkDir;

/// Default capacity, counted in *undrained* in-flight distinct paths. Beyond this
/// the hub drops detail and asks consumers to reconcile with a full scan — the
/// same cost they would pay on a cold start, so correctness is preserved.
const DEFAULT_CAPACITY: usize = 8192;

/// Bound on the notify-callback → hub-thread channel. `try_send` past this never
/// blocks the notify callback; the overflow is folded into the same rescan path
/// as an accumulator overflow, so a storm degrades gracefully instead of spiking
/// memory.
const CHANNEL_BOUND: usize = 65536;

/// Ceiling on a whole stop: enqueueing the message and waiting for the thread to act on
/// it share it, so no caller of [`HubThread::stop`] — including a `Drop` — can be held
/// longer than this whatever the thread is doing.
const STOP_BUDGET: Duration = Duration::from_secs(5);

/// How often a stop re-checks the two things it waits on (channel space, thread exit).
const STOP_POLL: Duration = Duration::from_millis(10);
static NEXT_INGRESS_HUB_ID: AtomicU64 = AtomicU64::new(1);

/// The next topology epoch: a monotonic label for the age of one composition of scan roots.
///
/// Assigned where the composition is TAKEN — a [`crate::graph::input::ProjectSnapshot`] — and
/// carried with every declaration that speaks for it, so the hub can tell which of two
/// declarations describes the newer world when their arrival order is the reverse of their
/// age. The clock is the process's own: numbers are only ever compared within one hub's
/// lifetime (github#184).
pub(crate) fn next_topology_epoch() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// What is known to have happened to a path within a drain window. The kind is
/// re-derived from on-disk state at event time (stats are truth), so a
/// create-then-delete or delete-then-create burst settles on the final reality
/// rather than misclassifying on the first event seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChangeKind {
    /// The path exists on disk; its content may have changed.
    MaybeChanged,
    /// A file path is gone; consumers should tombstone it.
    MaybeRemoved,
    /// An extension-less path under the root vanished — most likely a removed
    /// directory whose descendants must be expanded by the consumer.
    SubtreeRemoved,
}

/// Why the hub is asking consumers to reconcile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DegradeReason {
    /// The watcher could not be created or could not watch the root (permanent).
    WatcherSetup,
    /// The watcher delivered a runtime error through its callback.
    RuntimeError,
    /// An event kind outside Create/Modify/Remove/Access arrived; rather than
    /// silently dropping it, the hub assumes it may have missed real drift.
    UnknownEvent,
    /// Extending the recursive watch to a newly-created subtree failed, so that
    /// subtree may be blind to further changes until a reconcile re-covers it.
    RewatchFailed,
    /// A consumer's periodic reconcile scan found drift the event stream never
    /// delivered — evidence the backend is lossy, so fall back to scanning.
    ReconcileMiss,
    /// The callback channel overflowed: the backend dropped events before anyone saw
    /// them, so every consumer alike lost detail and must reconcile.
    Overflow,
    /// THIS consumer fell so far behind that the detail it had not drained was released
    /// to keep the accumulator bounded. Nobody else lost anything — which is why it is a
    /// separate reason from [`DegradeReason::Overflow`], and why it is carried by the one
    /// cursor rather than by the shared reconcile window.
    CursorLagged,
    /// The watch was re-pointed: a new declared root set (an extension topology reload),
    /// or a stream restarted to reach a subtree an event revealed. Either way state a
    /// consumer derived beforehand predates the new coverage — and on a backend that
    /// rebuilds its stream from "now", the swap itself dropped whatever happened during
    /// it — so each must rescan once before trusting the stream again.
    Rearmed,
}

mod accumulator;
mod blind_poll;
mod control;
mod hub_inner;
mod hub_thread;
mod ingest;
mod poller;
mod rearm;
mod scope;
mod subtree;
mod targets;
mod watch;

use accumulator::Accumulator;
#[cfg(test)]
use blind_poll::BlindPollSeam;
use blind_poll::{run_polling, BlindPoll, StopFlag};
#[cfg(all(test, unix))]
use blind_poll::{AnnounceBarrier, AnnouncePoint, PollGate};
use hub_inner::HubInner;
use hub_thread::{
    arm_discovered_doors, discover_doors_from_declared, run_hub_thread, walked_ancestors_within,
};
pub(crate) use poller::PollConfig;
#[cfg(test)]
use poller::VERIFY_BYTES;
use poller::{PollStatus, Poller, COVERAGE_TICK_PERIOD, REARM_ACK_TIMEOUT, VERIFY_SLICE};
#[cfg(all(test, unix))]
use rearm::the_scope_still_reaches;
use rearm::{
    an_armed_recursive_target_covers, an_armed_recursive_watch_reaches, apply_declaration,
    apply_rearm, apply_rescope, arming_restarts_the_stream, drop_doors_that_are_gone,
    rearm_doors_that_moved, restore_watches_beneath, unwatching_restarts_the_stream,
    where_the_spelling_lies,
};
use scope::resolved::ResolvedTargets;
use scope::Scope;
#[cfg(all(test, unix))]
use subtree::collect_subtree;
#[cfg(test)]
use subtree::SUBTREE_WALKS;
use subtree::{
    classify_path, collect_subtree_noting, collect_subtree_noting_doors, is_pause_signal_file,
    path_passes_through,
};
use targets::arming::ArmedTarget;
#[cfg(test)]
pub(crate) use targets::watch_targets_for;
use targets::{
    blind_targets, cover_differs_from_armed, cover_from_snapshot, coverage_moved, dedup_targets,
    record_arm, refresh_blind_targets, same_declaration, snapshot_of, target_cannot_exist,
    ArmOrigin, Snapshot,
};
pub(crate) use targets::{resolve_as_far_as_it_goes, watch_targets_for_scoped, WatchTarget};
#[cfg(test)]
use watch::{refuse_every_watch, WatchSeams};
use watch::{BeforeArm, WalkErrorSlot, Watch, WatchRefusal};
#[cfg(test)]
pub(crate) use watch::{HubHold, HubHoldGuard, POLL_INSTEAD_OF_WATCHING};
#[cfg(all(test, unix))]
pub(crate) use watch::{RefusedWatches, WatchCallKind};

/// What a consumer waiting for the watch has learnt when its wait returned.
///
/// Three answers, because two collapse the only distinction that matters to a caller
/// deciding whether to wait again: a hub that will never arm and a hub that has not armed
/// YET both read as "not armed", and a consumer that treats the second as the first gives
/// up on a workspace whose initial walk simply outlasted one slice of patience.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WatchReadiness {
    Armed,
    /// Permanent: the hub reported setup failure and will not arm.
    Failed,
    /// The wait expired with setup still in flight. Asking again is meaningful.
    NotYet,
}

/// Observable health of the hub. `WatcherSetup` is permanent; every other
/// degradation is transient and clears back to `Healthy` once all live cursors
/// have acknowledged the reconcile request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Health {
    Healthy,
    Degraded(DegradeReason),
}

impl Health {
    /// A stable label for status reporting.
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Health::Healthy => "healthy",
            Health::Degraded(DegradeReason::WatcherSetup) => "degraded:watcher-setup",
            Health::Degraded(DegradeReason::RuntimeError) => "degraded:runtime-error",
            Health::Degraded(DegradeReason::UnknownEvent) => "degraded:unknown-event",
            Health::Degraded(DegradeReason::RewatchFailed) => "degraded:rewatch-failed",
            Health::Degraded(DegradeReason::ReconcileMiss) => "degraded:reconcile-miss",
            Health::Degraded(DegradeReason::Overflow) => "degraded:overflow",
            Health::Degraded(DegradeReason::CursorLagged) => "degraded:cursor-lagged",
            Health::Degraded(DegradeReason::Rearmed) => "degraded:rearmed",
        }
    }
}

/// One accumulated change. Carries both the canonical key (matching the scan
/// universe used by drift detection) and the raw path as the watcher reported
/// it — consumers that strip a non-canonical root (search strips the configured
/// source root) need the raw spelling, or a symlinked root would fail to match.
///
/// `canonical` and `kind` are the drift-consumption contract: the shared
/// classifier re-stats `canonical` (stats are truth) and branches on `kind` for a
/// subtree removal. `raw` is the watcher spelling search strips its source root
/// against.
#[derive(Debug, Clone)]
pub(crate) struct ChangeEntry {
    pub(crate) canonical: PathBuf,
    pub(crate) raw: PathBuf,
    pub(crate) kind: ChangeKind,
    pub(crate) seq: u64,
}

/// A consumer's handle into the change stream. Opaque; the cursor's position and
/// pending-rescan flag live inside the hub, keyed by this id, so cursors are
/// independent and reclamation can track the slowest one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SinkCursor {
    id: u64,
}

/// The debt [`WorkspaceChangeHub::resubscribe`] carried from one cursor onto a fresh one, named
/// by the PAIR that must still hold for a later successful rebuild to settle it: the loss the
/// cursor was issued, and the POSITION the fresh cursor was put at when the carry happened.
///
/// The position is the half a loss alone cannot speak for. `make_room` advances a cursor's
/// position to cut it out of entries it never read, and it does so WITHOUT renaming a debt the
/// cursor already owes — one reconcile covers the cut too. A settle that answered to the loss
/// alone would then pay a rebuild whose baseline scan never contained the cut entries, and they
/// would vanish with no debt left on the cursor: any movement of the position while a debt is
/// live is the signature of a cut, and such a debt is not the settle's to close.
///
/// That refusal is conservative, and deliberately so: it also covers a cut that happened
/// BEFORE the baseline scan, whose facts that scan nevertheless read. Such a debt is simply
/// not settled here and is cleared by the next guard pass — the price being a possible extra
/// full scan on the reads until then.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CarriedDebt {
    loss: u64,
    pos: u64,
}

/// A subscription whose release does not depend on remembering to release it.
///
/// A cursor is subscribed before the consumer that will read it exists, and the code
/// between the two has more ways out than one: an early return, a failed thread spawn
/// whose closure is simply dropped, a panic. Enumerating them is how one gets missed, and
/// a cursor nobody drains holds entries back for the life of the process. So the exits are
/// not enumerated: the lease releases on drop, and only handing the cursor to a consumer
/// that is actually running takes that duty away from it.
pub(crate) struct CursorLease {
    hub: WorkspaceChangeHub,
    cursor: Option<SinkCursor>,
}

impl CursorLease {
    pub(crate) fn new(hub: WorkspaceChangeHub) -> Self {
        let cursor = Some(hub.subscribe());
        Self { hub, cursor }
    }

    /// The cursor to hand to a consumer. `None` once the lease has been handed over.
    pub(crate) fn cursor(&self) -> Option<SinkCursor> {
        self.cursor
    }

    /// Give up the duty to release: the consumer is running and owns the cursor now.
    /// Called only AFTER the consumer exists — disarming on the attempt would put the
    /// leak back under the name of a fix.
    pub(crate) fn handed_over(&mut self) {
        self.cursor = None;
    }
}

impl Drop for CursorLease {
    fn drop(&mut self) {
        if let Some(cursor) = self.cursor.take() {
            self.hub.unsubscribe(cursor);
        }
    }
}

/// The result of draining a cursor: the entries newer than the cursor's last
/// position, the cursor to reuse, and whether this cursor must reconcile with a
/// full scan (delivered exactly once per overflow).
#[derive(Debug, Clone)]
pub(crate) struct DrainBatch {
    pub(crate) entries: Vec<ChangeEntry>,
    pub(crate) cursor: SinkCursor,
    pub(crate) rescan_required: bool,
    /// The identity of the loss this batch reports.
    ///
    /// A LOSS has no number of its own on the fact stream: a reconcile says the detail is
    /// gone, and a hub whose sequence has not moved can still have lost something new. So one
    /// is issued here — the SAME one to every cursor a shared window flagged, so two cursors
    /// that lost the same delivery report one event, and one of its own to a cursor cut out of
    /// entries nobody else lost. Re-materialising a batch does not move it.
    losses: u64,
    through_seq: u64,
    start_pos: u64,
    generation: u64,
}

impl DrainBatch {
    /// The number of the newest fact this batch covers: its latest entry, or — for a rescan,
    /// whose walk reads disk as it stands when the batch is taken — the hub's position then.
    /// The identity of the loss this batch reports, when it reports one.
    pub(crate) fn loss_token(&self) -> Option<u64> {
        self.rescan_required.then_some(self.losses)
    }

    pub(crate) fn fact_seq(&self) -> u64 {
        self.through_seq
    }
}

/// What the hub can still deliver of the losses it has issued.
///
/// A loss reaches a consumer only from a cursor that holds it — as the debt it owes, or as the
/// batch its consumer took and has not acknowledged — and a newcomer inherits only the window
/// that is open. So a loss issued by `issued` and absent from `live` can never reach a consumer
/// again. Which losses are live cannot be read off their numbers: a cursor still inside an old
/// window carries it past any number of newer losses issued to others.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LossHorizon {
    pub(crate) issued: u64,
    pub(crate) live: Vec<u64>,
}

impl LossHorizon {
    /// Whether `token` may still be delivered to a consumer.
    pub(crate) fn may_deliver(&self, token: u64) -> bool {
        token > self.issued || self.live.contains(&token)
    }
}

/// Messages the hub thread processes. Control travels the SAME channel as watcher
/// events, so a re-arm is ordered relative to the event stream and executed by the
/// one thread that owns the watcher — no cross-thread watcher mutation, no second
/// hub identity for the (many, clonable) handle holders to migrate to.
enum HubMsg {
    Event(Result<Event, watch_backend::Error>),
    /// Declare the watch set (see [`WorkspaceChangeHub::rearm_with_epoch`]). `ack` fires once the
    /// declaration is applied; it carries whether EVERY desired target is actually armed
    /// (partial coverage must surface to the caller, not read as success). What the
    /// declaration costs — nothing, a record, or a re-arm and the reconcile that comes with
    /// it — is decided by the thread in [`apply_declaration`], never by the sender.
    Rearm {
        targets: Vec<WatchTarget>,
        /// The age of the composition this declaration speaks for ([`next_topology_epoch`]):
        /// an older declaration is ignored rather than allowed to roll the hub back onto the
        /// roots a newer build left behind (github#184).
        epoch: u64,
        ack: std::sync::mpsc::SyncSender<bool>,
    },
    /// Replace the user's `[source].exclude` and re-place every registration under it.
    /// `ack` carries whether every declared target is armed afterwards. `epoch` ages like
    /// [`HubMsg::Rearm`]'s: a moved exclusion set is a composition decision too, and an old
    /// one must not undo a newer one.
    Rescope {
        user_excluded: ExcludedPaths,
        epoch: u64,
        ack: std::sync::mpsc::SyncSender<bool>,
    },
    /// Run one coverage tick now. A test seam: production drives ticks by the
    /// deadline, and both paths call the same function so a broken periodic path
    /// cannot hide behind a working commanded one.
    #[cfg(test)]
    Tick,
    /// Exit the hub thread. Cursors keep draining the frozen stream. Sent by
    /// [`HubThread::stop`], which the last handle's `Drop` reaches like any other caller.
    Shutdown,
}

/// Daemon-owned hub over one recursive workspace watcher. Cheap to clone
/// (`Arc`-backed); every clone observes the same accumulator and health.
#[derive(Clone)]
pub(crate) struct WorkspaceChangeHub {
    inner: Arc<HubInner>,
    /// The hub thread: reached for control messages through [`Self::control`], and stopped
    /// when the last handle to it goes.
    thread: Arc<HubThread>,
}

/// The hub thread's lifetime, tied to the handles that can still reach it: the last
/// clone out stops it. Without that, every hub whose handles are dropped leaves a live
/// thread and its watcher behind for the life of the process — a per-hub inotify
/// instance against a per-uid quota that is measured in dozens.
struct HubThread {
    /// Producer side of the thread's channel, for control messages — the stop among them.
    /// The watcher callback holds its own clone for events.
    control: std::sync::mpsc::SyncSender<HubMsg>,
    handle: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// The blind-root poller's stop, raised with the hub thread's (see [`BlindPoll`]).
    blind_stop: Arc<StopFlag>,
}

impl HubThread {
    /// Ask the thread to exit, then join it. Idempotent, and bounded END TO END —
    /// enqueue AND exit share one deadline.
    ///
    /// The exit is waited for rather than joined into: the stop message is read in the
    /// thread's message loop, and a thread held short of arming by a seam has not reached
    /// that loop, so it never reads the message at all. An unconditional `join` would then
    /// hold the dropping thread for ever, which in a test binary is not a failure but a
    /// hang — the one outcome a run cannot report. Past the deadline the thread is left
    /// detached instead: a leaked thread is visible in the warning, a wedged process is
    /// visible as nothing.
    fn stop(&self) {
        let deadline = Instant::now() + STOP_BUDGET;
        let mut msg = HubMsg::Shutdown;
        let sent = loop {
            match self.control.try_send(msg) {
                Ok(()) => break true,
                Err(std::sync::mpsc::TrySendError::Full(back)) => {
                    if Instant::now() >= deadline {
                        break false;
                    }
                    msg = back;
                    std::thread::sleep(STOP_POLL);
                }
                // Already gone: waiting below is safe and immediate.
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => break true,
            }
        };
        if !sent {
            tracing::warn!("change hub shutdown could not be enqueued; leaving the thread running");
            return;
        }
        // Taken out either way: a thread this call does not manage to join is one nobody
        // else can join later, and leaving the handle behind would only invite a second
        // caller to wait out the same budget again.
        let Some(handle) = self.handle.lock().unwrap_or_else(PoisonError::into_inner).take() else {
            return;
        };
        while !handle.is_finished() {
            if Instant::now() >= deadline {
                tracing::warn!(
                    "workspace change hub thread did not exit within the stop budget; leaving it detached"
                );
                return;
            }
            std::thread::sleep(STOP_POLL);
        }
        let _ = handle.join();
    }
}

impl HubThread {
    /// Stop everything this hub runs: the blind poll and the thread itself.
    fn stop_all(&self) {
        self.blind_stop.raise();
        self.stop();
    }
}

impl Drop for HubThread {
    fn drop(&mut self) {
        self.stop_all();
    }
}

impl WorkspaceChangeHub {
    pub(crate) fn disk_gate(&self) -> ide_host_core::WorkspaceDiskGate {
        self.inner.disk_gate.clone()
    }

    pub(crate) fn reconcile_after_disk_transaction(&self) {
        self.inner.watches_reconcile_needed.store(true, Ordering::Release);
        // A pre-write reader may have settled the paused hints before source mutations began.
        if self.inner.lock_acc().enter_rescan_for_listeners(DegradeReason::Rearmed) {
            self.inner.notify();
        }
    }

    /// The control channel. One sender for the whole hub, owned by the thread's own record:
    /// a second copy on the handle would be a second thing to keep in step with it.
    fn control(&self) -> &std::sync::mpsc::SyncSender<HubMsg> {
        &self.thread.control
    }

    /// Queue one editor-provided path hint through the same bounded ingress as watcher
    /// events. The synthetic event kind is intentionally generic: `ingest_event` re-stats
    /// the path and derives changed/removed from current filesystem state.
    pub(crate) fn notify_path_changed(&self, path: &Path) -> bool {
        let Ok(_disk_read) = self.inner.disk_gate.try_read() else {
            self.inner.defer_disk_classification();
            return true;
        };
        if !self.inner.scope().may_record(path) {
            return false;
        }
        let event = Event::new(EventKind::Modify(watch_backend::event::ModifyKind::Any))
            .add_path(path.to_path_buf());
        match self.control().try_send(HubMsg::Event(Ok(event))) {
            Ok(()) => true,
            Err(std::sync::mpsc::TrySendError::Full(_)) => {
                // The bounded queue dropped detail. Preserve the same loss-debt invariant as
                // the filesystem callback so every live cursor reconciles instead of silently
                // missing this hint.
                self.inner.channel_overflow.store(true, Ordering::Relaxed);
                true
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => false,
        }
    }

    /// Spawn the hub over one or more roots (the drift-scan universe: the config source
    /// root plus each extension root). Returns immediately — each root is watched
    /// recursively on the hub thread (walking large trees must not block daemon startup).
    /// Nested roots are de-duplicated so a subtree is not double-watched. Use
    /// [`Self::wait_until_watching`] / [`Self::is_watching`] to observe setup completion;
    /// [`Self::health`] reports `Degraded(WatcherSetup)` if no root could be watched.
    /// Test constructor: every root recursive. Production spawns via
    /// [`Self::start_targets`] so the workspace root rides along non-recursively.
    #[cfg(test)]
    pub(crate) fn start(roots: Vec<PathBuf>) -> Self {
        Self::start_targets(roots.into_iter().map(WatchTarget::recursive).collect())
    }

    /// [`Self::start`] with explicit per-target modes (see [`watch_targets_for`]).
    #[cfg(test)]
    pub(crate) fn start_targets(targets: Vec<WatchTarget>) -> Self {
        Self::start_targets_excluding(targets, Vec::new())
    }

    /// [`Self::start_targets`] with subtrees the hub must not speak for.
    ///
    /// `excluded` is fixed here and nowhere else: see [`HubInner::excluded`] for why a
    /// re-arm must not be able to change it. Each path is taken in both the spelling
    /// given and its canonical form, because an event names whichever of the two the
    /// watch was armed with.
    #[cfg(test)]
    pub(crate) fn start_targets_excluding(
        targets: Vec<WatchTarget>,
        excluded: Vec<PathBuf>,
    ) -> Self {
        Self::start_targets_scoped(targets, excluded, ExcludedPaths::default())
    }

    /// [`Self::start_targets_excluding`] over a project with a `[source].exclude`: no
    /// registration reaches into those directories, and events from them are dropped.
    pub(crate) fn start_targets_scoped(
        targets: Vec<WatchTarget>,
        excluded: Vec<PathBuf>,
        user_excluded: ExcludedPaths,
    ) -> Self {
        #[cfg(test)]
        let hub = if let Some(poll) = POLL_INSTEAD_OF_WATCHING.with(std::cell::Cell::get) {
            Self::start_seamed_scoped(
                targets,
                DEFAULT_CAPACITY,
                COVERAGE_TICK_PERIOD,
                false,
                None,
                Some(refuse_every_watch()),
                excluded,
                user_excluded,
                poll,
                BlindPollSeam::default(),
            )
        } else {
            Self::start_seamed_scoped(
                targets,
                DEFAULT_CAPACITY,
                COVERAGE_TICK_PERIOD,
                false,
                None,
                None,
                excluded,
                user_excluded,
                PollConfig::PRODUCTION,
                #[cfg(test)]
                BlindPollSeam::default(),
            )
        };
        #[cfg(not(test))]
        let hub = Self::start_seamed_scoped(
            targets,
            DEFAULT_CAPACITY,
            COVERAGE_TICK_PERIOD,
            false,
            None,
            None,
            excluded,
            user_excluded,
            PollConfig::PRODUCTION,
            #[cfg(test)]
            BlindPollSeam::default(),
        );
        if std::env::var_os("BSL_SHARED_BACKEND_MARKERS").is_some() {
            let hub_id = NEXT_INGRESS_HUB_ID.fetch_add(1, Ordering::Relaxed);
            tracing::info!(
                target: "bsl_analyzer::shared_backend",
                event = "workspace_ingress_created",
                owner_epoch = crate::broker::process_epoch(),
                hub_id,
                hub_count = hub_id,
                health = ?hub.health(),
                "shared workspace ingress hub created"
            );
        }
        hub
    }

    /// A hub whose thread the operating system refused to start.
    #[cfg(test)]
    pub(crate) fn start_with_unstartable_thread(targets: Vec<WatchTarget>) -> Self {
        Self::start_seamed(
            targets,
            DEFAULT_CAPACITY,
            COVERAGE_TICK_PERIOD,
            true,
            None,
            None,
            Vec::new(),
            PollConfig::PRODUCTION,
            #[cfg(test)]
            BlindPollSeam::default(),
        )
    }

    /// A hub held just short of arming until the returned guard is released or dropped, so
    /// a consumer can be observed waiting on a hub that is alive and not yet ready. Once
    /// released it arms for real, which is what makes it a control and not a stub: the
    /// consumer's work after the wait has to actually happen.
    #[cfg(test)]
    pub(crate) fn start_targets_held(targets: Vec<WatchTarget>) -> (Self, HubHoldGuard) {
        let hold = Arc::new(HubHold::new());
        let gate = Arc::clone(&hold);
        let hub = Self::start_seamed(
            targets,
            DEFAULT_CAPACITY,
            COVERAGE_TICK_PERIOD,
            false,
            Some(Arc::new(move || gate.wait())),
            None,
            Vec::new(),
            PollConfig::PRODUCTION,
            #[cfg(test)]
            BlindPollSeam::default(),
        );
        (hub, HubHoldGuard(hold))
    }

    /// [`Self::start_targets`] with a tick interval a test can actually wait for.
    #[cfg(test)]
    pub(crate) fn start_targets_with_period(targets: Vec<WatchTarget>, period: Duration) -> Self {
        Self::start_with_capacity(targets, DEFAULT_CAPACITY, period)
    }

    /// A hub that refuses to arm the declared paths, for a test that needs a root nothing
    /// watches. The refusal is declared BEFORE the thread starts: an ordinary hub arms
    /// within milliseconds, so a refusal installed afterwards would race the arming it is
    /// meant to prevent.
    #[cfg(all(test, unix))]
    pub(crate) fn start_targets_refusing(
        targets: Vec<WatchTarget>,
        period: Duration,
        refusals: &Arc<RefusedWatches>,
    ) -> Self {
        Self::start_seamed(
            targets,
            DEFAULT_CAPACITY,
            period,
            false,
            None,
            Some(refusals.as_refusal()),
            Vec::new(),
            PollConfig::PRODUCTION,
            #[cfg(test)]
            BlindPollSeam::default(),
        )
    }

    /// [`Self::start_targets_refusing_polled`] whose blind poll cannot start its thread.
    #[cfg(all(test, unix))]
    pub(crate) fn start_targets_refusing_unpollable(
        targets: Vec<WatchTarget>,
        period: Duration,
        refusals: &Arc<RefusedWatches>,
        poll: PollConfig,
    ) -> Self {
        Self::start_seamed(
            targets,
            DEFAULT_CAPACITY,
            period,
            false,
            None,
            Some(refusals.as_refusal()),
            Vec::new(),
            poll,
            BlindPollSeam::refusing_to_start(),
        )
    }

    /// [`Self::start_targets_refusing_polled`] whose blind polls each wait for `gate`.
    #[cfg(all(test, unix))]
    pub(crate) fn start_targets_refusing_polled_gated(
        targets: Vec<WatchTarget>,
        period: Duration,
        refusals: &Arc<RefusedWatches>,
        poll: PollConfig,
        gate: Arc<PollGate>,
        announce: Option<Arc<AnnounceBarrier>>,
    ) -> Self {
        Self::start_seamed(
            targets,
            DEFAULT_CAPACITY,
            period,
            false,
            None,
            Some(refusals.as_refusal()),
            Vec::new(),
            poll,
            BlindPollSeam { cannot_start: false, gate: Some(gate), announce },
        )
    }

    /// [`Self::start_targets_refusing`] that polls its blind roots on `poll`'s schedule.
    #[cfg(all(test, unix))]
    pub(crate) fn start_targets_refusing_polled(
        targets: Vec<WatchTarget>,
        period: Duration,
        refusals: &Arc<RefusedWatches>,
        poll: PollConfig,
    ) -> Self {
        Self::start_seamed(
            targets,
            DEFAULT_CAPACITY,
            period,
            false,
            None,
            Some(refusals.as_refusal()),
            Vec::new(),
            poll,
            #[cfg(test)]
            BlindPollSeam::default(),
        )
    }

    #[cfg(test)]
    pub(crate) fn start_with_capacity(
        targets: Vec<WatchTarget>,
        cap: usize,
        tick_period: Duration,
    ) -> Self {
        Self::start_seamed(
            targets,
            cap,
            tick_period,
            false,
            None,
            None,
            Vec::new(),
            PollConfig::PRODUCTION,
            #[cfg(test)]
            BlindPollSeam::default(),
        )
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments, reason = "every test seam is a separate launch input")]
    fn start_seamed(
        targets: Vec<WatchTarget>,
        cap: usize,
        tick_period: Duration,
        refuse_spawn: bool,
        before_arm: Option<BeforeArm>,
        watch_refusal: Option<WatchRefusal>,
        excluded: Vec<PathBuf>,
        poll: PollConfig,
        #[cfg(test)] blind_poll_seam: BlindPollSeam,
    ) -> Self {
        Self::start_seamed_scoped(
            targets,
            cap,
            tick_period,
            refuse_spawn,
            before_arm,
            watch_refusal,
            excluded,
            ExcludedPaths::default(),
            poll,
            #[cfg(test)]
            blind_poll_seam,
        )
    }

    /// The hub with its startup seams exposed. Production passes `false`, two `None`s and
    /// [`PollConfig::PRODUCTION`].
    ///
    /// Each exists because the state it produces cannot be provoked on demand and is a
    /// state no other door leads to. `refuse_spawn`: an operating system refusing a
    /// thread — every other permanent failure is reported through a different path, so
    /// the wiring that turns THIS one into a report is otherwise unreachable.
    /// `before_arm`: a hub alive, not yet armed and not failed — what a huge initial walk
    /// looks like, and the only readiness answer that means "ask again later".
    /// `watch_refusal`: a root the watch will not take, which no file system produces for
    /// every uid alike (see [`Watch`]). `poll`: the fallback poll's clock, which a test runs
    /// by hand rather than waiting a production period out.
    #[allow(
        clippy::too_many_arguments,
        reason = "every test seam is a separate launch input; a struct would only rename them"
    )]
    fn start_seamed_scoped(
        targets: Vec<WatchTarget>,
        cap: usize,
        tick_period: Duration,
        refuse_spawn: bool,
        before_arm: Option<BeforeArm>,
        watch_refusal: Option<WatchRefusal>,
        excluded: Vec<PathBuf>,
        user_excluded: ExcludedPaths,
        poll: PollConfig,
        #[cfg(test)] blind_poll_seam: BlindPollSeam,
    ) -> Self {
        let placed = ResolvedTargets::here(targets.clone());
        let inner = HubInner::new(
            &placed,
            cap,
            tick_period,
            excluded,
            user_excluded,
            poll,
            #[cfg(test)]
            blind_poll_seam,
        );
        let (tx, rx) = std::sync::mpsc::sync_channel::<HubMsg>(CHANNEL_BOUND);

        let thread_inner = Arc::clone(&inner);
        let event_tx = tx.clone();
        let spawned = if refuse_spawn {
            Err(std::io::Error::other("hub thread spawn refused by test seam"))
        } else {
            std::thread::Builder::new().name("bsl-workspace-change-hub".to_owned()).spawn(
                move || {
                    run_hub_thread(thread_inner, targets, event_tx, rx, before_arm, watch_refusal)
                },
            )
        };
        // A hub whose thread never started arms nothing, ever. Dropping the error would
        // leave `watching` false and `setup_failed` unset — the one state that reads as
        // "still starting", so every consumer would wait out its whole readiness budget
        // and then take the slow path anyway, having learnt nothing.
        let thread = match spawned {
            Ok(handle) => Some(handle),
            Err(error) => {
                tracing::error!("workspace change hub thread could not start: {error}");
                inner.mark_setup_failed();
                None
            }
        };

        let blind_stop = Arc::clone(&inner.blind_poll.stop);
        Self {
            inner,
            thread: Arc::new(HubThread { control: tx, handle: Mutex::new(thread), blind_stop }),
        }
    }

    /// A hub with no thread, backend, tick or poll: the accumulator, cursors, scope and
    /// exclusions of a real hub, standing on `targets` as armed, and taking facts only from
    /// the `deliver_*_for_test` calls.
    ///
    /// For a stand about what a consumer does with a fact already delivered, not about whether
    /// the platform delivers it. The declared coverage is the stand's input, never a proof of a
    /// system watch, so a declaration that changes it fails the stand at once: there is no
    /// thread to re-arm, and waiting for one would wait for ever.
    #[cfg(test)]
    pub(crate) fn start_manual(
        targets: Vec<WatchTarget>,
        excluded: Vec<PathBuf>,
        user_excluded: ExcludedPaths,
    ) -> Self {
        let placed = ResolvedTargets::here(targets);
        let mut inner = HubInner::new(
            &placed,
            DEFAULT_CAPACITY,
            COVERAGE_TICK_PERIOD,
            excluded,
            user_excluded,
            PollConfig::PRODUCTION,
            BlindPollSeam::default(),
        );
        Arc::get_mut(&mut inner).expect("nothing else holds a new hub").manual = true;
        inner.set_scope(inner.scope_from(&placed));
        inner.accept_declaration(placed.as_slice());
        *inner.watched_roots.lock().unwrap_or_else(PoisonError::into_inner) =
            dedup_targets(placed.as_slice().to_vec())
                .into_iter()
                .map(|(target, canonical)| (canonical, target.recursive))
                .collect();
        inner.watching.store(true, Ordering::SeqCst);
        // Nobody reads the channel: a control message finds it disconnected and fails at once.
        let (tx, _) = std::sync::mpsc::sync_channel::<HubMsg>(CHANNEL_BOUND);
        let blind_stop = Arc::clone(&inner.blind_poll.stop);
        Self {
            inner,
            thread: Arc::new(HubThread { control: tx, handle: Mutex::new(None), blind_stop }),
        }
    }

    /// [`Self::ensure_scope`] on a [`Self::start_manual`] hub: the declaration it stands on
    /// is the only one it can cover.
    #[cfg(test)]
    fn ensure_manual_scope(&self, targets: &[WatchTarget], user_excluded: &ExcludedPaths) -> bool {
        let resolved = ResolvedTargets::here(targets.to_vec());
        assert!(
            self.inner.user_excluded() == *user_excluded
                && same_declaration(&self.inner.accepted_declaration(), resolved.as_slice()),
            "a manual hub was asked to change its coverage to {targets:?}; it has no watch to \
             re-arm",
        );
        self.covers(&resolved)
    }
}

/// Stands other modules' tests need, not just this one's. A consumer proving it no
/// longer pays for somebody else's silence has to be able to build a hub that is
/// standing-degraded, and that stand can only be built here, next to what it exercises.
#[cfg(test)]
pub(crate) mod test_support {
    use super::{ChangeKind, WorkspaceChangeHub};
    #[cfg(unix)]
    use super::{RefusedWatches, WatchTarget};
    use std::time::Duration;
    #[cfg(unix)]
    use std::{path::PathBuf, sync::Arc};

    /// State wait guard: sixty seconds under `timing_contract`, ten minutes otherwise.
    pub(crate) const STATE_CEILING: Duration =
        test_utils::wait::hang_guard(Duration::from_secs(60));

    /// Whether the hub's thread has left: nobody holds the other end of its control channel any
    /// more. Probed with a tick, which a thread still there would answer with a poll — so a test
    /// that reads polls after a stop sees a thread that outlived it either way.
    pub(crate) fn thread_has_left(hub: &WorkspaceChangeHub) -> bool {
        matches!(
            hub.control().try_send(super::HubMsg::Tick),
            Err(std::sync::mpsc::TrySendError::Disconnected(_))
        )
    }

    /// Polls `f` until it holds: a wait for a state the test goes on to assert, bounded by
    /// [`STATE_CEILING`] under both profiles.
    pub(crate) fn eventually(f: impl FnMut() -> bool) -> bool {
        test_utils::wait::poll_until(STATE_CEILING, Duration::from_millis(10), f)
    }

    /// A deadline for a hand-written wait, so a slow poll stretches the wait but never the guard.
    pub(crate) struct Patience {
        deadline: std::time::Instant,
    }

    /// One step of a guarded condition-variable wait. The timeout does not extend past the
    /// deadline, even when notifications keep arriving before `step` elapses.
    pub(crate) fn wait_step<'a, T>(
        moved: &std::sync::Condvar,
        guard: std::sync::MutexGuard<'a, T>,
        step: Duration,
        patience: &mut Patience,
    ) -> (std::sync::MutexGuard<'a, T>, bool) {
        let remaining = patience.deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return (guard, false);
        }
        let (guard, _) = moved
            .wait_timeout(guard, step.min(remaining))
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (guard, patience.allows())
    }

    impl Patience {
        pub(crate) fn new(guard: Duration, _step: Duration) -> Self {
            Self { deadline: std::time::Instant::now() + guard }
        }

        /// Whether the wait's deadline remains open.
        pub(crate) fn allows(&mut self) -> bool {
            std::time::Instant::now() < self.deadline
        }
    }

    /// [`eventually`] with a bound of its own, in every run: `attempts` polls. For a window a
    /// test reads either way — a statement given the time to become false before it is
    /// believed — and for a wait whose event is scheduled by a production retry rather than by
    /// the work the test drives.
    pub(crate) fn eventually_within(attempts: u32, mut f: impl FnMut() -> bool) -> bool {
        let started = std::time::Instant::now();
        for _ in 0..attempts {
            if f() {
                return true;
            }
            if started.elapsed() > HANG_GUARD {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        f()
    }

    /// Wall-clock backstop for the poll budgets. A poll that is itself slow would stretch the
    /// budget far past its nominal length; this bounds the failing path to minutes, and no wait
    /// that succeeds comes near it.
    const HANG_GUARD: Duration = Duration::from_secs(20 * 60);

    /// One live root and one the watch refuses to take, so the hub is standing degraded for
    /// a reason no drain clears. The period is an hour, so every tick is one the test asked
    /// for and nothing happens between two assertions on its own.
    ///
    /// `b` stays an ordinary readable directory: it is present, it stats, it canonicalizes,
    /// and the only thing wrong with it is that nothing watches it — which is the branch
    /// these tests are about. The root that cannot even be described is a different branch
    /// with a test of its own.
    #[cfg(unix)]
    pub(crate) fn partly_blind_hub(
    ) -> (tempfile::TempDir, PathBuf, PathBuf, WorkspaceChangeHub, Arc<RefusedWatches>) {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (a, b) = (root.join("a"), root.join("b"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        let refusals = RefusedWatches::refusing(vec![b.clone()]);
        let hub = WorkspaceChangeHub::start_targets_refusing(
            vec![WatchTarget::recursive(a.clone()), WatchTarget::recursive(b.clone())],
            Duration::from_secs(3600),
            &refusals,
        );
        assert!(hub.wait_until_watching(), "the live root still arms");
        hub.wait_until_blindness_announced();
        (dir, a, b, hub, refusals)
    }

    /// Push the accumulator past its cap, so the hub `make_room`s its slowest cursor out of
    /// entries it never read. Opaque to a caller in another module: the cut can only be
    /// provoked next to the cap, and the cap is private here. The paths are synthetic — no
    /// event has to reach the watcher for the accumulator to hold them undrained.
    pub(crate) fn overflow_the_cap(hub: &WorkspaceChangeHub) {
        let mut acc = hub.inner.lock_acc();
        let count = acc.cap + 1;
        for i in 0..count {
            let path = std::path::PathBuf::from(format!("overflow/{i}.bsl"));
            acc.record(path.clone(), path, ChangeKind::MaybeChanged);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn disk_transaction_coalesces_hints_without_classifying_intermediate_paths() {
        let directory = stdx::test_temp::tempdir().unwrap();
        let path = directory.path().join("Module.bsl");
        std::fs::write(&path, "before").unwrap();
        let hub = WorkspaceChangeHub::start_manual(
            vec![WatchTarget::recursive(directory.path().to_path_buf())],
            Vec::new(),
            ExcludedPaths::default(),
        );
        let cursor = hub.subscribe();
        let gate = hub.disk_gate();
        let mut writer = gate.begin_write(Duration::from_secs(1), &|| false).unwrap();
        writer.mark_writing();
        std::fs::remove_file(&path).unwrap();
        hub.inner.ingest_event(Ok(Event::new(EventKind::Remove(
            watch_backend::event::RemoveKind::File,
        ))
        .add_path(path.clone())));
        let generation = hub.generation();
        for _ in 0..3 {
            assert!(hub.notify_path_changed(&path));
        }
        assert_eq!(hub.generation(), generation);
        let pending = hub.materialize(cursor);
        assert!(pending.rescan_required);
        assert!(pending.entries.is_empty(), "an intermediate removal must not be classified");
        std::fs::write(&path, "terminal").unwrap();
        writer.finish();
        hub.inner
            .ingest_event(Ok(
                Event::new(EventKind::Modify(watch_backend::event::ModifyKind::Any)).add_path(path)
            ));
        assert!(hub
            .materialize(cursor)
            .entries
            .iter()
            .all(|entry| entry.kind == ChangeKind::MaybeChanged));
        hub.unsubscribe(cursor);
    }

    #[test]
    fn poll_telemetry_is_bounded_and_matches_the_owner_sample() {
        let hub = WorkspaceChangeHub::start(vec![]);
        hub.shutdown();
        hub.inner.polling.store(false, Ordering::SeqCst);
        assert_eq!(hub.try_poll_status(), Some((false, None, false)));
        {
            let _held = hub.inner.blind_targets.lock().unwrap();
            assert!(hub.try_poll_status().is_none());
        }
        hub.inner.polling.store(true, Ordering::SeqCst);
        assert_eq!(
            hub.try_poll_status(),
            Some((true, hub.poll_report().map(|(_, cycle)| cycle.as_secs()), hub.poll_overdue()))
        );
        {
            let _held = hub.inner.poll_state.lock().unwrap();
            assert!(hub.try_poll_status().is_none());
        }
        {
            let _held = hub.inner.poll_expected_since.lock().unwrap();
            assert!(hub.try_poll_status().is_none());
        }
    }

    use super::test_support::*;
    use super::*;
    use watch_backend::event::{CreateKind, EventKind, ModifyKind, RemoveKind};

    /// A manual hub is armed on the coverage it was given, with no thread to wait for, and takes
    /// facts only from its caller: a named path arrives in a batch of its own, the sequence moves
    /// with it, and a path nobody delivered is in no batch.
    #[test]
    fn a_manual_hub_takes_only_the_facts_it_is_given() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let delivered = root.join("delivered.bsl");
        let silent = root.join("silent.bsl");
        std::fs::write(&delivered, "a").unwrap();
        std::fs::write(&silent, "b").unwrap();
        let hub = WorkspaceChangeHub::start_manual(
            vec![WatchTarget::recursive(root.to_path_buf())],
            Vec::new(),
            ExcludedPaths::default(),
        );
        assert!(hub.is_watching(), "a manual hub stands on its coverage as armed");

        let observer = hub.subscribe();
        let before = hub.seq();
        let idle = hub.drain(observer);
        assert!(idle.entries.is_empty(), "a manual hub produced a fact nobody delivered");
        assert_eq!(hub.seq(), before);

        hub.deliver_modified_for_test(&delivered);
        let batch = hub.drain(idle.cursor);
        let named = std::fs::canonicalize(&delivered).unwrap();
        let other = std::fs::canonicalize(&silent).unwrap();
        assert!(batch.entries.iter().any(|entry| entry.canonical == named), "{:?}", batch.entries);
        assert!(!batch.entries.iter().any(|entry| entry.canonical == other));
        assert!(hub.seq() > before, "the delivery did not move the sequence");
        hub.shutdown();
    }

    /// A manual hub covers the declaration it stands on, and that declaration alone.
    #[test]
    fn a_manual_hub_covers_the_declaration_it_stands_on() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let targets = vec![WatchTarget::recursive(dir.path().to_path_buf())];
        let hub =
            WorkspaceChangeHub::start_manual(targets.clone(), Vec::new(), ExcludedPaths::default());
        assert!(hub.ensure_scope(&targets, &ExcludedPaths::default(), 1));
        hub.shutdown();
    }

    /// A declaration that would change the coverage has no thread to re-arm it: the stand fails
    /// at once instead of waiting for one.
    #[test]
    #[should_panic(expected = "a manual hub was asked to change its coverage")]
    fn a_manual_hub_refuses_a_declaration_that_changes_its_coverage() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let elsewhere = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start_manual(
            vec![WatchTarget::recursive(dir.path().to_path_buf())],
            Vec::new(),
            ExcludedPaths::default(),
        );
        hub.ensure_scope(
            &[WatchTarget::recursive(elsewhere.path().to_path_buf())],
            &ExcludedPaths::default(),
            1,
        );
    }

    fn change_event(kind: EventKind, path: PathBuf) -> Result<Event, watch_backend::Error> {
        Ok(Event { kind, paths: vec![path], attrs: Default::default() })
    }

    fn event_with_paths(
        kind: EventKind,
        paths: Vec<PathBuf>,
    ) -> Result<Event, watch_backend::Error> {
        Ok(Event { kind, paths, attrs: Default::default() })
    }

    /// A nested project: the workspace holds the config files, the scan root sits
    /// one level down. This is the layout the scope boundary exists for — a flat
    /// project, where the workspace IS the scan root, cannot show the difference.
    struct NestedProject {
        _dir: tempfile::TempDir,
        workspace: PathBuf,
        scan_root: PathBuf,
    }

    fn nested_project() -> NestedProject {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().to_path_buf();
        let scan_root = workspace.join("src");
        std::fs::create_dir_all(&scan_root).unwrap();
        NestedProject { _dir: dir, workspace, scan_root }
    }

    impl NestedProject {
        fn hub(&self) -> WorkspaceChangeHub {
            let hub = WorkspaceChangeHub::start_targets(watch_targets_for(
                &self.workspace,
                std::slice::from_ref(&self.scan_root),
            ));
            assert!(hub.wait_until_watching());
            hub
        }

        /// A ready-made directory with one `.bsl` inside, built OUTSIDE the watched
        /// tree so a later rename into it carries content that never fired an event.
        fn staged_dir(&self, name: &str) -> PathBuf {
            let staged = self.workspace.join(format!(".staging-{name}"));
            std::fs::create_dir_all(&staged).unwrap();
            std::fs::write(staged.join("Module.bsl"), "Процедура П() КонецПроцедуры").unwrap();
            staged
        }
    }

    fn subtree_walks() -> usize {
        SUBTREE_WALKS.with(|walks| walks.get())
    }

    fn entry_names(batch: &DrainBatch) -> Vec<String> {
        batch.entries.iter().map(|e| e.raw.to_string_lossy().into_owned()).collect()
    }

    /// A temporary directory named the way the file system resolves it.
    ///
    /// `tempfile` can hand back a path carrying an unresolved link component (macOS puts
    /// temporaries under `/var`, a link to `/private/var`), and a backend that resolves
    /// its watch path before arming then reports every event under a spelling the test
    /// never wrote down. A test about DELIVERY has no business being sensitive to that;
    /// the tests that ARE about spelling name both spellings themselves.
    fn resolved_tempdir() -> (tempfile::TempDir, PathBuf) {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap_or_else(|_| dir.path().to_path_buf());
        (dir, path)
    }

    /// A workspace whose scan root is reached through a symlink, so the root can be
    /// retargeted in place — the move that produces no filesystem event at all.
    #[cfg(unix)]
    struct LinkedRoot {
        _dir: tempfile::TempDir,
        workspace: PathBuf,
        link: PathBuf,
        first: PathBuf,
        second: PathBuf,
    }

    #[cfg(unix)]
    fn linked_root() -> LinkedRoot {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().canonicalize().unwrap();
        let first = workspace.join("first");
        let second = workspace.join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let link = workspace.join("root");
        std::os::unix::fs::symlink(&first, &link).unwrap();
        LinkedRoot { _dir: dir, workspace, link, first, second }
    }

    #[cfg(unix)]
    impl LinkedRoot {
        fn hub(&self, period: Duration) -> WorkspaceChangeHub {
            let hub = WorkspaceChangeHub::start_targets_with_period(
                watch_targets_for(&self.workspace, std::slice::from_ref(&self.link)),
                period,
            );
            assert!(hub.wait_until_watching(), "the hub must arm");
            hub
        }

        fn retarget(&self, to: &Path) {
            std::fs::remove_file(&self.link).unwrap();
            std::os::unix::fs::symlink(to, &self.link).unwrap();
        }
    }

    /// Wait until `f` holds, polling; returns whether it ever did.
    /// The move this whole node exists for, and the one nothing else can catch: a
    /// symlinked scan root retargeted in place emits NO event, so an idle hub has
    /// nothing to react to. Only the periodic check notices, and a hub that ran its
    /// detector solely on the arrival of some other message would stay pointed at a
    /// tree nobody declared any more — for as long as the daemon lives.
    #[cfg(unix)]
    #[test]
    fn an_idle_hub_notices_a_root_retargeted_in_place() {
        let project = linked_root();
        let hub = project.hub(Duration::from_millis(50));
        let cursor = hub.subscribe();
        let _ = hub.drain(cursor);

        project.retarget(&project.second);
        assert!(
            eventually(|| hub.self_rearm_count() > 0),
            "an idle hub must notice a retarget nothing reports"
        );

        std::fs::write(project.second.join("Module.bsl"), "x").unwrap();
        assert!(
            eventually(|| { !entry_names(&hub.drain(cursor)).is_empty() }),
            "the new target must be delivered once coverage follows it"
        );
    }

    /// A busy hub is the one that can least afford blind coverage, and it is exactly
    /// where a deadline read off a receive timeout never fires: `recv_timeout` returns
    /// whatever is already queued, however long the deadline has been past.
    #[cfg(unix)]
    #[test]
    fn a_tick_still_runs_while_the_queue_never_empties() {
        let project = linked_root();
        let hub = project.hub(Duration::from_millis(50));
        let stop = Arc::new(AtomicBool::new(false));
        let noise = {
            let stop = Arc::clone(&stop);
            let dir = project.first.clone();
            std::thread::spawn(move || {
                let mut n = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let _ = std::fs::write(dir.join(format!("Noise{n}.bsl")), "x");
                    n += 1;
                    std::thread::sleep(Duration::from_millis(1));
                }
            })
        };

        project.retarget(&project.second);
        let noticed = eventually(|| hub.self_rearm_count() > 0);
        stop.store(true, Ordering::Relaxed);
        crate::test_wait::join(noise, "hub noise worker exits").unwrap();
        assert!(noticed, "a busy queue must not starve the coverage tick");
    }

    /// One tick is not a tick: a deadline armed once would pass every check that moves
    /// the target before the first firing, and leave the hub blind from then on.
    #[cfg(unix)]
    #[test]
    fn the_tick_keeps_firing_after_the_first_one() {
        let project = linked_root();
        let hub = project.hub(Duration::from_millis(50));
        assert!(eventually(|| hub.tick_count() >= 1), "the first tick must happen");
        let after_first = hub.tick_count();

        project.retarget(&project.second);
        assert!(
            eventually(|| { hub.self_rearm_count() > 0 && hub.tick_count() > after_first }),
            "a retarget after the first tick must still be noticed by a completed tick"
        );
    }

    /// A target that is simply not there costs nothing at all. It stays in the declared
    /// set and out of the cover, tick after tick, so neither a full re-arm nor a
    /// reconcile — which every consumer answers with a complete tree walk — may be
    /// spent on it. The live neighbour is the positive control: without it the thread
    /// would give up before the loop and both counters would read zero for the wrong
    /// reason.
    #[test]
    fn a_target_that_stays_missing_costs_no_rearm_and_no_reconcile() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let live = dir.path().join("live");
        std::fs::create_dir_all(&live).unwrap();
        let hub = WorkspaceChangeHub::start_targets_with_period(
            vec![
                WatchTarget::recursive(live.clone()),
                WatchTarget::recursive(dir.path().join("absent")),
            ],
            Duration::from_millis(20),
        );
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();
        let _ = hub.drain(cursor);
        let rescans = hub.rescan_request_count();

        assert!(eventually(|| hub.tick_count() >= 3), "ticks must run");
        assert_eq!(hub.self_rearm_count(), 0, "a stable absence is not movement");
        assert_eq!(hub.rescan_request_count(), rescans, "and it must not cost a reconcile");
    }

    /// A target that disappears has moved once, not once per tick. The first tick
    /// after the removal is entitled to a re-arm; every later one sees the same
    /// absence and must stay silent, or a deleted extension root would put every
    /// consumer through a full walk every period for the life of the daemon.
    #[test]
    fn a_removed_target_is_noticed_once_and_not_again() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let live = dir.path().join("live");
        let doomed = dir.path().join("doomed");
        std::fs::create_dir_all(&live).unwrap();
        std::fs::create_dir_all(&doomed).unwrap();
        let hub = WorkspaceChangeHub::start_targets_with_period(
            vec![WatchTarget::recursive(live), WatchTarget::recursive(doomed.clone())],
            Duration::from_secs(3600),
        );
        assert!(hub.wait_until_watching());

        std::fs::remove_dir_all(&doomed).unwrap();
        assert!(hub.tick_now());
        assert_eq!(hub.self_rearm_count(), 1, "the removal itself is movement");

        let after = hub.self_rearm_count();
        let rescans = hub.rescan_request_count();
        assert!(hub.tick_now());
        assert!(hub.tick_now());
        assert_eq!(hub.self_rearm_count(), after, "the same absence is not movement again");
        assert_eq!(hub.rescan_request_count(), rescans);
    }

    /// The flat layout is the one that breaks a naive detector: `watch_targets_for`
    /// declares the workspace both recursively and non-recursively, so a rule that
    /// compared the declared set against what is armed would find a target missing
    /// forever and re-walk the whole tree every period.
    #[test]
    fn a_flat_workspace_that_does_not_move_costs_nothing() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let hub = WorkspaceChangeHub::start_targets_with_period(
            watch_targets_for(&root, std::slice::from_ref(&root)),
            Duration::from_millis(20),
        );
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();
        let _ = hub.drain(cursor);
        let rescans = hub.rescan_request_count();

        assert!(eventually(|| hub.tick_count() >= 5), "ticks must run");
        assert_eq!(hub.self_rearm_count(), 0, "a still tree is not movement");
        assert_eq!(hub.rescan_request_count(), rescans);
    }

    /// The production interval is part of the contract, not an implementation detail:
    /// every other test either shortens it or drives the tick by hand, so a hub built
    /// the ordinary way could carry an interval of a day and still pass them all.
    #[test]
    fn the_production_hub_ticks_every_thirty_seconds() {
        assert_eq!(COVERAGE_TICK_PERIOD, Duration::from_secs(30));
        let dir = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start(vec![dir.path().to_path_buf()]);
        assert!(hub.wait_until_watching());
        assert_eq!(hub.inner.tick_period, Duration::from_secs(30));
    }

    /// `armed` is what every later decision reads as "already covered", so a target whose
    /// re-watch failed must not sit in it: the failed call is reported once, and then the
    /// next request for the same set finds coverage equal and answers yes over a subtree
    /// nothing is watching.
    /// Gated off FSEvents, where the input cannot exist: there is no defensive pass to
    /// lose a root in (see [`a_kept_target_must_be_re_armed`]), so a target that is
    /// already armed and stays in the set is never asked to arm a second time and has no
    /// second chance to fail. The first pass's own failure is covered wherever this runs.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn a_target_whose_defensive_watch_failed_is_not_claimed_as_covered() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (a, b, c) = (root.join("a"), root.join("b"), root.join("c"));
        for path in [&a, &b, &c] {
            std::fs::create_dir(path).unwrap();
        }
        let refusals = RefusedWatches::none();
        let hub = WorkspaceChangeHub::start_targets_refusing(
            vec![WatchTarget::recursive(a.clone()), WatchTarget::recursive(b.clone())],
            COVERAGE_TICK_PERIOD,
            &refusals,
        );
        assert!(hub.wait_until_watching());

        // Refusing `b` moves no fingerprint, so the re-arm has to come from elsewhere:
        // adding `c` is the ordinary reason a rebuild re-arms, and it carries `b` into the
        // defensive pass, where the watch now fails.
        refusals.refuse(&b);
        let targets = vec![
            WatchTarget::recursive(a.clone()),
            WatchTarget::recursive(b.clone()),
            WatchTarget::recursive(c.clone()),
        ];
        assert!(
            !hub.ensure_roots(&targets),
            "the defensive watch of `b` fails, so coverage is denied"
        );
        assert!(
            !hub.ensure_roots(&targets),
            "the same set must still be denied: `b` is not watched, however long it stays in the live set"
        );

        hub.shutdown();
    }

    /// A root the watch could not take at startup must be retried, and the retry has to
    /// come from the hub itself: nothing outside re-declares a topology that did not
    /// change, and the obstacle — a permission, an inotify limit — clears without
    /// touching a single fingerprint, so the coverage check sees no movement to react to.
    #[cfg(unix)]
    #[test]
    fn a_root_the_watch_could_not_take_at_start_is_armed_by_a_later_tick() {
        let (_dir, _a, b, hub, refusals) = partly_blind_hub();
        let cursor = hub.subscribe();
        let _ = hub.drain(cursor);

        refusals.allow(&b);
        assert!(hub.tick_now());

        std::fs::write(b.join("Module.bsl"), "x").unwrap();
        assert!(
            eventually(|| {
                entry_names(&hub.drain(cursor)).iter().any(|n| n.ends_with("Module.bsl"))
            }),
            "the retry must arm the root, and changes under it must then arrive"
        );
    }

    /// The first failure has to reach consumers, and health alone does not prove it did:
    /// standing ill health is derived from the unwatched target, so an implementation
    /// that only computed it — never asking anyone to reconcile — would satisfy a health
    /// assertion while the window between startup and this subscription stayed unread.
    #[cfg(unix)]
    #[test]
    fn the_first_root_the_watch_could_not_take_is_reported_at_once() {
        let (_dir, _a, _b, hub, _refusals) = partly_blind_hub();
        assert_eq!(
            hub.health(),
            Health::Degraded(DegradeReason::RewatchFailed),
            "a root nothing watches is not health"
        );
        let cursor = hub.subscribe();
        assert!(
            hub.drain(cursor).rescan_required,
            "the blind window between startup and this subscription is nobody else's to read"
        );
    }

    /// Ill health lasts as long as the obstacle, not as long as the reconcile window.
    /// `drain` clears the reason the moment every cursor has acknowledged it, so an
    /// obstacle that does not block WRITES — an exhausted inotify limit on a readable,
    /// writable directory — would leave the hub calling itself healthy over a subtree it
    /// cannot see. A consumer that subscribes after that window has to learn it too.
    #[cfg(unix)]
    #[test]
    fn a_root_that_stays_unwatchable_keeps_the_hub_unhealthy() {
        let (_dir, _a, _b, hub, _refusals) = partly_blind_hub();
        let cursor = hub.subscribe();
        assert!(hub.drain(cursor).rescan_required);
        assert!(!hub.drain(cursor).rescan_required, "the window is closed");

        assert_eq!(
            hub.health(),
            Health::Degraded(DegradeReason::RewatchFailed),
            "the root is still unwatched, whatever the cursors have acknowledged"
        );
        let late = hub.subscribe();
        assert!(
            hub.drain(late).rescan_required,
            "a consumer arriving after the window still has the blind subtree to reconcile"
        );
    }

    /// Arming a root that was blind is new coverage, and everything under it changed
    /// unobserved for as long as it stayed blind — so it is worth exactly one reconcile.
    /// The drain-clean before the measurement is what makes this able to fail: without
    /// it the flag from the FIRST failure, inherited by a subscription inside the open
    /// window, would pass for the one the retry is supposed to raise.
    #[cfg(unix)]
    #[test]
    fn arming_a_root_after_its_blind_window_asks_for_one_reconcile() {
        let (_dir, _a, b, hub, refusals) = partly_blind_hub();
        let cursor = hub.subscribe();
        assert!(hub.drain(cursor).rescan_required);
        let batch = hub.drain(cursor);
        assert!(
            !batch.rescan_required && batch.entries.is_empty(),
            "drained clean, so what follows is the retry's doing and nothing else"
        );

        refusals.allow(&b);
        std::fs::write(b.join("Module.bsl"), "x").unwrap();
        assert!(hub.tick_now());
        assert!(
            hub.drain(cursor).rescan_required,
            "a change made while the root was blind is only found by a reconcile"
        );
    }

    /// The cost is paid while the obstacle lasts and stops with it. Mutation: keep a
    /// target in the unwatched set after it arms — the hub then stays degraded forever
    /// and every consumer keeps its slow path for the life of the daemon.
    #[cfg(unix)]
    #[test]
    fn the_hub_is_healthy_again_once_the_root_arms() {
        let (_dir, _a, b, hub, refusals) = partly_blind_hub();
        let cursor = hub.subscribe();
        let _ = hub.drain(cursor);

        refusals.allow(&b);
        assert!(hub.tick_now());
        let _ = hub.drain(cursor);
        assert_eq!(hub.health(), Health::Healthy, "everything declared is watched again");
    }

    /// A blind target can leave the declared set without ever arming: a topology rebuild
    /// drops the extension, and the re-arm only ever arms what is now desired. Membership
    /// of the unwatched set is therefore derived from the declaration, not accumulated —
    /// mutation: accumulate, and ill health outlives both the obstacle and the target.
    #[cfg(unix)]
    #[test]
    fn a_blind_root_dropped_from_the_declaration_stops_costing_health() {
        let (_dir, a, _b, hub, _refusals) = partly_blind_hub();
        let cursor = hub.subscribe();
        let _ = hub.drain(cursor);

        assert!(hub.rearm(vec![WatchTarget::recursive(a.clone())], Duration::from_secs(10)));
        let _ = hub.drain(cursor);
        assert_eq!(hub.health(), Health::Healthy, "everything still declared is watched");
    }

    /// The same exit, on the branch that never re-arms: a declaration whose cover equals
    /// the one in force is applied without `apply_rearm` at all. Reaching it takes a root
    /// that is blind AND outside the cover, so that dropping it moves no coverage — which
    /// is exactly the undescribable root, here a symlink pointing at itself. A missing
    /// root would not do: it is not blind at all, so the test would pass over any
    /// implementation whatever.
    #[cfg(unix)]
    #[test]
    fn a_declaration_that_re_arms_nothing_still_clears_a_dropped_root() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let a = root.join("a");
        std::fs::create_dir(&a).unwrap();
        let loopy = root.join("loopy");
        std::os::unix::fs::symlink(&loopy, &loopy).unwrap();

        let hub = WorkspaceChangeHub::start_targets_with_period(
            vec![WatchTarget::recursive(a.clone()), WatchTarget::recursive(loopy)],
            Duration::from_secs(3600),
        );
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();
        let _ = hub.drain(cursor);
        assert_eq!(
            hub.health(),
            Health::Degraded(DegradeReason::RewatchFailed),
            "the loop is declared and unwatched, so there is ill health to clear"
        );

        assert!(hub.ensure_roots(&[WatchTarget::recursive(a.clone())]));
        let _ = hub.drain(cursor);
        assert!(eventually(|| hub.health() == Health::Healthy), "nothing declared is unwatched");
    }

    /// A root that could not be described and then turned out to be gone is not blind:
    /// nothing can watch what does not exist. Both fingerprints sit outside the cover, so
    /// the coverage check sees no movement — and a tick that reads blindness off the
    /// snapshot it declined to update would hold ill health over a target that no longer
    /// exists, for the life of the daemon, while retrying a `watch` on nothing every
    /// period.
    #[cfg(unix)]
    #[test]
    fn a_blind_root_that_turns_out_to_be_gone_stops_costing_health() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let a = root.join("a");
        std::fs::create_dir(&a).unwrap();
        let loopy = root.join("loopy");
        std::os::unix::fs::symlink(&loopy, &loopy).unwrap();

        let hub = WorkspaceChangeHub::start_targets_with_period(
            vec![WatchTarget::recursive(a), WatchTarget::recursive(loopy.clone())],
            Duration::from_secs(3600),
        );
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();
        let _ = hub.drain(cursor);
        assert_eq!(hub.health(), Health::Degraded(DegradeReason::RewatchFailed));

        std::fs::remove_file(&loopy).unwrap();
        assert!(hub.tick_now());
        let _ = hub.drain(cursor);
        assert_eq!(
            hub.health(),
            Health::Healthy,
            "the obstacle and the target are both gone, so the cost must be gone with them"
        );
    }

    /// A watch that failed in the DEFENSIVE pass is as blind as one that failed the first
    /// pass, and it is the pass no arming loop reports: an implementation registering only
    /// the first would call the hub healthy the moment the re-arm's own reconcile window
    /// closed, over a root nothing watches.
    /// Gated off FSEvents, where the input cannot exist: there is no defensive pass to
    /// lose a root in (see [`a_kept_target_must_be_re_armed`]), so a target that is
    /// already armed and stays in the set is never asked to arm a second time and has no
    /// second chance to fail. The first pass's own failure is covered wherever this runs.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn a_root_lost_in_the_defensive_pass_keeps_the_hub_unhealthy() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (a, b, c) = (root.join("a"), root.join("b"), root.join("c"));
        for path in [&a, &b, &c] {
            std::fs::create_dir(path).unwrap();
        }
        let refusals = RefusedWatches::none();
        let hub = WorkspaceChangeHub::start_targets_refusing(
            vec![WatchTarget::recursive(a.clone()), WatchTarget::recursive(b.clone())],
            COVERAGE_TICK_PERIOD,
            &refusals,
        );
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();
        let _ = hub.drain(cursor);

        refusals.refuse(&b);
        assert!(!hub.ensure_roots(&[
            WatchTarget::recursive(a.clone()),
            WatchTarget::recursive(b.clone()),
            WatchTarget::recursive(c.clone()),
        ]));
        let _ = hub.drain(cursor);
        assert_eq!(
            hub.health(),
            Health::Degraded(DegradeReason::RewatchFailed),
            "the root the defensive pass lost is unwatched like any other"
        );
        hub.shutdown();
    }

    /// A root lost in the defensive pass recovers the same way any other does — by the
    /// hub's own retry. Nothing re-declares the topology afterwards: it never changed.
    ///
    /// Health, not delivery, is what this can assert. A defensive re-watch that fails
    /// never unregistered the watch the first pass had already placed, so events under
    /// the root may well keep arriving — the hub's own record is what went wrong, and a
    /// retry restricted to roots that failed the FIRST pass would leave it wrong forever.
    /// Gated off FSEvents, where the input cannot exist: there is no defensive pass to
    /// lose a root in (see [`a_kept_target_must_be_re_armed`]), so a target that is
    /// already armed and stays in the set is never asked to arm a second time and has no
    /// second chance to fail. The first pass's own failure is covered wherever this runs.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn a_root_lost_in_the_defensive_pass_is_armed_by_a_later_tick() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (a, b, c) = (root.join("a"), root.join("b"), root.join("c"));
        for path in [&a, &b, &c] {
            std::fs::create_dir(path).unwrap();
        }
        let refusals = RefusedWatches::none();
        let hub = WorkspaceChangeHub::start_targets_refusing(
            vec![WatchTarget::recursive(a.clone()), WatchTarget::recursive(b.clone())],
            Duration::from_secs(3600),
            &refusals,
        );
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();
        let _ = hub.drain(cursor);

        refusals.refuse(&b);
        assert!(!hub.ensure_roots(&[
            WatchTarget::recursive(a.clone()),
            WatchTarget::recursive(b.clone()),
            WatchTarget::recursive(c.clone()),
        ]));

        refusals.allow(&b);
        assert!(hub.tick_now());
        let _ = hub.drain(cursor);
        assert_eq!(
            hub.health(),
            Health::Healthy,
            "the retry must cover the root the defensive pass dropped"
        );
    }

    /// A retry that fails is not a decision to stop retrying. The obstacle that clears
    /// between two periods — an inotify limit freed by another process — is the ordinary
    /// case, and a single silent attempt would leave the root blind for the daemon's life.
    #[cfg(unix)]
    #[test]
    fn a_retry_that_failed_does_not_stop_the_next_one() {
        let (_dir, _a, b, hub, refusals) = partly_blind_hub();
        let cursor = hub.subscribe();
        let _ = hub.drain(cursor);

        assert!(hub.tick_now(), "this retry must fail");
        refusals.allow(&b);
        assert!(hub.tick_now(), "and this one must be attempted at all");

        std::fs::write(b.join("Module.bsl"), "x").unwrap();
        assert!(
            eventually(|| {
                entry_names(&hub.drain(cursor)).iter().any(|n| n.ends_with("Module.bsl"))
            }),
            "the second retry must arm the root"
        );
    }

    /// Retrying is only affordable because it is silent. Every reconcile request costs
    /// each consumer a full tree walk, so once the failure is reported the repeats add
    /// exactly none — not "at most one", which would let precisely that unnecessary walk
    /// through while still looking like a bound.
    #[cfg(unix)]
    #[test]
    fn a_retry_that_keeps_failing_asks_for_no_reconcile() {
        let (_dir, _a, _b, hub, _refusals) = partly_blind_hub();
        let cursor = hub.subscribe();
        assert!(hub.drain(cursor).rescan_required, "the first failure is reported");
        let rescans = hub.rescan_request_count();

        for _ in 0..3 {
            assert!(hub.tick_now());
        }
        assert_eq!(
            hub.rescan_request_count(),
            rescans,
            "a repeat of a failure already reported buys the consumers nothing"
        );
    }

    /// A declared root can be unstattable rather than merely unwatched: a symlink cycle
    /// answers every `stat` with a loop, so the fingerprint is neither present nor absent,
    /// and a blindness derived from the cover alone would never see such a root — no
    /// report, no standing ill health, and no retry, which is the whole of what this node
    /// is for.
    ///
    /// The obstacle is the file system's own and needs no seam: `ELOOP` is answered to
    /// every caller, root included, which is exactly what a permission cannot claim.
    #[cfg(unix)]
    #[test]
    fn a_root_that_cannot_even_be_stat_ed_is_blind_like_any_other() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let a = root.join("a");
        let loopy = root.join("loopy");
        std::fs::create_dir(&a).unwrap();
        std::os::unix::fs::symlink(&loopy, &loopy).unwrap();

        let hub = WorkspaceChangeHub::start_targets_with_period(
            vec![WatchTarget::recursive(a), WatchTarget::recursive(loopy.clone())],
            Duration::from_secs(3600),
        );
        assert!(hub.wait_until_watching(), "the live root still arms");
        assert_eq!(
            hub.health(),
            Health::Degraded(DegradeReason::RewatchFailed),
            "a declared root nothing watches is not health, however it came to be unwatchable"
        );

        // The cycle is replaced by an ordinary directory at the same path: the obstacle
        // clears without the declaration moving, which is the only way the retry — and not
        // a re-arm — can be what covers it.
        std::fs::remove_file(&loopy).unwrap();
        std::fs::create_dir(&loopy).unwrap();
        assert!(hub.tick_now());
        let cursor = hub.subscribe();
        let _ = hub.drain(cursor);
        assert_eq!(hub.health(), Health::Healthy, "and the retry must reach it too");
    }

    /// A hub whose thread never started arms nothing and never will, and it is the one
    /// permanent failure that reaches no other reporting path: dropping the spawn error
    /// leaves the hub looking like one that is merely still starting, so every consumer
    /// waits out its whole readiness budget before falling back to the slow path it was
    /// entitled to immediately.
    #[test]
    fn a_hub_whose_thread_never_started_reports_failure_at_once() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start_with_unstartable_thread(vec![WatchTarget::recursive(
            dir.path().to_path_buf(),
        )]);

        // The answer is the failure itself: a wait that had run out its thirty seconds would say
        // NotYet, so no clock is read to tell the two apart.
        let budget = Duration::from_secs(30);
        let asked = Instant::now();
        assert_eq!(hub.watch_readiness(budget), WatchReadiness::Failed);
        if cfg!(timing_contract) {
            assert!(asked.elapsed() < budget / 2, "the failure is answered at once");
            assert!(asked.elapsed() < Duration::from_secs(5), "the failure is answered at once");
        }
        assert_eq!(hub.health(), Health::Degraded(DegradeReason::WatcherSetup));
    }

    /// "Not armed" is two states, and only one of them is worth waiting on. A hub still
    /// walking a large tree must be distinguishable from one that failed, or a consumer
    /// has to choose between abandoning the first and hanging on the second.
    #[test]
    fn a_hub_still_starting_says_not_yet_and_arms_once_released() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let (hub, hold) = WorkspaceChangeHub::start_targets_held(vec![WatchTarget::recursive(
            dir.path().to_path_buf(),
        )]);

        assert_eq!(hub.watch_readiness(Duration::ZERO), WatchReadiness::NotYet);
        assert_eq!(hub.health(), Health::Healthy, "nothing has gone wrong yet");

        hold.release();
        assert_eq!(hub.watch_readiness(STATE_CEILING), WatchReadiness::Armed);
    }

    /// Two aliases of one directory canonicalize the same, so the declaration dropping the
    /// one the watch actually stands on moves no canonical path and no fingerprint. The
    /// backend keeps reporting paths under the dropped spelling, which the narrowed scope
    /// no longer accepts — the root goes silent while everything about it looks agreed.
    #[cfg(unix)]
    #[test]
    fn dropping_the_alias_the_watch_stands_on_re_arms() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let real = root.join("real");
        std::fs::create_dir(&real).unwrap();
        let first = root.join("first");
        let second = root.join("second");
        std::os::unix::fs::symlink(&real, &first).unwrap();
        std::os::unix::fs::symlink(&real, &second).unwrap();

        let hub = WorkspaceChangeHub::start_targets_with_period(
            vec![WatchTarget::recursive(first.clone()), WatchTarget::recursive(second.clone())],
            Duration::from_secs(3600),
        );
        assert!(hub.wait_until_watching());

        // The winner of the collapse moves to `second` inside the declaration, then
        // `first` leaves it. Both sets cover the same canonical directory recursively.
        assert!(hub.ensure_roots(&[
            WatchTarget::recursive(second.clone()),
            WatchTarget::recursive(first.clone()),
        ]));
        assert!(hub.ensure_roots(&[WatchTarget::recursive(second.clone())]));
        // A declaration is delivered asynchronously; the tick shares the channel, so its
        // acknowledgement proves both were applied.
        assert!(hub.tick_now());

        let cursor = hub.subscribe();
        std::fs::write(real.join("Module.bsl"), "x").unwrap();
        assert!(
            eventually(|| !entry_names(&hub.drain(cursor)).is_empty()),
            "a change under the only declared spelling must still be delivered"
        );

        // And the set has SETTLED on the spelling the declaration uses. A watch left named
        // by the alias that was dropped reads as different from every later declaration of
        // the same tree, so each one re-arms and charges every consumer a reconcile —
        // coverage that looks agreed while nothing ever agrees. The declaration below adds
        // back a target its recursive twin absorbs, so the cover does not move and nothing
        // is owed unless the armed set is still named by the alias.
        let settled = hub.drain(hub.subscribe()).cursor;
        assert!(hub.ensure_roots(&[WatchTarget::recursive(second), WatchTarget::recursive(first),]));
        assert!(hub.tick_now());
        assert!(
            !hub.drain(settled).rescan_required,
            "a declaration whose cover is already in force must cost nothing",
        );
    }

    /// One relative spelling names two different targets under two different current
    /// directories, so a record kept in raw spellings would suppress a real change of
    /// declaration as a repeat, and the periodic check would keep policing the target the
    /// hub was started from. The two-directory run itself is not reproduced here — the
    /// current directory is process-wide, and moving it would decide the outcome of every
    /// other test in this binary — so what is pinned is the property that forbids it.
    #[test]
    fn a_declaration_is_recorded_in_placed_spellings() {
        let hub = WorkspaceChangeHub::start_targets(vec![WatchTarget::recursive(PathBuf::from(
            "a-root-that-is-not-placed",
        ))]);
        let published =
            hub.inner.declared_published.lock().unwrap_or_else(PoisonError::into_inner).clone();
        hub.shutdown();

        assert_eq!(published.len(), 1, "the target is placeable, so it is kept");
        assert!(
            published[0].path.is_absolute(),
            "a record in raw spellings cannot be compared across current directories: {published:?}"
        );
    }

    /// The record of published declarations exists to skip REPEATS, so recording one the
    /// thread never received would silence every later attempt to send it — and the
    /// periodic check would keep policing a topology nobody declared any more. Delivery
    /// is failed here by ending the thread; a control channel filled by an event storm
    /// takes the same branch, and is what makes this reachable in production.
    #[cfg(unix)]
    #[test]
    fn a_declaration_the_thread_never_received_is_not_recorded() {
        let layout = linked_root();
        let started = vec![WatchTarget::recursive(layout.link.clone())];
        let hub = WorkspaceChangeHub::start_targets(started.clone());
        assert!(hub.wait_until_watching());
        hub.shutdown();

        // Same coverage under a different spelling: the input that publishes a
        // declaration instead of asking for a re-arm.
        hub.ensure_roots(&[WatchTarget::recursive(layout.first.clone())]);

        let published =
            hub.inner.declared_published.lock().unwrap_or_else(PoisonError::into_inner).clone();
        assert_eq!(published, started, "an undelivered declaration must not count as sent");
    }

    /// The hub takes a path into work only when it belongs to the observed scope.
    /// A directory OUTSIDE every scan root — the build output or a vendored clone
    /// that lands next to the sources — must not be walked: `collect_subtree`
    /// records one entry per file it finds, and a foreign tree larger than the
    /// accumulator's capacity would push every consumer into a full rescan.
    #[test]
    fn a_foreign_directory_is_not_walked() {
        let project = nested_project();
        let hub = project.hub();
        let cursor = hub.subscribe();

        let foreign = project.workspace.join("node_modules");
        std::fs::create_dir_all(&foreign).unwrap();
        std::fs::write(foreign.join("index.js"), "x").unwrap();
        std::fs::write(foreign.join("Module.bsl"), "Процедура П() КонецПроцедуры").unwrap();

        let walks_before = subtree_walks();
        let rewatch =
            hub.inner.ingest_event(change_event(EventKind::Create(CreateKind::Folder), foreign));

        assert_eq!(subtree_walks(), walks_before, "a foreign directory is not walked");
        assert!(rewatch.is_empty(), "and is not handed back for a recursive re-watch");
        assert!(hub.drain(cursor).entries.is_empty(), "so none of its files reach the accumulator");
    }

    /// The positive control for the case above: the very same shape INSIDE a scan
    /// root is walked, re-watched and recorded. Without it, a predicate that
    /// filtered everything would pass the negative test.
    #[test]
    fn a_directory_inside_a_scan_root_is_walked() {
        let project = nested_project();
        let hub = project.hub();
        let cursor = hub.subscribe();

        let owned = project.scan_root.join("CommonModules");
        std::fs::create_dir_all(&owned).unwrap();
        std::fs::write(owned.join("Module.bsl"), "Процедура П() КонецПроцедуры").unwrap();

        let walks_before = subtree_walks();
        let rewatch = hub
            .inner
            .ingest_event(change_event(EventKind::Create(CreateKind::Folder), owned.clone()));

        assert_eq!(subtree_walks(), walks_before + 1, "a directory in scope is walked");
        assert_eq!(rewatch, vec![owned], "and is handed back for a recursive re-watch");
        assert!(
            entry_names(&hub.drain(cursor)).iter().any(|p| p.ends_with("Module.bsl")),
            "its files reach the accumulator"
        );
    }

    /// A vanished path outside the scope must not reach the accumulator either.
    /// `classify_path` returns `None` only for a directory that still EXISTS; a
    /// gone extension-less path becomes `SubtreeRemoved`, which every consumer
    /// reads as "reconsider the whole tree".
    #[test]
    fn a_foreign_directory_removal_asks_for_no_rescan() {
        let project = nested_project();
        let hub = project.hub();
        let cursor = hub.subscribe();

        let foreign = project.workspace.join("vendor");
        hub.inner.ingest_event(change_event(EventKind::Remove(RemoveKind::Folder), foreign));

        let batch = hub.drain(cursor);
        assert!(batch.entries.is_empty(), "a removal outside the scope is not recorded");
        assert_eq!(hub.health(), Health::Healthy, "and does not degrade the hub");
    }

    /// Positive control: the same removal INSIDE a scan root still asks consumers
    /// to reconsider the subtree.
    #[test]
    fn a_scan_root_directory_removal_is_recorded() {
        let project = nested_project();
        let hub = project.hub();
        let cursor = hub.subscribe();

        let gone = project.scan_root.join("Catalogs");
        hub.inner.ingest_event(change_event(EventKind::Remove(RemoveKind::Folder), gone));

        let batch = hub.drain(cursor);
        assert_eq!(batch.entries.len(), 1, "a removal in scope is recorded");
        assert_eq!(batch.entries[0].kind, ChangeKind::SubtreeRemoved);
    }

    /// An unknown event kind is a "we may have missed something" signal, so it
    /// degrades. But a path outside the scope carries nothing we were watching for,
    /// and degrading on it lets one foreign file drag every consumer into a scan.
    #[test]
    fn an_unknown_event_outside_the_scope_does_not_degrade() {
        let project = nested_project();
        let hub = project.hub();

        hub.ingest_for_test(change_event(EventKind::Other, project.workspace.join("stray.tmp")));

        assert_eq!(hub.health(), Health::Healthy);
    }

    /// Positive control: an unknown event about a path we ARE watching still
    /// degrades, and so does one that carries no path at all — an absent path is
    /// not evidence that the lost change was out of scope.
    #[test]
    fn an_unknown_event_in_scope_or_without_paths_still_degrades() {
        let project = nested_project();
        let hub = project.hub();
        hub.ingest_for_test(change_event(EventKind::Other, project.scan_root.join("x.bsl")));
        assert_eq!(hub.health(), Health::Degraded(DegradeReason::UnknownEvent));

        let project = nested_project();
        let hub = project.hub();
        hub.ingest_for_test(event_with_paths(EventKind::Other, Vec::new()));
        assert_eq!(
            hub.health(),
            Health::Degraded(DegradeReason::UnknownEvent),
            "an event with no path proves nothing about scope"
        );
    }

    /// Every notify backend makes a relative watch target absolute before arming
    /// it, so events come back spelled from the current directory. Keeping only the
    /// declared (relative) and canonical spellings loses the whole tree whenever
    /// those two differ from the reported one — a `..` component, or a symlink on
    /// the way. A plain relative root hides this: its canonical spelling already
    /// matches what the watcher reports.
    ///
    /// This case holds the behaviour but cannot, on Unix, distinguish the two ways
    /// of building that third spelling: `std::path::absolute` differs from the
    /// backend's plain join only in dropping `.` (which component comparison
    /// ignores anyway) and in resolving `..` — and the latter it does on Windows
    /// alone. So the mutation that swaps one for the other is only observable on a
    /// Windows host; here the reasoning rests on the std docs and the backend
    /// source, not on a red test.
    #[test]
    fn a_relative_target_stays_in_scope_when_events_arrive_absolute() {
        let cwd = std::env::current_dir().unwrap();
        let dir = tempfile::tempdir_in(&cwd).unwrap();
        std::fs::create_dir(dir.path().join("prefix")).unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();

        let base = dir.path().strip_prefix(&cwd).unwrap();
        // `.` alongside `..`: the backend keeps both, `std::path::absolute` drops
        // the first everywhere and resolves the second on Windows. Without them the
        // test cannot tell the two ways of building the spelling apart.
        let declared = base.join("prefix").join("..").join(".").join("src");
        let scope =
            Scope::from_targets_for_test(&ResolvedTargets::here(vec![WatchTarget::recursive(
                declared.clone(),
            )]));

        // The reference is computed the way the backend computes it — joining to the
        // current directory, components untouched.
        let reported = cwd.join(&declared);
        assert!(
            scope.may_record(&reported.join("Module.bsl")),
            "the spelling the watcher actually reports is in scope"
        );
        assert!(scope.may_walk(&reported.join("CommonModules")));
    }

    /// Reading the current directory twice — once for the scope, once inside the
    /// backend's `watch` — is a race on process-wide state: a change in between
    /// arms the watcher on one tree while the scope describes another, and every
    /// event from the armed tree is then filtered out in silence. Resolving the
    /// targets once, before anything is armed or compared, removes the second read:
    /// the backend takes an absolute path as given.
    #[test]
    fn targets_are_resolved_once_so_the_watcher_and_the_scope_cannot_disagree() {
        let resolved = ResolvedTargets::here(vec![
            WatchTarget::recursive(PathBuf::from("src")),
            WatchTarget { path: PathBuf::from("."), recursive: false },
        ]);
        assert!(resolved.is_complete());
        let resolved = resolved.as_slice();

        assert!(
            resolved.iter().all(|t| t.path.is_absolute()),
            "nothing relative reaches the watcher, so it never re-reads the directory"
        );
        // Modes must survive the rewrite: the non-recursive one is what carries the
        // project-config files.
        assert_eq!(resolved.iter().filter(|t| t.recursive).count(), 1);
        assert_eq!(resolved.iter().filter(|t| !t.recursive).count(), 1);

        let absolute = std::env::current_dir().unwrap().join("src");
        assert!(
            ResolvedTargets::here(vec![WatchTarget::recursive(absolute.clone())]).as_slice()[0]
                .path
                == absolute,
            "an already-absolute target is left exactly as it was"
        );
    }

    /// One directory snapshot for the whole set, not one per target. A set spanning
    /// a scan root and the workspace config directory that were placed against
    /// different directories would watch the sources of one project and the
    /// configuration of another, and nothing downstream could tell.
    ///
    /// The single read is a property of the signature — `resolve` cannot consult
    /// process state at all — so this asserts the consequence: every relative target
    /// lands under the one directory handed in, and absolute ones are left alone.
    #[test]
    fn every_relative_target_is_placed_against_the_one_directory_given() {
        // Not a literal: `/base` carries no drive prefix, so Windows reads it as
        // RELATIVE and the resolver would rightly drop it.
        let base = stdx::test_temp::tempdir().unwrap();
        let elsewhere = stdx::test_temp::tempdir().unwrap();
        // Canonicalized, not merely temporary: the system temp directory is
        // whatever `TMPDIR` says, and a test that assumes it absolute would be
        // testing the environment instead of the resolver.
        let base = base.path().canonicalize().unwrap();
        let elsewhere = elsewhere.path().canonicalize().unwrap().join("extension");
        let resolved = ResolvedTargets::resolve(
            vec![
                WatchTarget::recursive(PathBuf::from("src")),
                WatchTarget { path: PathBuf::from("."), recursive: false },
                WatchTarget::recursive(elsewhere.clone()),
            ],
            Some(&base),
        );

        assert!(resolved.is_complete());
        let placed: Vec<&PathBuf> = resolved.as_slice().iter().map(|t| &t.path).collect();
        assert_eq!(placed, vec![&base.join("src"), &base.join("."), &elsewhere]);
    }

    /// Placing a target is a claim that the backend will not resolve the path
    /// again, and only an absolute path makes that claim true. A base that is
    /// itself relative cannot produce one — nor can a Windows drive-relative
    /// target, whose prefix REPLACES the base on join and leaves the result
    /// relative to the per-drive current directory. The join is therefore checked
    /// rather than assumed.
    #[test]
    fn a_target_that_stays_relative_after_the_join_is_dropped() {
        let resolved = ResolvedTargets::resolve(
            vec![WatchTarget::recursive(PathBuf::from("src"))],
            Some(Path::new("relative/base")),
        );

        assert!(!resolved.is_complete());
        assert!(resolved.as_slice().is_empty());
    }

    /// Without a readable current directory a relative target cannot be placed at
    /// all. Carrying it through relative would hand the backend a path it resolves
    /// against its own later read of the same process-wide state — the disagreement
    /// between the armed tree and the described one that this whole boundary exists
    /// to prevent. Dropping it is only safe if the set says so: a caller that read
    /// the drop as success would report full coverage over a subtree nobody watches.
    #[test]
    fn a_relative_target_without_a_directory_is_dropped_and_the_set_says_so() {
        // A real temporary directory, not a `/base/src` literal: on Windows a path
        // without a drive prefix is relative, and the assertion would invert.
        let dir = stdx::test_temp::tempdir().unwrap();
        let absolute = dir.path().canonicalize().unwrap().join("src");
        let resolved = ResolvedTargets::resolve(
            vec![
                WatchTarget::recursive(PathBuf::from("src")),
                WatchTarget::recursive(absolute.clone()),
            ],
            None,
        );

        assert!(!resolved.is_complete(), "coverage cannot be claimed over a dropped target");
        let placed: Vec<&PathBuf> = resolved.as_slice().iter().map(|t| &t.path).collect();
        assert_eq!(placed, vec![&absolute], "what could be placed is still watched");
    }

    /// A rescan notice is not a change to the path it names — it says the event
    /// stream itself lapsed, so nothing received so far can be trusted. Scope tells
    /// nothing about what was lost, and dropping the notice would leave consumers
    /// serving stale results with the hub reporting good health. Inotify raises it
    /// without a path, FSEvents attaches one (the workspace directory, quite
    /// possibly outside every scan root) — which is exactly where a scope filter
    /// would swallow it.
    #[test]
    fn a_rescan_notice_outside_the_scope_still_degrades() {
        // The flag is an attribute in its own right: nothing in the contract ties it
        // to one kind, so every kind a backend may pair it with must degrade. Each
        // kind gets its own hub — health does not reset between notices.
        for kind in [
            EventKind::Other,
            EventKind::Create(CreateKind::File),
            EventKind::Modify(ModifyKind::Any),
            EventKind::Remove(RemoveKind::File),
            EventKind::Access(watch_backend::event::AccessKind::Close(
                watch_backend::event::AccessMode::Write,
            )),
        ] {
            let project = nested_project();
            let hub = project.hub();
            let notice = Event::new(kind)
                .add_path(project.workspace.join("vendor"))
                .set_flag(watch_backend::event::Flag::Rescan);
            hub.ingest_for_test(Ok(notice));

            assert_eq!(
                hub.health(),
                Health::Degraded(DegradeReason::UnknownEvent),
                "a rescan notice carrying {kind:?} must still degrade"
            );
        }
    }

    /// An ordinary file outside every scan root is not a config file and not a
    /// directory — the plainest way to be out of scope, and the one a
    /// directory-only filter would miss.
    #[test]
    fn an_ordinary_file_outside_the_scope_is_not_recorded() {
        let project = nested_project();
        let hub = project.hub();
        let cursor = hub.subscribe();

        let stray = project.workspace.join("notes.tmp");
        std::fs::write(&stray, "x").unwrap();
        hub.ingest_for_test(change_event(EventKind::Modify(ModifyKind::Any), stray));

        assert!(hub.drain(cursor).entries.is_empty());
    }

    /// Every project-config name — not just the TOML one — reaches consumers from
    /// the workspace directory, even though that directory is not a scan root.
    /// This is what the non-recursive workspace target exists for.
    #[test]
    fn every_config_file_name_in_the_workspace_is_recorded() {
        for name in project_model::PROJECT_INPUT_FILE_NAMES {
            let project = nested_project();
            let hub = project.hub();
            let cursor = hub.subscribe();

            let config = project.workspace.join(name);
            std::fs::write(&config, "{}").unwrap();
            hub.ingest_for_test(change_event(EventKind::Modify(ModifyKind::Any), config));

            assert!(
                !hub.drain(cursor).entries.is_empty(),
                "a change to {name} must reach consumers"
            );
        }
    }

    /// The config predicate reads the NAME and the PARENT, never the disk: a
    /// deleted config is exactly as topology-shaping as an edited one, and a
    /// predicate gated on "the file exists" would drop it.
    #[test]
    fn every_config_file_removal_in_the_workspace_is_recorded() {
        for name in project_model::PROJECT_INPUT_FILE_NAMES {
            let project = nested_project();
            let hub = project.hub();
            let cursor = hub.subscribe();

            let config = project.workspace.join(name);
            hub.ingest_for_test(change_event(EventKind::Remove(RemoveKind::File), config));

            let batch = hub.drain(cursor);
            assert_eq!(batch.entries.len(), 1, "the removal of {name} must reach consumers");
            assert_eq!(batch.entries[0].kind, ChangeKind::MaybeRemoved);
        }
    }

    /// The config exception is anchored to the workspace directory. The same name
    /// deeper down, outside every scan root, is somebody else's file.
    #[test]
    fn a_config_name_outside_the_workspace_directory_is_not_recorded() {
        let project = nested_project();
        let hub = project.hub();
        let cursor = hub.subscribe();

        let nested = project.workspace.join("vendor").join(project_model::CONFIG_FILE_NAMES[0]);
        std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
        std::fs::write(&nested, "{}").unwrap();
        hub.ingest_for_test(change_event(EventKind::Modify(ModifyKind::Any), nested));

        assert!(hub.drain(cursor).entries.is_empty());
    }

    /// The two permissions add up rather than cancel: a config NAME grants the
    /// right to record, never the right to walk. A directory carrying that name is
    /// still a foreign directory.
    #[test]
    fn a_directory_named_like_a_config_is_not_walked() {
        let project = nested_project();
        let hub = project.hub();

        let trap = project.workspace.join(project_model::CONFIG_FILE_NAMES[0]);
        std::fs::create_dir_all(&trap).unwrap();
        std::fs::write(trap.join("payload.tmp"), "x").unwrap();

        let walks_before = subtree_walks();
        let rewatch =
            hub.inner.ingest_event(change_event(EventKind::Create(CreateKind::Folder), trap));

        assert_eq!(subtree_walks(), walks_before, "a config-named directory is not walked");
        assert!(rewatch.is_empty(), "and is not taken under recursive watch");
    }

    /// Positive control for the case above, and the reason it must be worded
    /// carefully: in a FLAT project the workspace IS the scan root, so a
    /// config-named directory sits under a scan root and is walked on the ordinary
    /// rule. Forbidding it outright would silently drop the contents of a moved
    /// directory.
    #[test]
    fn a_config_named_directory_under_a_scan_root_is_walked() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let hub = WorkspaceChangeHub::start_targets(watch_targets_for(
            &root,
            std::slice::from_ref(&root),
        ));
        assert!(hub.wait_until_watching());

        let trap = root.join(project_model::CONFIG_FILE_NAMES[0]);
        std::fs::create_dir_all(&trap).unwrap();
        std::fs::write(trap.join("Module.bsl"), "Процедура П() КонецПроцедуры").unwrap();

        let walks_before = subtree_walks();
        let rewatch = hub
            .inner
            .ingest_event(change_event(EventKind::Create(CreateKind::Folder), trap.clone()));

        assert_eq!(subtree_walks(), walks_before + 1, "under a scan root it is walked");
        assert_eq!(rewatch, vec![trap]);
    }

    /// A scan root declared through a symlink sends events spelled the DECLARED
    /// way: `dedup_targets` decides by canonical path but hands `watcher.watch`
    /// the raw spelling. A predicate comparing against one spelling alone would
    /// throw the whole tree away.
    #[cfg(unix)]
    #[test]
    fn both_spellings_of_a_scan_root_are_in_scope() {
        // Resolved, so that the spelling this test calls canonical really is one: under an
        // unresolved link component `real` is a THIRD spelling, neither declared nor
        // canonical, and the case the test means to cover would never be reached.
        let (_dir, workspace) = resolved_tempdir();
        let real = workspace.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = workspace.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let hub = WorkspaceChangeHub::start_targets(watch_targets_for(
            &workspace,
            std::slice::from_ref(&link),
        ));
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();

        // Two DIFFERENT files, one fed by each spelling: feeding one file twice
        // would prove nothing, since both spellings coalesce onto a single key and
        // dropping either would leave the count unchanged.
        std::fs::write(real.join("Declared.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        std::fs::write(real.join("Canonical.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        hub.ingest_for_test(change_event(
            EventKind::Modify(ModifyKind::Any),
            link.join("Declared.bsl"),
        ));
        hub.ingest_for_test(change_event(
            EventKind::Modify(ModifyKind::Any),
            real.join("Canonical.bsl"),
        ));

        let names = entry_names(&hub.drain(cursor));
        assert!(
            names.iter().any(|p| p.ends_with("Declared.bsl")),
            "the declared spelling — what the watcher actually reports — is in scope"
        );
        assert!(names.iter().any(|p| p.ends_with("Canonical.bsl")), "and so is the canonical one");
    }

    /// A directory MOVED into the tree arrives as `Modify(Name(To))`, never as a
    /// `Create`. Its files did not change — their path did — so they fire no events
    /// of their own: unless the arrival itself is walked, nothing in it is ever
    /// indexed until a full reconcile.
    #[test]
    fn a_directory_moved_into_a_scan_root_is_walked() {
        let project = nested_project();
        let hub = project.hub();
        let cursor = hub.subscribe();

        let staged = project.staged_dir("moved");
        let landed = project.scan_root.join("CommonModules");
        std::fs::rename(&staged, &landed).unwrap();

        let walks_before = subtree_walks();
        let rewatch = hub.inner.ingest_event(change_event(
            EventKind::Modify(ModifyKind::Name(watch_backend::event::RenameMode::To)),
            landed.clone(),
        ));

        assert_eq!(subtree_walks(), walks_before + 1, "the arrived directory is walked");
        assert_eq!(rewatch, vec![landed], "and taken under recursive watch");
        assert!(
            entry_names(&hub.drain(cursor)).iter().any(|p| p.ends_with("Module.bsl")),
            "the content that rode along with it reaches the accumulator"
        );
    }

    /// Only `Name` widens the branch. A `chmod` on a directory is a `Modify` too,
    /// and walking a large tree for it would be pure waste — the plainest wrong
    /// widening (to any `Modify`) is exactly what this guards against.
    #[test]
    fn a_non_rename_modify_of_a_directory_is_not_walked() {
        let project = nested_project();
        let hub = project.hub();

        let dir = project.scan_root.join("CommonModules");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Module.bsl"), "Процедура П() КонецПроцедуры").unwrap();

        for kind in [
            ModifyKind::Metadata(watch_backend::event::MetadataKind::Permissions),
            ModifyKind::Data(watch_backend::event::DataChange::Any),
            ModifyKind::Any,
            ModifyKind::Other,
        ] {
            let walks_before = subtree_walks();
            let rewatch =
                hub.inner.ingest_event(change_event(EventKind::Modify(kind), dir.clone()));
            assert_eq!(subtree_walks(), walks_before, "a {kind:?} on a directory is not walked");
            assert!(rewatch.is_empty(), "and does not take it under recursive watch");
        }
    }

    /// A mixed `Name(Both)` carries the vanished path and the arrived one in a
    /// single event, and a rename out of a scan root puts them on opposite sides
    /// of the boundary. Filtering per EVENT would let the foreign directory
    /// through; the filter is per PATH.
    #[test]
    fn a_rename_across_the_boundary_filters_each_path() {
        let project = nested_project();
        let hub = project.hub();
        let cursor = hub.subscribe();

        let gone = project.scan_root.join("Catalogs");
        let landed = project.workspace.join("vendor");
        std::fs::create_dir_all(&landed).unwrap();
        std::fs::write(landed.join("Module.bsl"), "Процедура П() КонецПроцедуры").unwrap();

        let walks_before = subtree_walks();
        let rewatch = hub.inner.ingest_event(event_with_paths(
            EventKind::Modify(ModifyKind::Name(watch_backend::event::RenameMode::Both)),
            vec![gone.clone(), landed],
        ));

        assert_eq!(subtree_walks(), walks_before, "the arrived foreign directory is not walked");
        assert!(rewatch.is_empty());
        let batch = hub.drain(cursor);
        assert_eq!(batch.entries.len(), 1, "only the in-scope path is recorded");
        assert_eq!(batch.entries[0].raw, gone);
    }

    #[test]
    fn create_then_delete_in_one_window_settles_on_removal() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let file = dir.path().join("Module.bsl");
        std::fs::write(&file, "Процедура П()\nКонецПроцедуры").unwrap();

        let mut acc = Accumulator::new(64);
        let cursor = acc.subscribe(None);
        // First event fires while the file exists.
        let (canonical, kind) = classify_path(&file).unwrap();
        assert_eq!(kind, ChangeKind::MaybeChanged);
        acc.record(canonical, file.clone(), kind);

        // The file is deleted before the next event is classified: on-disk truth
        // now says removed, and that is what the coalesced entry must reflect. The
        // create and remove must land on the SAME canonical key so they coalesce.
        std::fs::remove_file(&file).unwrap();
        let (canonical, kind) = classify_path(&file).unwrap();
        assert_eq!(kind, ChangeKind::MaybeRemoved);
        acc.record(canonical, file.clone(), kind);

        let batch = acc.drain(cursor);
        assert_eq!(batch.entries.len(), 1, "the path coalesced to a single entry");
        assert_eq!(batch.entries[0].kind, ChangeKind::MaybeRemoved);
    }

    #[cfg(unix)]
    #[test]
    fn create_then_remove_coalesce_under_symlinked_root() {
        // A symlinked directory component makes the raw and canonical spellings
        // differ. The removal key must still match the create key (via the parent's
        // canonicalization) so the two coalesce instead of leaving a ghost entry.
        let dir = stdx::test_temp::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &link).unwrap();
        #[cfg(not(unix))]
        return;

        #[cfg(unix)]
        {
            let via_link = link.join("Module.bsl");
            std::fs::write(&via_link, "x").unwrap();

            let mut acc = Accumulator::new(64);
            let cursor = acc.subscribe(None);
            let (create_key, _) = classify_path(&via_link).unwrap();
            acc.record(create_key, via_link.clone(), ChangeKind::MaybeChanged);

            std::fs::remove_file(&via_link).unwrap();
            let (remove_key, kind) = classify_path(&via_link).unwrap();
            assert_eq!(kind, ChangeKind::MaybeRemoved);
            acc.record(remove_key, via_link.clone(), kind);

            let batch = acc.drain(cursor);
            assert_eq!(batch.entries.len(), 1, "create+remove coalesced under the symlink");
            assert_eq!(batch.entries[0].kind, ChangeKind::MaybeRemoved);
        }
    }

    #[test]
    fn removed_extensionless_path_is_a_subtree_removal() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let gone = dir.path().join("Catalogs");
        let (_canonical, kind) = classify_path(&gone).unwrap();
        assert_eq!(kind, ChangeKind::SubtreeRemoved);
    }

    #[test]
    fn reclamation_releases_entries_once_all_cursors_advance() {
        let mut acc = Accumulator::new(64);
        let a = acc.subscribe(None);
        let b = acc.subscribe(None);

        for i in 0..10 {
            let p = PathBuf::from(format!("/f{i}.bsl"));
            acc.record(p.clone(), p, ChangeKind::MaybeChanged);
        }
        assert_eq!(acc.entries.len(), 10);

        // A drains; B has not, so nothing is reclaimed yet (B still needs them).
        let _ = acc.drain(a);
        assert_eq!(acc.entries.len(), 10, "the slower cursor still holds the entries");

        // B drains; now the slowest cursor has advanced and the map empties.
        let _ = acc.drain(b);
        assert_eq!(acc.entries.len(), 0, "entries release once every cursor passed them");

        // Cap counts undrained in-flight paths, so post-drain recording keeps going
        // without ever tripping overflow.
        for i in 0..200 {
            let p = PathBuf::from(format!("/g{i}.bsl"));
            acc.record(p.clone(), p, ChangeKind::MaybeChanged);
            let _ = acc.drain(a);
            let _ = acc.drain(b);
        }
        assert_eq!(acc.health(), Health::Healthy, "steady drain never overflows");
        assert!(acc.entries.is_empty());
    }

    /// One consumer stopping must cost the others nothing. A cursor that stops draining
    /// pins the reclaim floor for everyone, so the cap is reached over and over, and the
    /// price of the cap — a full reconcile — used to be charged to every cursor alive.
    ///
    /// The one that keeps up is subscribed FIRST on purpose: with the other order an
    /// implementation sacrificing the OLDEST cursor rather than the furthest behind
    /// passes this gate while still punishing exactly the wrong one.
    #[test]
    fn a_cursor_that_keeps_up_pays_nothing_for_one_that_stopped() {
        let mut acc = Accumulator::new(2);
        let fast = acc.subscribe(None);
        let _stalled = acc.subscribe(None);

        for n in 0..5 {
            let p = PathBuf::from(format!("/p{n}.bsl"));
            acc.record(p.clone(), p, ChangeKind::MaybeChanged);
            let batch = acc.drain(fast);
            assert!(!batch.rescan_required, "step {n}: keeping up must cost no reconcile");
            assert_eq!(batch.entries.len(), 1, "step {n}: and must deliver the path itself");
        }
        assert!(acc.entries.len() <= acc.cap, "the cap still bounds the accumulator");
    }

    #[test]
    fn materialized_batch_advances_only_after_ack() {
        let mut acc = Accumulator::new(8);
        let cursor = acc.subscribe(None);
        let first = PathBuf::from("/first.bsl");
        acc.record(first.clone(), first, ChangeKind::MaybeChanged);
        acc.enter_rescan(false, DegradeReason::Overflow);

        let batch = acc.materialize(cursor);
        assert_eq!(batch.entries.len(), 1);
        assert!(batch.rescan_required);
        assert_eq!(acc.materialize(cursor).entries.len(), 1, "refusal keeps the same batch");

        let second = PathBuf::from("/second.bsl");
        acc.record(second.clone(), second, ChangeKind::MaybeChanged);
        acc.acknowledge(&batch);
        let next = acc.materialize(cursor);
        assert_eq!(next.entries.len(), 1, "drift newer than the checkpoint remains pending");
        assert!(next.rescan_required, "a changed generation keeps the rescan obligation");

        acc.acknowledge(&next);
        let empty = acc.materialize(cursor);
        assert!(empty.entries.is_empty());
        assert!(!empty.rescan_required);
    }

    /// The one who fell behind is told, and told once: it lost detail, and silence would
    /// leave it serving state that predates changes nobody will ever replay for it.
    #[test]
    fn the_cursor_that_fell_behind_is_told_to_reconcile() {
        let mut acc = Accumulator::new(2);
        let fast = acc.subscribe(None);
        let stalled = acc.subscribe(None);

        for n in 0..5 {
            let p = PathBuf::from(format!("/p{n}.bsl"));
            acc.record(p.clone(), p, ChangeKind::MaybeChanged);
            let _ = acc.drain(fast);
        }
        assert!(acc.drain(stalled).rescan_required, "the cursor that lost detail must know");
        assert!(!acc.drain(stalled).rescan_required, "and be told exactly once");
    }

    /// Only the FURTHEST behind pays. With three cursors at three different positions,
    /// advancing the last one is enough to free room, and the middle one lost nothing —
    /// an implementation flagging everyone who is behind would punish it too, and the
    /// two-cursor stand cannot see that: there the second cursor is always level.
    #[test]
    fn only_the_furthest_behind_pays_for_the_overflow() {
        let mut acc = Accumulator::new(3);
        let stalled = acc.subscribe(None);
        let middle = acc.subscribe(None);
        let level = acc.subscribe(None);

        let record = |acc: &mut Accumulator, name: &str| {
            let p = PathBuf::from(name);
            acc.record(p.clone(), p, ChangeKind::MaybeChanged);
        };
        record(&mut acc, "/p1.bsl");
        let _ = acc.drain(middle);
        let _ = acc.drain(level);
        record(&mut acc, "/p2.bsl");
        let _ = acc.drain(level);
        record(&mut acc, "/p3.bsl");
        let _ = acc.drain(level);
        // `stalled` at the very beginning, `middle` one path in, `level` current.
        record(&mut acc, "/p4.bsl");

        assert!(acc.drain(stalled).rescan_required, "the furthest behind pays");
        let batch = acc.drain(middle);
        assert!(!batch.rescan_required, "the one in the middle lost nothing");
        let mut names: Vec<String> =
            batch.entries.iter().map(|e| e.raw.to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names, vec!["/p2.bsl", "/p3.bsl", "/p4.bsl"], "and keeps its exact paths");
    }

    /// Nobody is observing yet, so nobody is owed anything. Dropping the detail keeps the
    /// memory bound before the first subscriber; opening a reconcile window would hand a
    /// debt to a consumer that had not even arrived when the paths went by.
    #[test]
    fn an_overflow_before_the_first_subscriber_owes_nobody() {
        let mut acc = Accumulator::new(1);
        acc.record(PathBuf::from("/a.bsl"), PathBuf::from("/a.bsl"), ChangeKind::MaybeChanged);
        acc.record(PathBuf::from("/b.bsl"), PathBuf::from("/b.bsl"), ChangeKind::MaybeChanged);

        assert!(acc.entries.len() <= acc.cap, "the cap holds before anyone subscribes");
        assert_eq!(acc.health(), Health::Healthy, "an unobserved drop is nobody's debt");
        let first = acc.subscribe(None);
        assert!(!acc.drain(first).rescan_required, "and the first arrival inherits nothing");
    }

    /// A cursor falling behind is not a loss of the stream. Nothing was dropped for anyone
    /// else, so a consumer arriving afterwards owes no reconcile — and the debt of the one
    /// that did fall behind has to be visible on ITS health, which needs a reason of its
    /// own: reusing `Overflow` would put the two events back under one name.
    #[test]
    fn a_lagging_cursor_is_its_own_debt_and_not_the_streams() {
        let mut acc = Accumulator::new(2);
        let stalled = acc.subscribe(None);
        for n in 0..4 {
            let p = PathBuf::from(format!("/p{n}.bsl"));
            acc.record(p.clone(), p, ChangeKind::MaybeChanged);
        }

        assert_eq!(acc.health(), Health::Healthy, "the stream lost nothing");
        let late = acc.subscribe(None);
        assert!(!acc.drain(late).rescan_required, "so a newcomer owes nothing");

        let Health::Degraded(reason) = acc.health_for(Some(stalled)) else {
            panic!("the cursor that lost detail is not healthy");
        };
        assert_ne!(reason, DegradeReason::Overflow, "its own lag is not a loss of the stream");
    }

    /// A lag is a loss with an identity of its own.
    ///
    /// The token is what a consumer tells one loss from another by — a reconcile says the
    /// detail is gone, and the fact number cannot say it, so the same number twice IS the same
    /// event and is deduplicated. A cursor cut out of entries it had not drained lost something
    /// nobody else lost; handing it the last SHARED loss number made its reconcile read as a
    /// repeat of an event it had already acted on, and the debt it should have opened was
    /// dropped on the way in.
    #[test]
    fn a_cursor_cut_out_of_its_entries_reports_a_loss_of_its_own() {
        let mut acc = Accumulator::new(2);
        let lagging = acc.subscribe(None);
        let other = acc.subscribe(None);
        let record = |acc: &mut Accumulator, name: &str| {
            let p = PathBuf::from(name);
            acc.record(p.clone(), p, ChangeKind::MaybeChanged);
        };

        // One loss of the stream, seen by both: the same event, and both must say so.
        acc.enter_rescan(false, DegradeReason::RuntimeError);
        let shared_lagging = acc.drain(lagging).loss_token().expect("the window is a loss");
        let shared_other = acc.drain(other).loss_token().expect("the window is a loss");
        assert_eq!(
            shared_lagging, shared_other,
            "one loss reaching two cursors is one event and must carry one identity",
        );

        // And now a loss of one cursor's own: `other` keeps draining, `lagging` does not, and
        // the cap cuts it out of what it never read.
        for name in ["/p1.bsl", "/p2.bsl", "/p3.bsl", "/p4.bsl"] {
            record(&mut acc, name);
            acc.drain(other);
        }
        let batch = acc.drain(lagging);
        assert!(batch.rescan_required, "the stand needs the lagging cursor to have been cut");
        assert_ne!(
            batch.loss_token().expect("a cut is a loss"),
            shared_lagging,
            "a lag was handed the identity of the shared loss it had already acted on",
        );
    }

    /// A newcomer inheriting an open window is handed THAT window's identity.
    ///
    /// Cutting a cursor that already owed the window issues nothing — its debt covers the cut —
    /// but it still moved the counter, and a newcomer inheriting the window took its number
    /// from the counter. One loss then reached a consumer under two names, and the second
    /// name revived its budgets a second time.
    #[test]
    fn a_newcomer_inherits_the_identity_of_the_window_it_joins() {
        let mut acc = Accumulator::new(2);
        let behind = acc.subscribe(None);
        let current = acc.subscribe(None);
        acc.enter_rescan(false, DegradeReason::RuntimeError);
        let window = acc.materialize(behind).loss_token().expect("the window is a loss");

        // `current` reconciles and keeps up; `behind` does not, and the cap cuts it while it
        // still owes the window.
        acc.drain(current);
        for name in ["/p1.bsl", "/p2.bsl", "/p3.bsl", "/p4.bsl"] {
            let path = PathBuf::from(name);
            acc.record(path.clone(), path, ChangeKind::MaybeChanged);
            acc.drain(current);
        }
        assert_eq!(
            acc.materialize(behind).loss_token(),
            Some(window),
            "the stand needs the cut cursor still owing the window, under its identity",
        );
        // And a loss of another cursor's own after the window: the counter moves past it.
        acc.force_rescan(current, DegradeReason::RewatchFailed);

        let newcomer = acc.subscribe(None);
        assert_eq!(
            acc.materialize(newcomer).loss_token(),
            Some(window),
            "a newcomer inheriting the open window was given another identity for the same loss",
        );
    }

    /// A reconcile forced on one cursor is a loss of its own, with an identity of its own.
    ///
    /// Left without one, its batch borrowed the number of the last loss issued — which is the
    /// number a consumer has usually just acted on, so the new debt read as a repeat and was
    /// dropped on the way in.
    #[test]
    fn a_forced_reconcile_is_not_named_after_a_loss_already_acted_on() {
        let mut acc = Accumulator::new(4);
        let early = acc.subscribe(None);
        acc.enter_rescan(false, DegradeReason::RuntimeError);
        let acted_on = acc.drain(early).loss_token().expect("the window is a loss");

        let late = acc.subscribe(None);
        acc.force_rescan(late, DegradeReason::RewatchFailed);
        let batch = acc.materialize(late);
        assert!(batch.rescan_required, "the forced reconcile is owed");
        assert_ne!(
            batch.loss_token(),
            Some(acted_on),
            "a reconcile forced on a newcomer was named after a loss the consumer already acted on",
        );
        assert_eq!(
            acc.materialize(late).loss_token(),
            batch.loss_token(),
            "re-materialising the same debt moved its identity",
        );
    }

    /// Re-subscribing carries a debt across with the identity it was issued under.
    ///
    /// A consumer re-subscribes to take a fresh baseline, and the debt goes with it — but under
    /// a new number, so the consumer that had already seen the old one read the same loss as a
    /// new event and paid for it again.
    #[test]
    fn a_resubscribed_debt_keeps_its_identity() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start(vec![dir.path().to_path_buf()]);
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();
        hub.inner.lock_acc().enter_rescan(false, DegradeReason::RuntimeError);
        let before = hub.materialize(cursor);
        assert!(before.rescan_required, "the stand needs a debt to carry");

        let (replaced, _) = hub.resubscribe(cursor);
        let after = hub.materialize(replaced);
        hub.shutdown();
        assert!(after.rescan_required, "the debt did not survive re-subscribing");
        assert_eq!(
            after.loss_token(),
            before.loss_token(),
            "re-subscribing re-issued the same loss under a new identity",
        );
    }

    /// A debt of one cursor's own is not the shared window. Left conflated, a private lag
    /// keeps the window open after every cursor that owed the SHARED reconcile has paid,
    /// so `health()` stays degraded and every newcomer inherits a full reconcile it owes
    /// to nobody — the same "one silent consumer taxes the rest" this node removes,
    /// re-entering by the back door.
    #[test]
    fn a_private_lag_does_not_hold_the_shared_window_open() {
        let mut acc = Accumulator::new(2);
        let lagging = acc.subscribe(None);
        let other = acc.subscribe(None);
        let record = |acc: &mut Accumulator, name: &str| {
            let p = PathBuf::from(name);
            acc.record(p.clone(), p, ChangeKind::MaybeChanged);
        };

        acc.enter_rescan(false, DegradeReason::RuntimeError);
        record(&mut acc, "/p1.bsl");
        assert!(acc.drain(lagging).rescan_required, "it owed the shared window too");

        // Now `lagging` falls behind on its own while `other` still owes the window.
        for name in ["/p2.bsl", "/p3.bsl", "/p4.bsl", "/p5.bsl"] {
            record(&mut acc, name);
        }
        assert!(acc.drain(other).rescan_required, "the last debtor of the window pays");

        assert_eq!(acc.health(), Health::Healthy, "the shared window is closed");
        let late = acc.subscribe(None);
        assert!(
            !acc.drain(late).rescan_required,
            "and a newcomer owes nothing for somebody else's private lag"
        );
    }

    /// `health_for` has to carry BOTH standing conditions of the hub, and one stand cannot
    /// show that: with a single test the carrier that is missing is exactly the one the
    /// stand does not raise. This is the thread that never started.
    #[test]
    fn a_hub_that_never_started_is_unhealthy_for_every_cursor() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start_with_unstartable_thread(vec![WatchTarget::recursive(
            dir.path().to_path_buf(),
        )]);
        let cursor = hub.subscribe();
        let _ = hub.drain(cursor);

        assert_eq!(
            hub.health_for(Some(cursor)),
            Health::Degraded(DegradeReason::WatcherSetup),
            "a hub that will never watch is nobody's fast path"
        );
    }

    /// The other carrier: a declared root nothing watches. The cursor is drained clean, so
    /// its own debt cannot be what answers here — and without this the blind branch of
    /// `health_for` is held by no test at all, while consumers keep trusting a stream that
    /// does not cover the root.
    #[cfg(unix)]
    #[test]
    fn a_blind_hub_is_unhealthy_for_a_cursor_that_owes_nothing() {
        let (_dir, _a, _b, hub, _refusals) = partly_blind_hub();
        let cursor = hub.subscribe();
        assert!(hub.drain(cursor).rescan_required, "the blindness was announced");
        assert!(!hub.drain(cursor).rescan_required, "and acknowledged");

        assert_eq!(
            hub.health_for(Some(cursor)),
            Health::Degraded(DegradeReason::RewatchFailed),
            "a root nothing watches is the hub's condition, not this cursor's debt"
        );
    }

    /// A genuine loss of the stream is everyone's, and is told to each cursor exactly
    /// once. Driven through `enter_rescan` directly, because the accumulator's own cap no
    /// longer produces this: filling the cap is one consumer falling behind, which is a
    /// different event under a different name.
    #[test]
    fn a_lost_stream_is_told_to_each_cursor_once_then_recovers() {
        let mut acc = Accumulator::new(2);
        let a = acc.subscribe(None);
        let b = acc.subscribe(None);

        acc.enter_rescan(true, DegradeReason::Overflow);
        assert_eq!(acc.health(), Health::Degraded(DegradeReason::Overflow));
        assert!(acc.entries.is_empty(), "a lost stream drops the untrusted detail");

        acc.record(PathBuf::from("/d.bsl"), PathBuf::from("/d.bsl"), ChangeKind::MaybeChanged);
        assert_eq!(acc.entries.len(), 1, "new changes after the loss are captured");

        let batch_a = acc.drain(a);
        assert!(batch_a.rescan_required);
        assert!(!acc.drain(a).rescan_required, "the flag is delivered only once");
        // A alone acknowledging is not enough; B still owes a reconcile.
        assert_eq!(acc.health(), Health::Degraded(DegradeReason::Overflow));

        assert!(acc.drain(b).rescan_required);
        assert_eq!(acc.health(), Health::Healthy, "recovers once all cursors confirm");
    }

    /// A debt can be settled by leaving as well as by acknowledging. A consumer that never
    /// started releases its cursor and takes its share of the window with it; if only a
    /// drain could close the window, one that nobody is left to acknowledge would outlive
    /// every party to it and be inherited by whoever subscribes next — who would pay for it
    /// with a full reconcile of a loss that happened before it existed.
    #[test]
    fn a_window_nobody_is_left_to_acknowledge_does_not_outlive_them() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start(vec![dir.path().to_path_buf()]);
        assert!(hub.wait_until_watching());

        let lease = CursorLease::new(hub.clone());
        hub.degrade_external();
        assert!(matches!(hub.health(), Health::Degraded(_)), "the window is open");

        drop(lease);

        assert_eq!(hub.health(), Health::Healthy, "the last party to the window took it away");
        let newcomer = hub.subscribe();
        assert!(
            !hub.drain(newcomer).rescan_required,
            "and a newcomer inherits nothing it could not have observed",
        );
    }

    /// Taking a fresh cursor is not the same as going away, and only the second settles a
    /// debt. A consumer re-subscribes to take a new baseline, and the build that follows can
    /// fail — leaving the old state served by a cursor that now owes nothing, with the
    /// events it was owed for long gone. The debt belongs to the consumer, not to the id.
    #[test]
    fn a_consumer_taking_a_fresh_cursor_carries_its_debt_with_it() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start(vec![dir.path().to_path_buf()]);
        assert!(hub.wait_until_watching());

        let sink = hub.subscribe();
        let diagnostics = hub.subscribe();
        hub.degrade_external();
        assert!(hub.drain(sink).rescan_required, "the sink acknowledges the window");

        let (diagnostics, _) = hub.resubscribe(diagnostics);

        assert!(
            hub.drain(diagnostics).rescan_required,
            "a rebuild that has not happened yet cannot have settled the debt",
        );
    }

    /// Settling pays the carried debt — and nothing else. The cursor's POSITION is where the
    /// re-subscription put it, so an entry that landed afterwards is still delivered by the
    /// next drain. Settling by draining would have consumed the position with the debt and
    /// dropped that entry in the rebuild's own window.
    #[test]
    fn settling_a_carried_debt_closes_it_without_swallowing_later_entries() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start(vec![dir.path().to_path_buf()]);
        assert!(hub.wait_until_watching());

        let cursor = hub.subscribe();
        hub.degrade_external();
        let (replaced, carried) = hub.resubscribe(cursor);
        let carried = carried.expect("the window's debt was carried onto the fresh cursor");

        // An entry that lands after the re-subscription: it belongs to the window the
        // rebuild's own baseline scan cannot contain.
        let after = dir.path().join("After.bsl");
        hub.inner.lock_acc().record(after.clone(), after.clone(), ChangeKind::MaybeChanged);

        assert!(hub.settle_carried_debt(replaced, &carried), "the carried debt was not settled");
        assert_eq!(hub.health(), Health::Healthy, "and the window it belonged to is closed");

        let batch = hub.drain(replaced);
        assert!(
            batch.entries.iter().any(|entry| entry.raw == after),
            "settling the debt swallowed an entry that landed after the re-subscription",
        );
        assert!(!batch.rescan_required, "the settled debt is not owed again");
    }

    /// A settlement names ONE loss. A window raised after the re-subscription is a different
    /// loss, and the old token must not pay it: the rebuild that earned the settle happened
    /// before that loss existed.
    #[test]
    fn a_debt_replaced_after_resubscribing_is_not_settled_by_the_old_token() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start(vec![dir.path().to_path_buf()]);
        assert!(hub.wait_until_watching());

        let cursor = hub.subscribe();
        hub.degrade_external();
        let (replaced, first) = hub.resubscribe(cursor);
        let first = first.expect("the first window's debt was carried onto the fresh cursor");

        // A second loss lands between the re-subscription and the rebuild's success.
        hub.degrade_external();

        assert!(
            !hub.settle_carried_debt(replaced, &first),
            "a superseded identity settled the window that replaced it",
        );
        assert!(
            matches!(hub.health(), Health::Degraded(_)),
            "the newer window is still owed and must still read as degraded",
        );
        let batch = hub.drain(replaced);
        assert!(batch.rescan_required, "and it is still demanded of the consumer");
        assert_ne!(batch.loss_token(), Some(first.loss), "under an identity of its own");
    }

    /// The token a re-subscription hands back is captured UNDER the accumulator hold that does
    /// the carry, never read back from the fresh cursor afterwards. A read-back token is taken
    /// after `drop(acc)`, so a window raised in between renames the loss it names — and the
    /// rebuild that later settles that token answers a reconcile it never performed.
    ///
    /// The interleaving is provoked through a lock the gap itself already takes, not through a
    /// production hook: this thread holds the accumulator and spawns the worker, which blocks
    /// on it; while still holding it, this thread takes `blind_targets` — the lock the SECOND
    /// blindness read takes, which the worker (stuck on the accumulator) can not reach yet.
    /// On release the worker carries the debt, drops `acc` and stops on that second read,
    /// holding nothing; this thread waits for the old cursor to leave the map and raises a
    /// fresh window right there, with the worker still in the gap.
    ///
    /// The worker is placed past its first read by a pause: nothing it does between that read
    /// and the accumulator shows outside the hub. A worker the pause has not moved that far
    /// blocks on the lock this thread then takes, and the two wait on each other, so the stand
    /// belongs to the timing profile.
    #[test]
    #[cfg_attr(
        not(timing_contract),
        ignore = "необязательный тест: a pause places the worker past its first read; запуск: CARGO_TARGET_DIR=target-timing RUSTFLAGS='--cfg timing_contract' cargo test --workspace"
    )]
    fn resubscribing_captures_the_debt_it_carried_before_a_window_can_replace_it() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start(vec![dir.path().to_path_buf()]);
        assert!(hub.wait_until_watching());

        let cursor = hub.subscribe();
        hub.degrade_external();

        let guard = hub.inner.lock_acc();
        let carried_loss = guard
            .cursors
            .get(&cursor.id)
            .and_then(|cursor| cursor.loss)
            .expect("the stand needs an owed window to carry");
        let old_id = cursor.id;
        let hub2 = hub.clone();
        let worker = std::thread::spawn(move || hub2.resubscribe(cursor));
        // The worker passes the first blindness read and stops on the accumulator this thread
        // holds. It cannot reach the second one yet, so taking that lock here is safe.
        std::thread::sleep(Duration::from_millis(50));
        let blind = hub.inner.blind_targets.lock().unwrap_or_else(|e| e.into_inner());
        drop(guard);
        // The carry is done the moment the old cursor leaves the map; raise the window then,
        // while the worker waits on `blind` just past `drop(acc)`.
        let mut patience =
            test_support::Patience::new(test_support::STATE_CEILING, Duration::from_micros(100));
        loop {
            let mut acc = hub.inner.lock_acc();
            if !acc.cursors.contains_key(&old_id) {
                acc.enter_rescan(false, DegradeReason::RuntimeError);
                break;
            }
            drop(acc);
            assert!(patience.allows(), "the carry never happened");
            std::thread::sleep(Duration::from_micros(100));
        }
        drop(blind);
        let (replaced, token) = crate::test_wait::join(worker, "resubscribe worker exits").unwrap();
        let token = token.expect("the carry reported a token");
        assert_eq!(token.loss, carried_loss, "the token named a loss the carry did not write");
        hub.unsubscribe(replaced);
        hub.shutdown();
    }

    /// The token a re-subscription hands back names the debt the OLD cursor carried, captured
    /// from the carry itself — not a number read back from the fresh cursor afterwards. A
    /// cursor already owing a window keeps that loss through the re-subscription, and the
    /// token IS that loss; the pair then settles exactly the carried window.
    #[test]
    fn resubscribing_captures_the_debt_it_carried() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start(vec![dir.path().to_path_buf()]);
        assert!(hub.wait_until_watching());

        let cursor = hub.subscribe();
        hub.degrade_external();
        // The loss the old cursor owes, read from the accumulator before the re-subscription.
        let before = hub.inner.lock_acc().cursors.get(&cursor.id).and_then(|c| c.loss);
        assert!(before.is_some(), "the stand needs an owed window");

        let (replaced, carried) = hub.resubscribe(cursor);
        let carried = carried.expect("the window's debt was carried onto the fresh cursor");
        assert_eq!(Some(carried.loss), before, "the token renames the debt that was carried");
        assert!(
            hub.settle_carried_debt(replaced, &carried),
            "the captured pair settles the window it was carried for",
        );
        hub.shutdown();
    }

    /// Settlement is by the PAIR, so a debt is paid only by the cursor that still holds both
    /// halves. A cursor carrying a debt of its own, one the accumulator never issued, one that
    /// owes nothing at all, and — the half a loss cannot speak for — one whose position has
    /// moved since the carry are all refusals; the alternative being a rebuild that answers a
    /// reconcile it never performed.
    #[test]
    fn settling_a_debt_is_refused_for_a_cursor_that_does_not_hold_it() {
        let mut acc = Accumulator::new(4);
        let debtor = acc.subscribe(None);
        acc.enter_rescan(false, DegradeReason::RuntimeError);
        let (shared, debtor_pos) = {
            let cursor = acc.cursors.get(&debtor).expect("the debtor");
            (cursor.loss.expect("the window was issued an identity"), cursor.pos)
        };
        let held = CarriedDebt { loss: shared, pos: debtor_pos };

        // A cursor carrying a debt of its OWN: same accumulator, a different loss.
        let forced = acc.subscribe(Some(DegradeReason::WatcherSetup));
        let (own, forced_pos) = {
            let cursor = acc.cursors.get(&forced).expect("the forced cursor");
            (cursor.loss.expect("the forced cursor was issued one of its own"), cursor.pos)
        };
        assert_ne!(own, shared, "the stand needs two distinct debts");
        assert!(
            !acc.settle_carried_debt(forced, &held),
            "another cursor's loss was settled against this one",
        );

        assert!(
            !acc.settle_carried_debt(u64::MAX, &held),
            "a cursor the accumulator never issued owes nothing",
        );

        // The other half of the pair: the loss still names the carried window, but the
        // position moved — the signature of a `make_room` cut this settle may not pay.
        let moved = CarriedDebt { loss: shared, pos: debtor_pos + 1 };
        assert!(
            !acc.settle_carried_debt(debtor, &moved),
            "a cursor whose position moved was settled as if nothing had been cut",
        );

        assert!(acc.settle_carried_debt(debtor, &held), "the debtor pays its own pair");
        let forced_held = CarriedDebt { loss: own, pos: forced_pos };
        assert!(acc.settle_carried_debt(forced, &forced_held), "and the forced cursor its own");
        let healthy = acc.subscribe(None);
        assert!(
            !acc.settle_carried_debt(healthy, &held),
            "a cursor that owes nothing is not a debtor",
        );
    }

    /// A cut does not RENAME a debt, it moves the position out from under it. `make_room`
    /// advances a cursor already owing a reconcile to `max`, and leaves the loss as it was —
    /// one reconcile covers the cut too. So the old token still carries the right loss while
    /// the position has moved past entries the rebuild's baseline scan never read: a settle
    /// that answered to the loss alone would pay that reconcile and the cut entries would
    /// vanish with no debt left on the cursor.
    #[test]
    fn a_cut_during_a_carried_debt_is_not_settled_by_the_old_pair() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start_with_capacity(
            vec![WatchTarget::recursive(dir.path().to_path_buf())],
            4,
            COVERAGE_TICK_PERIOD,
        );
        assert!(hub.wait_until_watching());

        let cursor = hub.subscribe();
        hub.degrade_external();
        let (replaced, carried) = hub.resubscribe(cursor);
        let carried = carried.expect("the window's debt was carried onto the fresh cursor");

        // The rebuild is running and the accumulator overflows: `make_room` cuts the fresh
        // cursor forward. It already owes a reconcile, so the cut does not give it a new loss.
        {
            let mut acc = hub.inner.lock_acc();
            for i in 0..6 {
                let path = dir.path().join(format!("Cut{i}.bsl"));
                acc.record(path.clone(), path, ChangeKind::MaybeChanged);
            }
        }

        assert!(
            !hub.settle_carried_debt(replaced, &carried),
            "a cut was settled against a baseline scan that never read the cut entries",
        );
        assert!(
            matches!(hub.health_for(Some(replaced)), Health::Degraded(_)),
            "the cut still owes a reconcile",
        );
        let batch = hub.drain(replaced);
        assert!(
            batch.rescan_required,
            "the consumer is told to reconcile over the cut, not left believing the stream is whole",
        );
        hub.shutdown();
    }

    /// The backend dropping events is the loss that belongs to everyone: the paths were
    /// gone before the hub ever saw them, so no cursor can be spared. BOTH discriminate:
    /// an implementation opening the window only for future subscribers satisfies the
    /// late-arrival half while the cursor that was already there loses the change for good.
    #[test]
    fn a_dropped_event_is_owed_by_cursors_present_and_future() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start(vec![dir.path().to_path_buf()]);
        assert!(hub.wait_until_watching());
        let present = hub.subscribe();
        let _ = hub.drain(present);

        hub.inner.channel_overflow.store(true, Ordering::Relaxed);
        hub.inner.drain_channel_overflow();
        assert_eq!(hub.health(), Health::Degraded(DegradeReason::Overflow));

        // Subscribed while the window is still open — draining `present` first would
        // close it, and then a clean answer for `late` would be right rather than wrong.
        let late = hub.subscribe();
        assert!(
            hub.drain(present).rescan_required,
            "a cursor alive when the backend dropped events lost them too"
        );
        assert!(
            hub.drain(late).rescan_required,
            "and a cursor born inside the window cannot know what it missed either"
        );
    }

    #[test]
    fn independent_cursors_drain_their_own_deltas() {
        let mut acc = Accumulator::new(64);
        let x = acc.subscribe(None);
        acc.record(PathBuf::from("/a.bsl"), PathBuf::from("/a.bsl"), ChangeKind::MaybeChanged);
        acc.record(PathBuf::from("/b.bsl"), PathBuf::from("/b.bsl"), ChangeKind::MaybeChanged);

        let batch_x = acc.drain(x);
        assert_eq!(batch_x.entries.len(), 2);

        // Y subscribes now — it must not replay the earlier changes.
        let y = acc.subscribe(None);
        acc.record(PathBuf::from("/c.bsl"), PathBuf::from("/c.bsl"), ChangeKind::MaybeChanged);

        let batch_y = acc.drain(y);
        assert_eq!(batch_y.entries.len(), 1, "Y sees only the change after it subscribed");
        assert_eq!(batch_y.entries[0].raw, Path::new("/c.bsl"));

        let batch_x = acc.drain(x);
        assert_eq!(batch_x.entries.len(), 1, "X sees only its own delta");
        assert_eq!(batch_x.entries[0].raw, Path::new("/c.bsl"));
    }

    #[test]
    fn health_flips_on_setup_error_for_invalid_root() {
        let hub =
            WorkspaceChangeHub::start(vec![PathBuf::from("/definitely/not/a/real/path/xyzzy")]);
        assert!(!hub.wait_until_watching());
        assert_eq!(hub.health(), Health::Degraded(DegradeReason::WatcherSetup));
        assert!(!hub.is_watching());
    }

    #[test]
    fn start_arms_the_watch_asynchronously() {
        let dir = stdx::test_temp::tempdir().unwrap();
        // `start` returns immediately; the watch arms on the hub thread. Poll for it
        // rather than asserting synchronously.
        let hub = WorkspaceChangeHub::start(vec![dir.path().to_path_buf()]);
        assert!(hub.wait_until_watching(), "setup settles to watching");
        assert!(hub.is_watching());
        assert_eq!(hub.health(), Health::Healthy);
    }

    #[test]
    fn health_flips_on_unknown_event_kind() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start(vec![dir.path().to_path_buf()]);
        assert!(hub.wait_until_watching());
        assert_eq!(hub.health(), Health::Healthy);
        hub.ingest_for_test(change_event(EventKind::Other, dir.path().join("x")));
        assert_eq!(hub.health(), Health::Degraded(DegradeReason::UnknownEvent));
    }

    #[test]
    fn runtime_error_flips_health() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start(vec![dir.path().to_path_buf()]);
        assert!(hub.wait_until_watching());
        hub.ingest_for_test(Err(watch_backend::Error::generic("boom")));
        assert_eq!(hub.health(), Health::Degraded(DegradeReason::RuntimeError));
    }

    #[test]
    fn rewatch_failure_degrades_and_recovers_through_rescan() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start(vec![dir.path().to_path_buf()]);
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();

        // A failure to extend the watch to a new subtree must not stay silent: it
        // degrades health and asks the consumer to reconcile, recoverable like any
        // other transient miss once the cursor acknowledges.
        hub.trigger_rewatch_failure_for_test();
        assert_eq!(hub.health(), Health::Degraded(DegradeReason::RewatchFailed));

        let batch = hub.drain(cursor);
        assert!(batch.rescan_required, "the sink is told to reconcile the possibly-blind subtree");
        assert_eq!(hub.health(), Health::Healthy, "recovers once the cursor acknowledges");
    }

    #[test]
    fn access_events_are_ignored_without_degrading() {
        use watch_backend::event::AccessKind;
        let dir = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start(vec![dir.path().to_path_buf()]);
        assert!(hub.wait_until_watching());
        hub.ingest_for_test(change_event(
            EventKind::Access(AccessKind::Read),
            dir.path().join("x.bsl"),
        ));
        assert_eq!(hub.health(), Health::Healthy, "a read is not drift");
    }

    #[test]
    fn config_file_paths_are_accumulated_not_filtered() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let toml = dir.path().join("bsl-analyzer.toml");
        std::fs::write(&toml, "[source]\nroot = \".\"\n").unwrap();

        let hub = WorkspaceChangeHub::start(vec![dir.path().to_path_buf()]);
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();
        hub.ingest_for_test(change_event(EventKind::Modify(ModifyKind::Any), toml.clone()));

        let batch = hub.drain(cursor);
        assert!(
            batch.entries.iter().any(|e| e.raw == toml),
            "the hub accepts any path; kind-filtering is the consumer's job",
        );
    }

    fn polling_hub(root: &Path, verify_bytes: u64) -> (WorkspaceChangeHub, SinkCursor) {
        let (hub, hold) = WorkspaceChangeHub::start_polling(
            vec![WatchTarget::recursive(root.to_path_buf())],
            PollConfig { period: Duration::from_secs(3600), verify_bytes },
        );
        let cursor = hub.subscribe();
        hold.release();
        assert_eq!(hub.watch_readiness(STATE_CEILING), WatchReadiness::Failed);
        assert!(eventually(|| hub.is_polling() && hub.drain_peek(cursor)));
        (hub, cursor)
    }

    /// The bound a status answer publishes covers the pass in flight AND the one after it.
    ///
    /// Verification reads a budget per tick and resumes a file where it stopped, keeping what
    /// it already read while the file's stamp is unchanged and comparing the digest only once
    /// the file has been read through. An edit landing behind the offset the current pass has
    /// already passed is therefore not in that pass at all: it is found by the next full read.
    /// One pass over every polled byte is the arithmetic of the work, not a bound on when the
    /// edit is seen, and it was published as the second.
    #[test]
    fn the_published_poll_bound_covers_the_pass_in_flight_and_the_one_after_it() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("A.bsl"), vec![b'a'; 4096]).unwrap();

        for (budget, passes) in [(4096u64, 1u64), (2048, 2), (1024, 4)] {
            let (hub, _cursor) = polling_hub(root, budget);
            let (_, cycle) = hub.poll_report().expect("a polling hub reports its bound");
            assert_eq!(
                cycle,
                Duration::from_secs(3600) * u32::try_from(2 * passes + 3).unwrap(),
                "the bound for a {budget}-byte budget is not the conservative one",
            );
            hub.shutdown();
        }
    }

    /// A hub whose watch never came up tells every cursor to reconcile exactly once — the
    /// facts before its first picture are lost — and from then on delivers changes as poll
    /// records, with no further reconcile however many polls run.
    #[test]
    fn a_hub_without_a_watch_polls_after_one_reconcile() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Before.bsl"), "Процедура П() КонецПроцедуры\n").unwrap();
        let (hub, cursor) = polling_hub(root, VERIFY_BYTES);

        let first = hub.drain(cursor);
        assert!(first.rescan_required, "the facts before the picture are lost: one reconcile");
        for _ in 0..3 {
            assert!(hub.poll_now());
            let batch = hub.drain(first.cursor);
            assert!(!batch.rescan_required, "a poll cost another reconcile");
            assert!(batch.entries.is_empty(), "a quiet poll reported {:?}", batch.entries);
        }
        assert_eq!(hub.rescan_request_count(), 1);

        std::fs::write(root.join("After.bsl"), "Процедура Н() КонецПроцедуры\n").unwrap();
        std::fs::remove_file(root.join("Before.bsl")).unwrap();
        assert!(hub.poll_now());
        let batch = hub.drain(first.cursor);
        assert!(!batch.rescan_required);
        let kinds: Vec<(String, ChangeKind)> = batch
            .entries
            .iter()
            .map(|e| (e.raw.file_name().unwrap().to_string_lossy().into_owned(), e.kind))
            .collect();
        assert!(kinds.contains(&("After.bsl".to_owned(), ChangeKind::MaybeChanged)), "{kinds:?}");
        assert!(kinds.contains(&("Before.bsl".to_owned(), ChangeKind::MaybeRemoved)), "{kinds:?}");
        assert_eq!(
            hub.health_for(Some(first.cursor)),
            Health::Degraded(DegradeReason::WatcherSetup)
        );
        hub.shutdown();
    }

    /// Re-declaring the set the hub already stands on costs nothing at all: no message, no
    /// re-mapping, no reconcile. The loop this prevents is the graph's: a reconcile makes it
    /// rebuild, and every rebuild declares its scan roots again.
    #[test]
    fn a_repeated_declaration_costs_the_fallback_poll_nothing() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Модуль.bsl"), "Процедура П() КонецПроцедуры\n").unwrap();
        let (hub, cursor) = polling_hub(root, VERIFY_BYTES);
        let first = hub.drain(cursor);
        assert!(first.rescan_required, "entering the poll is owed exactly one reconcile");
        let targets = vec![WatchTarget::recursive(root.to_path_buf())];
        let polls = hub.poll_count();

        for _ in 0..3 {
            assert!(!hub.ensure_roots(&targets), "a polled hub covers nothing by watching");
            assert!(hub.poll_now());
            let batch = hub.drain(first.cursor);
            assert!(!batch.rescan_required, "a repeated declaration cost a reconcile");
            assert!(batch.entries.is_empty(), "a quiet poll reported {:?}", batch.entries);
        }
        assert_eq!(hub.rescan_request_count(), 1, "the declaration was answered by re-mapping");
        assert_eq!(hub.poll_count(), polls + 3, "each tick is one poll, and no re-map besides");
        hub.shutdown();
    }

    /// The same rule with a root the backend refuses: the gap is the hub's to repair, so
    /// re-declaring it neither re-arms nor reconciles. Without this a workspace with one
    /// unwatchable root rebuilds its graph for ever.
    #[cfg(unix)]
    #[test]
    fn a_repeated_declaration_costs_a_blind_root_nothing() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let watched = dir.path().join("наблюдаемый");
        let blind = dir.path().join("слепой");
        std::fs::create_dir_all(&watched).unwrap();
        std::fs::create_dir_all(&blind).unwrap();
        let refusals = RefusedWatches::refusing(vec![blind.clone()]);
        let targets =
            vec![WatchTarget::recursive(watched.clone()), WatchTarget::recursive(blind.clone())];
        let hub = WorkspaceChangeHub::start_targets_refusing(
            targets.clone(),
            Duration::from_secs(3600),
            &refusals,
        );
        assert!(hub.wait_until_watching());
        assert!(eventually(|| hub.is_partially_blind()));
        hub.wait_until_blindness_announced();
        let cursor = hub.subscribe();
        // A cursor taken while a root is blind is handed that blindness at once; the question
        // here is what the REPEATS cost, so it is cleared first.
        let announced = hub.drain(cursor);
        hub.acknowledge(&announced);
        let rescans = hub.rescan_request_count();
        let rearms = hub.self_rearm_count();

        for _ in 0..3 {
            assert!(!hub.ensure_roots(&targets), "a blind root is not covered");
        }

        assert_eq!(hub.rescan_request_count(), rescans, "a repeat owed a consumer a reconcile");
        assert_eq!(hub.self_rearm_count(), rearms, "a repeat re-armed the watch");
        assert!(!hub.drain(announced.cursor).rescan_required);
        hub.shutdown();
    }

    /// A declared root that does not exist is reported ONCE, when the declaration changes —
    /// and never again while it stands. Reporting it per declaration is what used to turn
    /// every rebuild into a reconcile.
    #[test]
    fn a_declaration_naming_a_missing_root_is_reported_once() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let elsewhere = stdx::test_temp::tempdir().unwrap();
        let missing = elsewhere.path().join("нет-такого-каталога");
        let hub = WorkspaceChangeHub::start(vec![root.clone()]);
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();
        let targets =
            vec![WatchTarget::recursive(root.clone()), WatchTarget::recursive(missing.clone())];

        assert!(!hub.ensure_roots(&targets), "a root that does not exist is not covered");
        let announced = hub.drain(cursor);
        assert!(announced.rescan_required, "the narrowed coverage has to be announced once");
        let rescans = hub.rescan_request_count();

        for _ in 0..3 {
            assert!(!hub.ensure_roots(&targets));
        }
        assert_eq!(hub.rescan_request_count(), rescans, "the repeat was announced again");
        assert!(!hub.drain(announced.cursor).rescan_required);
        hub.shutdown();
    }

    /// Two owners — the graph and the diagnostics resident — declare the same scan roots
    /// after their own rebuilds. The second declaration is a repeat like any other.
    #[test]
    fn two_owners_declaring_one_set_declare_it_once() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let hub = WorkspaceChangeHub::start(vec![root.clone()]);
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();
        // Outside the first root on purpose: a directory nested under a recursive watch is
        // already covered, and declaring it moves nothing.
        let extension = stdx::test_temp::tempdir().unwrap();
        let extension = extension.path().to_path_buf();
        let targets =
            vec![WatchTarget::recursive(root.clone()), WatchTarget::recursive(extension.clone())];

        assert!(hub.ensure_roots(&targets), "the first declaration arms the new root");
        let first = hub.drain(cursor);
        assert!(first.rescan_required, "a widened watch owes one reconcile");
        let rescans = hub.rescan_request_count();
        let rearms = hub.self_rearm_count();

        assert!(hub.ensure_roots(&targets), "the second owner declares the same set");
        assert_eq!(hub.rescan_request_count(), rescans, "the second owner cost a reconcile");
        assert_eq!(hub.self_rearm_count(), rearms, "the second owner cost a re-arm");
        assert!(!hub.drain(first.cursor).rescan_required);
        hub.shutdown();
    }

    /// A blind root whose poll thread never started is not "fresh": the hub promised an
    /// observation it has not made, and after two periods that promise reads as overdue.
    #[cfg(unix)]
    #[test]
    fn a_blind_root_whose_poll_cannot_start_reads_overdue() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let watched = dir.path().join("наблюдаемый");
        let blind = dir.path().join("слепой");
        std::fs::create_dir_all(&watched).unwrap();
        std::fs::create_dir_all(&blind).unwrap();
        let refusals = RefusedWatches::refusing(vec![blind.clone()]);
        let hub = WorkspaceChangeHub::start_targets_refusing_unpollable(
            vec![WatchTarget::recursive(watched), WatchTarget::recursive(blind)],
            Duration::from_secs(3600),
            &refusals,
            PollConfig { period: Duration::from_millis(20), verify_bytes: VERIFY_BYTES },
        );
        assert!(hub.wait_until_watching());
        assert!(eventually(|| hub.is_partially_blind()));
        assert!(
            eventually(|| hub.poll_overdue()),
            "a poll that never ran must not read as an up-to-date observation"
        );
        hub.shutdown();
    }

    /// The barrier answers about coverage, and during the hub's own arming there is nothing
    /// to answer with yet: the accepted declaration is recorded before the thread arms a
    /// single root. A caller asking then — the first rebuild after the boot, every time —
    /// would be told its roots are not covered while they are being covered, and log an
    /// alarm about a watch that works.
    #[test]
    fn the_first_declaration_waits_for_the_watch_it_asks_about() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start(vec![dir.path().to_path_buf()]);

        // Asked immediately, without waiting for the watch: the answer must still be about
        // what the hub ends up holding.
        assert!(
            hub.ensure_roots(&[WatchTarget::recursive(dir.path().to_path_buf())]),
            "the hub answered 'not covered' about roots it was arming"
        );
        assert!(hub.wait_until_watching(), "control: it did arm them");
        hub.shutdown();
    }

    /// A declaration is a SET. Two owners derive theirs from the same project and may list
    /// the roots in different orders, and an order-sensitive comparison reads that as a new
    /// declaration: a message and an acknowledgement every time either of them rebuilds. The
    /// coverage checks behind it do hold — nothing is re-armed and nobody is asked to
    /// reconcile, which is what this measures — so the cost is the round trip, paid for ever.
    #[test]
    fn a_declaration_in_another_order_is_the_same_declaration() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let first = dir.path().join("первый");
        let second = dir.path().join("второй");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let hub = WorkspaceChangeHub::start(vec![first.clone(), second.clone()]);
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();
        let reconciles_before = hub.rescan_request_count();

        assert!(hub.ensure_roots(&[
            WatchTarget::recursive(second.clone()),
            WatchTarget::recursive(first.clone()),
        ]));

        assert_eq!(
            hub.rescan_request_count(),
            reconciles_before,
            "the same set in another order asked every consumer to reconcile"
        );
        assert!(!hub.drain(cursor).rescan_required, "and told this consumer to rescan");
        hub.shutdown();
    }

    /// The daemon's shutdown stops the fallback poll, not just the waiting on it: a hub that
    /// kept walking the workspace after its daemon stopped would read every file in it on a
    /// schedule nobody owns any more.
    #[test]
    fn shutdown_stops_the_fallback_poll() {
        let dir = stdx::test_temp::tempdir().unwrap();
        std::fs::write(dir.path().join("Модуль.bsl"), "Процедура П() КонецПроцедуры\n").unwrap();
        let (hub, hold) = WorkspaceChangeHub::start_polling(
            vec![WatchTarget::recursive(dir.path().to_path_buf())],
            PollConfig { period: Duration::from_millis(20), verify_bytes: VERIFY_BYTES },
        );
        hold.release();
        assert_eq!(hub.watch_readiness(STATE_CEILING), WatchReadiness::Failed);
        assert!(eventually(|| hub.poll_count() >= 2));
        assert!(!thread_has_left(&hub), "control: a running hub's thread reads as still there");

        hub.shutdown();
        // The poll runs on the hub's thread: once that thread has left, nothing is left to poll.
        assert!(eventually(|| thread_has_left(&hub)), "the poll outlived the daemon that owned it");
        let stopped = hub.poll_count();
        if cfg!(timing_contract) {
            std::thread::sleep(Duration::from_millis(120));
        }
        assert_eq!(hub.poll_count(), stopped, "the poll outlived the daemon that owned it");
    }

    /// An edit that keeps a file's size and mtime is invisible to a stat. The poll's own
    /// content check finds it within one pass over the budget, and reports it once.
    #[test]
    fn a_same_stat_edit_is_found_by_the_content_check_once() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let file = root.join("Same.bsl");
        std::fs::write(&file, "Процедура А() КонецПроцедуры\n").unwrap();
        let meta = std::fs::metadata(&file).unwrap();
        let mtime = meta.modified().unwrap();
        // A budget of exactly the file: one poll reads it whole.
        let (hub, cursor) = polling_hub(root, meta.len());
        let cursor = hub.drain(cursor).cursor;

        std::fs::write(&file, "Процедура Б() КонецПроцедуры\n").unwrap();
        std::fs::File::options().write(true).open(&file).unwrap().set_modified(mtime).unwrap();
        assert!(hub.poll_now());
        let batch = hub.drain(cursor);
        assert_eq!(batch.entries.len(), 1, "the content change went unnoticed");
        assert_eq!(batch.entries[0].kind, ChangeKind::MaybeChanged);

        assert!(hub.poll_now());
        assert!(hub.drain(batch.cursor).entries.is_empty(), "the same change was reported again");
        hub.shutdown();
    }

    /// The content check reads no more than its budget in a tick, a file larger than the
    /// budget included: such a file is read across several ticks, and its change is still found.
    #[test]
    fn the_content_check_keeps_its_budget_for_a_large_file() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let big = root.join("Big.bsl");
        std::fs::write(&big, vec![b'a'; 10 * 1024]).unwrap();
        let targets = [WatchTarget::recursive(root.to_path_buf())];
        let scope = Scope::from_targets(&ResolvedTargets::here(targets.to_vec()), &[]);
        let budget = 1024;
        let mut poller = Poller::default();
        poller.poll(&targets, &scope, budget, true);
        let mut reads = vec![poller.last_read];
        for _ in 0..12 {
            poller.poll(&targets, &scope, budget, false);
            reads.push(poller.last_read);
        }
        assert!(reads.iter().all(|read| *read <= budget), "a tick read past its budget: {reads:?}");
        let mtime = std::fs::metadata(&big).unwrap().modified().unwrap();
        std::fs::write(&big, vec![b'b'; 10 * 1024]).unwrap();
        std::fs::File::options().write(true).open(&big).unwrap().set_modified(mtime).unwrap();
        let found = (0..24).any(|_| !poller.poll(&targets, &scope, budget, false).is_empty());
        assert!(found, "a same-stat change of a file larger than the budget went unnoticed");
    }

    /// The same budget contract with a SECOND file beside the large one — the case a single
    /// file cannot show. A partial read is kept across ticks only if the next tick comes back
    /// to the same key, so this asserts the cursor does not move past the file it suspended.
    #[test]
    fn a_large_file_resumes_across_ticks_with_other_files_beside_it() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("A.bsl"), "Процедура А() КонецПроцедуры\n").unwrap();
        let big = root.join("Big.bsl");
        std::fs::write(&big, vec![b'a'; 10 * 1024]).unwrap();
        let targets = [WatchTarget::recursive(root.to_path_buf())];
        let scope = Scope::from_targets(&ResolvedTargets::here(targets.to_vec()), &[]);
        let budget = 1024;
        let mut poller = Poller::default();
        poller.poll(&targets, &scope, budget, true);
        for _ in 0..24 {
            poller.poll(&targets, &scope, budget, false);
        }
        let mtime = std::fs::metadata(&big).unwrap().modified().unwrap();
        std::fs::write(&big, vec![b'b'; 10 * 1024]).unwrap();
        std::fs::File::options().write(true).open(&big).unwrap().set_modified(mtime).unwrap();
        let found = (0..48).any(|_| {
            poller
                .poll(&targets, &scope, budget, false)
                .iter()
                .any(|(key, _, _)| key.file_name().unwrap() == "Big.bsl")
        });
        assert!(
            found,
            "a same-stat edit in the tail of a file larger than the budget was never seen, so \
             the partial read never survived a tick",
        );
    }

    /// A same-stat edit made before the content check first read the file is still found: a
    /// file first read after the picture may have changed since the reconcile that picture
    /// stood for, so its first reading is reported — once.
    #[test]
    fn a_same_stat_edit_before_the_first_read_is_found() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("A.bsl"), "Процедура А() КонецПроцедуры\n").unwrap();
        let b = root.join("B.bsl");
        std::fs::write(&b, "Процедура Б() КонецПроцедуры\n").unwrap();
        let meta = std::fs::metadata(&b).unwrap();
        let mtime = meta.modified().unwrap();
        // A budget of one file (A and B are the same length): the picture reads A only.
        let (hub, cursor) = polling_hub(root, meta.len());
        let mut cursor = hub.drain(cursor).cursor;
        std::fs::write(&b, "Процедура В() КонецПроцедуры\n").unwrap();
        std::fs::File::options().write(true).open(&b).unwrap().set_modified(mtime).unwrap();
        let mut reported = 0;
        for _ in 0..4 {
            assert!(hub.poll_now());
            let batch = hub.drain(cursor);
            reported += batch.entries.iter().filter(|e| e.raw.file_name() == b.file_name()).count();
            cursor = batch.cursor;
        }
        assert_eq!(reported, 1, "the edit before B's first reading was reported {reported} times");
        hub.shutdown();
    }

    /// A walk that cannot read a directory for the moment does not report the files it did
    /// not see as removed: a live file tombstoned by a failed stat costs every consumer the
    /// index state it had for it.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_directory_is_not_a_removal() {
        use std::os::unix::fs::PermissionsExt;
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let sub = root.join("Модуль");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("Module.bsl"), "Процедура П() КонецПроцедуры\n").unwrap();
        let (hub, cursor) = polling_hub(root, VERIFY_BYTES);
        let cursor = hub.drain(cursor).cursor;
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o000)).unwrap();
        let polled = hub.poll_now();
        let batch = hub.drain(cursor);
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(polled);
        let removed: Vec<_> =
            batch.entries.iter().filter(|e| e.kind == ChangeKind::MaybeRemoved).collect();
        assert!(removed.is_empty(), "an unreadable directory tombstoned {removed:?}");
        hub.shutdown();
    }

    /// A root nobody watches while the rest is watched is polled: its changes reach every
    /// cursor as records, after the one reconcile its blindness cost, and no poll costs
    /// another.
    #[cfg(unix)]
    #[test]
    fn a_blind_root_is_polled_while_the_rest_is_watched() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (a, b) = (root.join("a"), root.join("b"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        std::fs::write(b.join("Old.bsl"), "Процедура С() КонецПроцедуры\n").unwrap();
        let refusals = RefusedWatches::refusing(vec![b.clone()]);
        let hub = WorkspaceChangeHub::start_targets_refusing_polled(
            vec![WatchTarget::recursive(a.clone()), WatchTarget::recursive(b.clone())],
            Duration::from_secs(3600),
            &refusals,
            PollConfig { period: Duration::from_millis(50), verify_bytes: VERIFY_BYTES },
        );
        assert!(hub.wait_until_watching());
        hub.wait_until_blindness_announced();
        let cursor = hub.subscribe();
        let first = hub.drain(cursor);
        assert!(first.rescan_required, "a blind root is announced by one reconcile");
        let rescans = hub.rescan_request_count();

        std::fs::write(b.join("New.bsl"), "Процедура Н() КонецПроцедуры\n").unwrap();
        let mut cursor = first.cursor;
        let delivered = eventually(|| {
            let batch = hub.drain(cursor);
            cursor = batch.cursor;
            assert!(!batch.rescan_required, "a poll cost another reconcile");
            batch.entries.iter().any(|entry| entry.raw.ends_with("New.bsl"))
        });
        assert!(delivered, "a change under the blind root never reached the cursor");
        // A reconcile no poll should raise is an absence. Only the timing profile waits a
        // window out for it; the reading itself holds at any moment.
        if cfg!(timing_contract) {
            std::thread::sleep(Duration::from_millis(200));
        }
        assert_eq!(hub.rescan_request_count(), rescans, "polls raised reconciles of their own");
        hub.shutdown();
    }

    /// The guard on a lost record's unwatch spares only records that are STAYING. A record
    /// beneath it that this very pass unwatched as obsolete has no registration left to
    /// protect, and sparing the unwatch for its sake would leave the lost root's
    /// registration with no record able to name it (github#185).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_record_unwatched_by_the_same_pass_does_not_spare_a_lost_root() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (kept, obsolete) = (root.join("a"), root.join("a").join("b"));
        std::fs::create_dir_all(&obsolete).unwrap();
        let refusals = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let disarms: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
        let (refuse, unwatches, key) = (Arc::clone(&refusals), Arc::clone(&disarms), kept.clone());
        let seams = Arc::new(WatchSeams {
            refuses: Box::new(move |path: &Path| {
                refuse.load(std::sync::atomic::Ordering::SeqCst) && path == key.as_path()
            }),
            disarmed: Box::new(move |path: &Path| {
                unwatches.lock().unwrap_or_else(PoisonError::into_inner).push(path.to_path_buf());
            }),
        });
        // Flat, so the root beneath it stands as a record of its own instead of being absorbed.
        let flat = WatchTarget { path: kept.clone(), recursive: false };
        let hub = WorkspaceChangeHub::start_seamed(
            vec![flat.clone(), WatchTarget::recursive(obsolete.clone())],
            DEFAULT_CAPACITY,
            Duration::from_secs(3600),
            false,
            None,
            Some(seams),
            Vec::new(),
            PollConfig::PRODUCTION,
            BlindPollSeam::default(),
        );
        assert!(hub.wait_until_watching());

        refusals.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(!hub.rearm(vec![flat], Duration::from_secs(10)), "a lost root must deny coverage");

        let asked = disarms.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(asked.contains(&obsolete), "the obsolete root is unwatched first: {asked:?}");
        assert!(
            asked.contains(&kept),
            "the lost root's registration was spared for a record already gone: {asked:?}",
        );
        hub.shutdown();
    }

    /// A record beneath a lost root spares its unwatch only if it is still standing when the
    /// pass ENDS: one the same pass loses a moment later held nothing to spare, and the root's
    /// registration would be left with no record able to name it, through every later
    /// declaration (github#185).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_record_lost_later_in_the_same_pass_does_not_spare_a_lost_root() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (parent, child, other) = (root.join("a"), root.join("a").join("b"), root.join("c"));
        std::fs::create_dir_all(&child).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let refusals = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let disarms: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
        let (refuse, unwatches, keys) =
            (Arc::clone(&refusals), Arc::clone(&disarms), [parent.clone(), child.clone()]);
        let seams = Arc::new(WatchSeams {
            refuses: Box::new(move |path: &Path| {
                refuse.load(std::sync::atomic::Ordering::SeqCst) && keys.iter().any(|k| k == path)
            }),
            disarmed: Box::new(move |path: &Path| {
                unwatches.lock().unwrap_or_else(PoisonError::into_inner).push(path.to_path_buf());
            }),
        });
        // Flat, so the root beneath it stands as a record of its own instead of being absorbed.
        let flat = WatchTarget { path: parent.clone(), recursive: false };
        let hub = WorkspaceChangeHub::start_seamed(
            vec![flat.clone(), WatchTarget::recursive(child.clone())],
            DEFAULT_CAPACITY,
            Duration::from_secs(3600),
            false,
            None,
            Some(seams),
            Vec::new(),
            PollConfig::PRODUCTION,
            BlindPollSeam::default(),
        );
        assert!(hub.wait_until_watching());

        refusals.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(!hub.rearm(
            vec![flat, WatchTarget::recursive(child.clone()), WatchTarget::recursive(other)],
            Duration::from_secs(10),
        ));

        let asked = disarms.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(
            asked.contains(&parent),
            "the lost root was spared for a record the same pass lost: {asked:?}",
        );
        hub.shutdown();
    }

    /// A kept target whose defensive re-arm fails is dropped from the records — and the
    /// registration has to go with the record: a refused arm is not an unwatched one, and a
    /// registration left behind a dropped record outlives every name that could ever take
    /// it away, feeding events from a root the declaration no longer holds (github#185).
    /// The seam is told about every end of a watch, so the unwatch itself is the gate.
    ///
    /// Not on macOS: there the defensive pass skips a kept target
    /// ([`a_kept_target_must_be_re_armed`] is false), so the drop this test provokes cannot
    /// happen and the stand would stay covered. The scenario is real only where the
    /// backend wants the kept target placed again.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_kept_target_lost_on_re_arm_is_also_unwatched() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (a, b, c) = (root.join("a"), root.join("b"), root.join("c"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        std::fs::create_dir(&c).unwrap();
        // Both ends of every watch in one seam, because a test that sees only the arms
        // cannot tell a registration that was dropped from one that was never placed. Built
        // by hand rather than through `RefusedWatches`, whose bookkeeping is unix-only —
        // the invariant this pins is the hub's own, and it holds wherever a watch can be
        // refused.
        let refusals = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let disarms: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
        let (refuse_b, unwatches, key) = (Arc::clone(&refusals), Arc::clone(&disarms), b.clone());
        let seams = Arc::new(WatchSeams {
            refuses: Box::new(move |path: &Path| {
                refuse_b.load(std::sync::atomic::Ordering::SeqCst) && path == key.as_path()
            }),
            disarmed: Box::new(move |path: &Path| {
                unwatches.lock().unwrap_or_else(PoisonError::into_inner).push(path.to_path_buf());
            }),
        });
        let hub = WorkspaceChangeHub::start_seamed(
            vec![WatchTarget::recursive(a.clone()), WatchTarget::recursive(b.clone())],
            DEFAULT_CAPACITY,
            Duration::from_secs(3600),
            false,
            None,
            Some(seams),
            Vec::new(),
            PollConfig::PRODUCTION,
            BlindPollSeam::default(),
        );
        assert!(hub.wait_until_watching());
        assert!(
            !disarms.lock().unwrap_or_else(PoisonError::into_inner).contains(&b),
            "the stand starts with `b` watched, not unwatched",
        );

        // `b` becomes unwatchable while it is still declared: the defensive pass of the next
        // re-arm fails on it and drops its record.
        refusals.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(
            !hub.rearm(
                vec![
                    WatchTarget::recursive(a.clone()),
                    WatchTarget::recursive(b.clone()),
                    WatchTarget::recursive(c.clone()),
                ],
                Duration::from_secs(10),
            ),
            "a dropped target must deny coverage",
        );

        let asked = disarms.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(
            asked.contains(&b),
            "the registration outlived the record that named it: {asked:?}",
        );
        hub.shutdown();
    }

    /// The sender's "unchanged" is read on ITS thread, and the stand can move before the
    /// thread hears it: a declaration of an older composition can apply between the read and
    /// the send. The newer composition's word then has to be weighed against what stands
    /// when it ARRIVES — read as a bare age, it would raise the mark over a stand it never
    /// agreed with, keep the hub on the older roots, and refuse the very roots it had
    /// confirmed when a build in between declares them again (github#184).
    #[test]
    fn an_unchanged_declaration_overtaken_before_it_arrives_still_applies() {
        let first = stdx::test_temp::tempdir().unwrap();
        let second = stdx::test_temp::tempdir().unwrap();
        let a = first.path().canonicalize().unwrap();
        let c = second.path().canonicalize().unwrap();
        let hub = WorkspaceChangeHub::start_targets(vec![WatchTarget::recursive(a.clone())]);
        assert!(hub.wait_until_watching());
        let only = |path: &PathBuf| vec![WatchTarget::recursive(path.clone())];
        assert!(hub.rearm_with_epoch(only(&a), 5, Duration::from_secs(10)));

        // Composition 9 read `a` as standing; composition 7 moves the hub to `c` before 9's
        // word is sent.
        assert!(hub.rearm_with_epoch(only(&c), 7, Duration::from_secs(10)));
        hub.remark(only(&a), 9);
        // Acknowledged in order behind the remark, so the thread has heard it by now.
        let _ = hub.rearm_with_epoch(only(&a), 8, Duration::from_secs(10));

        assert!(
            same_declaration(
                &hub.inner.accepted_declaration(),
                ResolvedTargets::here(only(&a)).as_slice(),
            ),
            "the newest composition's roots must stand, not the older one's: {:?}",
            hub.inner.accepted_declaration(),
        );
        hub.shutdown();
    }

    /// A declaration that speaks for an older composition must not roll the hub back onto
    /// the roots a newer one already applied: a slow build passes its caller-side freshness
    /// check while its topology is still live, is overtaken between that check and the
    /// declaration, and arrives after the newer one. The epoch is the age of the composition,
    /// so the thread can order the two however they arrive (github#184).
    #[test]
    fn a_declaration_older_than_the_applied_one_is_ignored() {
        let first = stdx::test_temp::tempdir().unwrap();
        let second = stdx::test_temp::tempdir().unwrap();
        let a = first.path().canonicalize().unwrap();
        let b = second.path().canonicalize().unwrap();
        let hub = WorkspaceChangeHub::start_targets(vec![WatchTarget::recursive(a.clone())]);
        assert!(hub.wait_until_watching());

        // The newer composition declares both roots, at its own age.
        let both = vec![WatchTarget::recursive(a.clone()), WatchTarget::recursive(b.clone())];
        assert!(hub.rearm_with_epoch(both.clone(), 10, Duration::from_secs(10)));
        let standing = |targets: &[WatchTarget]| {
            same_declaration(
                &hub.inner.accepted_declaration(),
                ResolvedTargets::here(targets.to_vec()).as_slice(),
            )
        };
        assert!(standing(&both), "the newer declaration is the one in force");

        // An older composition declares only `a`. Applied, it would drop `b`'s watch — the
        // hub has to refuse it on its own, because the caller-side check cannot cover the
        // window: it read the live topology before the newer build moved it.
        assert!(
            !hub.rearm_with_epoch(
                vec![WatchTarget::recursive(a.clone())],
                9,
                Duration::from_secs(10),
            ),
            "a superseded declaration is not applied, and not answered as covered",
        );
        assert!(
            standing(&both),
            "the older declaration rolled the hub back: {:?}",
            hub.inner.accepted_declaration(),
        );

        // The ordering is not a freeze: the same age still applies, so a rescope and its
        // re-arm, which travel under one epoch, both take.
        assert!(hub.rearm_with_epoch(
            vec![WatchTarget::recursive(a.clone())],
            10,
            Duration::from_secs(10),
        ));
        assert!(standing(&[WatchTarget::recursive(a.clone())]), "an equal age is not superseded",);
        hub.shutdown();
    }

    /// An unchanged declaration moves no coverage, but its age still has to reach the hub: a
    /// newer composition that AGREES with what the hub holds must raise the mark, or a still
    /// older, DIFFERENT declaration would apply after it — the flip-flop the epoch exists to
    /// refuse, in the one case where nothing but the age travels (github#184).
    #[test]
    fn an_unchanged_declaration_still_advances_the_mark() {
        let first = stdx::test_temp::tempdir().unwrap();
        let second = stdx::test_temp::tempdir().unwrap();
        let a = first.path().canonicalize().unwrap();
        let b = second.path().canonicalize().unwrap();
        let hub = WorkspaceChangeHub::start_targets(vec![WatchTarget::recursive(a.clone())]);
        assert!(hub.wait_until_watching());

        // A declaration at age 5, then a silent repeat of the same set at age 9.
        assert!(hub.rearm_with_epoch(
            vec![WatchTarget::recursive(a.clone())],
            5,
            Duration::from_secs(10),
        ));
        assert!(hub.ensure_roots_with_epoch(&[WatchTarget::recursive(a.clone())], 9));

        // A different composition, older than the silent repeat, must not apply…
        assert!(
            !hub.rearm_with_epoch(
                vec![WatchTarget::recursive(b.clone())],
                7,
                Duration::from_secs(10),
            ),
            "an age under the silent repeat's is superseded by it",
        );
        assert!(same_declaration(
            &hub.inner.accepted_declaration(),
            ResolvedTargets::here(vec![WatchTarget::recursive(a.clone())]).as_slice(),
        ));

        // …while one above it still does.
        assert!(hub.rearm_with_epoch(
            vec![WatchTarget::recursive(b.clone())],
            11,
            Duration::from_secs(10),
        ));
        assert!(same_declaration(
            &hub.inner.accepted_declaration(),
            ResolvedTargets::here(vec![WatchTarget::recursive(b.clone())]).as_slice(),
        ));
        hub.shutdown();
    }

    /// The content check reads whole files, and the poller it reads them into is what the hub
    /// thread needs to declare a root blind. Enforced structurally because the failure is a
    /// wait, not a wrong answer: one hold of the poller may cover a slice of the budget, never
    /// the budget itself.
    #[test]
    fn the_blind_poll_never_reads_a_whole_budget_under_the_poller_lock() {
        fn whole_budget_line(source: &str) -> Option<String> {
            let production = crate::inventory::production_source(source);
            let at = production.find("fn poll_until_stopped(").expect("the blind poll loop");
            let body = &production[at..];
            let end = body.find("\n    }\n").expect("the blind poll loop ends");
            let body = &body[..end];
            assert!(
                body.contains("VERIFY_SLICE"),
                "the blind poll spends its budget in slices, and this one does not",
            );
            body.lines()
                .map(str::trim)
                .find(|line| {
                    !line.starts_with("//")
                        && line.contains("poll.verify_bytes")
                        && !line.contains("VERIFY_SLICE")
                        && !line.contains("spent <")
                        && !line.contains("- spent")
                })
                .map(str::to_owned)
        }
        let source = include_str!("change_hub/blind_poll.rs").replace("\r\n", "\n");
        let mutant = source.replacen(
            "state.poller.take(now, VERIFY_SLICE.min(inner.poll.verify_bytes), false)",
            "state.poller.take(now, inner.poll.verify_bytes, false)",
            1,
        );
        assert_ne!(source, mutant, "the injected whole-budget call must replace a real call");
        for newline in ["\n", "\r\n"] {
            assert_eq!(
                whole_budget_line(&source.replace('\n', newline)),
                None,
                "a whole verify budget is handed to one hold of the poller",
            );
            assert!(
                whole_budget_line(&mutant.replace('\n', newline)).is_some(),
                "the gate must reject an injected whole-budget call",
            );
        }
    }

    /// The owner accepted a bounded, ONE-TIME cost at the start of a fallback poll: a file
    /// whose tail the first picture had no budget to hash may be reported once when it is
    /// finally read. What was not accepted is repetition — an untouched file reported again
    /// and again would be an endless reindex — and what must not be weakened to buy that
    /// bound is detection: a same-stat edit before the first hash is still found.
    #[test]
    fn an_untouched_file_is_reported_at_most_once_and_a_same_stat_edit_is_still_found() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("A.bsl"), "Процедура А() КонецПроцедуры\n").unwrap();
        let quiet = root.join("Quiet.bsl");
        std::fs::write(&quiet, vec![b'q'; 4 * 1024]).unwrap();
        let targets = [WatchTarget::recursive(root.to_path_buf())];
        let scope = Scope::from_targets(&ResolvedTargets::here(targets.to_vec()), &[]);
        let budget = 512;
        let mut poller = Poller::default();
        poller.poll(&targets, &scope, budget, true);

        // Nothing is touched. The tail may cost ONE report as it is first read; after that the
        // file is known, and a quiet file must go quiet.
        let mut reports = 0;
        for _ in 0..40 {
            reports += poller
                .poll(&targets, &scope, budget, false)
                .iter()
                .filter(|(key, _, _)| key.file_name().unwrap() == "Quiet.bsl")
                .count();
        }
        assert!(
            reports <= 1,
            "an untouched file was reported {reports} times: the accepted cost is one-time, \
             not a loop",
        );

        // And detection is not what paid for that bound: a same-stat edit is still found.
        let mtime = std::fs::metadata(&quiet).unwrap().modified().unwrap();
        std::fs::write(&quiet, vec![b'z'; 4 * 1024]).unwrap();
        std::fs::File::options().write(true).open(&quiet).unwrap().set_modified(mtime).unwrap();
        let found = (0..40).any(|_| {
            poller
                .poll(&targets, &scope, budget, false)
                .iter()
                .any(|(key, _, _)| key.file_name().unwrap() == "Quiet.bsl")
        });
        assert!(found, "a same-stat edit went unnoticed — detection must not pay for the bound");
    }

    /// A hub whose root `b` (and any other refused root) is blind, and whose blind polls each
    /// wait for a permit. One file of `verify_bytes` is read per poll.
    #[cfg(unix)]
    fn gated_blind_hub(
        declared: Vec<WatchTarget>,
        refused: Vec<PathBuf>,
        verify_bytes: u64,
    ) -> (WorkspaceChangeHub, Arc<PollGate>, Arc<RefusedWatches>) {
        barred_blind_hub(declared, refused, verify_bytes, None)
    }

    /// [`gated_blind_hub`] whose announcement also waits at `announce`, when given.
    #[cfg(unix)]
    fn barred_blind_hub(
        declared: Vec<WatchTarget>,
        refused: Vec<PathBuf>,
        verify_bytes: u64,
        announce: Option<Arc<AnnounceBarrier>>,
    ) -> (WorkspaceChangeHub, Arc<PollGate>, Arc<RefusedWatches>) {
        let gate = Arc::new(PollGate::default());
        let refusals = RefusedWatches::refusing(refused);
        let hub = WorkspaceChangeHub::start_targets_refusing_polled_gated(
            declared,
            Duration::from_secs(3600),
            &refusals,
            PollConfig { period: Duration::from_millis(5), verify_bytes },
            Arc::clone(&gate),
            announce,
        );
        assert!(hub.wait_until_watching());
        gate.wait_arrivals(1);
        (hub, gate, refusals)
    }

    /// Files of the blind roots the poll has not read once yet.
    #[cfg(unix)]
    fn unread_blind_files(hub: &WorkspaceChangeHub) -> usize {
        let state = hub.inner.blind_poll.state.lock().unwrap();
        state.poller.files.keys().filter(|key| state.poller.unpictured.contains(*key)).count()
    }

    /// Let polls run one at a time until `cursor` sees its reconcile, and say how many ran and
    /// how many blind files were still unread at that moment — read while the poll is parked.
    #[cfg(unix)]
    fn polls_until_reconcile(
        hub: &WorkspaceChangeHub,
        gate: &PollGate,
        cursor: SinkCursor,
        bound: usize,
    ) -> (usize, DrainBatch, usize) {
        for polls in 0..=bound {
            let unread = unread_blind_files(hub);
            let batch = hub.materialize(cursor);
            if batch.rescan_required {
                return (polls, batch, unread);
            }
            gate.run_polls(1);
        }
        panic!("the reconcile announcing the blind root never came within {bound} polls");
    }

    #[cfg(unix)]
    fn same_stat_edit(path: &Path, byte: u8) {
        let before = std::fs::metadata(path).unwrap();
        std::fs::write(path, vec![byte; before.len() as usize]).unwrap();
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(before.modified().unwrap())
            .unwrap();
    }

    #[cfg(unix)]
    fn reported_names(batch: &DrainBatch) -> Vec<String> {
        batch
            .entries
            .iter()
            .map(|entry| entry.canonical.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    #[cfg(unix)]
    fn blind_fixture(files: &[(&str, usize)]) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (a, b) = (root.join("a"), root.join("b"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        for (name, len) in files {
            std::fs::write(b.join(name), vec![b'o'; *len]).unwrap();
        }
        (dir, a, b)
    }

    /// The reconcile that announces a blind root is issued only once every file of that root
    /// has been read once: those readings are the baseline its later readings compare with,
    /// and a consumer re-reading the root before the baseline exists could re-read contents the
    /// baseline then silently absorbs.
    #[cfg(unix)]
    #[test]
    fn a_blind_root_is_read_once_before_its_reconcile_is_announced() {
        let (_dir, a, b) = blind_fixture(&[("One.bsl", 64), ("Two.bsl", 64), ("Three.bsl", 64)]);
        let (hub, gate, _refusals) = gated_blind_hub(
            vec![WatchTarget::recursive(a), WatchTarget::recursive(b.clone())],
            vec![b],
            64,
        );
        let cursor = hub.subscribe();
        let (polls, _batch, unread) = polls_until_reconcile(&hub, &gate, cursor, 30);
        hub.shutdown();
        assert_eq!(
            unread, 0,
            "the blind reconcile was visible after {polls} polls with {unread} files never read",
        );
    }

    /// A same-stat edit made AFTER a consumer has finished the blind reconcile is reported, and
    /// a file nobody touched is not.
    #[cfg(unix)]
    #[test]
    fn a_same_stat_edit_after_the_blind_reconcile_is_reported_and_untouched_files_are_not() {
        let (_dir, a, b) = blind_fixture(&[("Edited.bsl", 64), ("Untouched.bsl", 64)]);
        let (hub, gate, _refusals) = gated_blind_hub(
            vec![WatchTarget::recursive(a), WatchTarget::recursive(b.clone())],
            vec![b.clone()],
            64,
        );
        let cursor = hub.subscribe();
        let (_, batch, _) = polls_until_reconcile(&hub, &gate, cursor, 30);
        // The consumer's reconcile, completed: a full re-read and the acknowledgement.
        for name in ["Edited.bsl", "Untouched.bsl"] {
            assert_eq!(std::fs::read(b.join(name)).unwrap().len(), 64);
        }
        hub.acknowledge(&batch);

        same_stat_edit(&b.join("Edited.bsl"), b'e');
        gate.run_polls(4);
        let reported = reported_names(&hub.drain(batch.cursor));
        hub.shutdown();
        assert!(
            !reported.iter().any(|name| name == "Untouched.bsl"),
            "an untouched file was reported after the blind reconcile: {reported:?}",
        );
        assert!(
            reported.iter().any(|name| name == "Edited.bsl"),
            "a same-stat edit made after the blind reconcile was never reported: {reported:?}",
        );
    }

    /// The window between the baseline being ready and the consumer taking the reconcile: an
    /// edit there is reported by the poll's own comparison, whenever the consumer reads.
    #[cfg(unix)]
    #[test]
    fn a_same_stat_edit_before_the_blind_reconcile_is_taken_is_reported() {
        let (_dir, a, b) = blind_fixture(&[("Edited.bsl", 64), ("Untouched.bsl", 64)]);
        let (hub, gate, _refusals) = gated_blind_hub(
            vec![WatchTarget::recursive(a), WatchTarget::recursive(b.clone())],
            vec![b.clone()],
            64,
        );
        let cursor = hub.subscribe();
        let (_, _visible, _) = polls_until_reconcile(&hub, &gate, cursor, 30);
        same_stat_edit(&b.join("Edited.bsl"), b'e');
        let batch = hub.materialize(cursor);
        hub.acknowledge(&batch);
        gate.run_polls(4);
        let reported = reported_names(&hub.drain(batch.cursor));
        hub.shutdown();
        assert!(
            reported.iter().any(|name| name == "Edited.bsl"),
            "an edit between the baseline and the consumer's reconcile was never reported: {reported:?}",
        );
    }

    /// A root that turns blind while another is still being read once: the reconcile waits for
    /// both, and nothing announces the first one's readiness over the second one's files.
    #[cfg(unix)]
    #[test]
    fn a_root_turning_blind_during_the_first_reading_waits_for_it_too() {
        let (_dir, a, b) = blind_fixture(&[("B1.bsl", 64), ("B2.bsl", 64), ("B3.bsl", 64)]);
        let c = a.parent().unwrap().join("c");
        std::fs::create_dir(&c).unwrap();
        for name in ["C1.bsl", "C2.bsl"] {
            std::fs::write(c.join(name), vec![b'c'; 64]).unwrap();
        }
        let (hub, gate, _refusals) = gated_blind_hub(
            vec![WatchTarget::recursive(a.clone()), WatchTarget::recursive(b.clone())],
            vec![b.clone(), c.clone()],
            64,
        );
        let cursor = hub.subscribe();
        if !hub.materialize(cursor).rescan_required {
            gate.run_polls(1);
        }
        // Acknowledged as not wholly armed — `c` is refused on purpose — so the answer is not
        // the premise; the premise is `c` in the blind poll's set.
        let _ = hub.rearm(
            vec![
                WatchTarget::recursive(a),
                WatchTarget::recursive(b),
                WatchTarget::recursive(c.clone()),
            ],
            Duration::from_secs(10),
        );
        let joined = || {
            let state = hub.inner.blind_poll.state.lock().unwrap();
            state.poller.files.keys().filter(|key| key.starts_with(&c)).count()
        };
        assert!(eventually(|| joined() == 2), "the stand needs the second root in the blind set");
        // The declaration move has a reconcile of its own, and a consumer may take it at once.
        // What must follow the first reading of every blind file is a reconcile issued after it.
        let mut cursor = cursor;
        let mut polls = 0;
        while unread_blind_files(&hub) > 0 && polls < 40 {
            let batch = hub.materialize(cursor);
            hub.acknowledge(&batch);
            cursor = batch.cursor;
            gate.run_polls(1);
            polls += 1;
        }
        assert_eq!(
            unread_blind_files(&hub),
            0,
            "the first reading did not finish within {polls} polls"
        );
        let after = hub.materialize(cursor);
        hub.shutdown();
        assert!(
            after.rescan_required,
            "no reconcile was issued after the last blind file was read once ({polls} polls)",
        );
    }

    /// A root larger than one poll's budget does not hold every other blind root's content
    /// check until it has been read through: an edit in a root read long ago is found while
    /// the large one is still being read once, and the large one's reconcile still comes.
    #[cfg(unix)]
    #[test]
    fn a_large_joining_root_neither_starves_the_others_nor_stalls() {
        let (_dir, a, b) = blind_fixture(&[("Settled.bsl", 64)]);
        let c = a.parent().unwrap().join("c");
        std::fs::create_dir(&c).unwrap();
        std::fs::write(c.join("Large.bsl"), vec![b'l'; 64 * 12]).unwrap();
        let (hub, gate, _refusals) = gated_blind_hub(
            vec![WatchTarget::recursive(a.clone()), WatchTarget::recursive(b.clone())],
            vec![b.clone(), c.clone()],
            64,
        );
        let cursor = hub.subscribe();
        let (_, batch, _) = polls_until_reconcile(&hub, &gate, cursor, 30);
        hub.acknowledge(&batch);
        let mut cursor = batch.cursor;
        while unread_blind_files(&hub) > 0 {
            gate.run_polls(1);
        }

        let _ = hub.rearm(
            vec![
                WatchTarget::recursive(a),
                WatchTarget::recursive(b.clone()),
                WatchTarget::recursive(c.clone()),
            ],
            Duration::from_secs(10),
        );
        assert!(
            eventually(|| unread_blind_files(&hub) > 0),
            "the stand needs the large root in the blind set",
        );
        same_stat_edit(&b.join("Settled.bsl"), b's');
        let mut found_while_large_unread = false;
        let mut large_announced = false;
        for _ in 0..80 {
            gate.run_polls(1);
            let batch = hub.materialize(cursor);
            let large_unread = unread_blind_files(&hub) > 0;
            if reported_names(&batch).iter().any(|name| name == "Settled.bsl") && large_unread {
                found_while_large_unread = true;
            }
            hub.acknowledge(&batch);
            cursor = batch.cursor;
            if batch.rescan_required && !large_unread {
                large_announced = true;
                break;
            }
        }
        hub.shutdown();
        assert!(
            found_while_large_unread,
            "an edit in a settled blind root waited for a joining root to be read through",
        );
        assert!(large_announced, "the large root's reconcile never came within the bound");
    }

    /// A file that cannot be read during the first reading does not hold the reconcile for
    /// ever, and has no baseline: once it can be read, it is reported.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_file_neither_holds_the_blind_reconcile_nor_gets_a_silent_baseline() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, a, b) = blind_fixture(&[("Readable.bsl", 64), ("Closed.bsl", 64)]);
        let closed = b.join("Closed.bsl");
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&closed).is_ok() {
            eprintln!("skipping: mode 0o000 is not an obstacle for this user");
            return;
        }
        let (hub, gate, _refusals) = gated_blind_hub(
            vec![WatchTarget::recursive(a), WatchTarget::recursive(b.clone())],
            vec![b.clone()],
            64,
        );
        let cursor = hub.subscribe();
        let (_, batch, unread) = polls_until_reconcile(&hub, &gate, cursor, 30);
        hub.acknowledge(&batch);
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o644)).unwrap();
        gate.run_polls(4);
        let reported = reported_names(&hub.drain(batch.cursor));
        hub.shutdown();
        assert_eq!(unread, 0, "the reconcile came with readable files never read");
        assert!(
            reported.iter().any(|name| name == "Closed.bsl"),
            "a file first read after the reconcile got a silent baseline: {reported:?}",
        );
    }

    /// A blind root that vanishes before its first reading is done does not take the reconcile
    /// it owed with it: its files were under a subtree nobody watched, the poll forgets them
    /// without a record, and a consumer still holding them learns of it only by reconciling.
    #[cfg(unix)]
    #[test]
    fn a_blind_root_gone_before_its_first_reading_still_gets_its_reconcile() {
        let (_dir, a, b) = blind_fixture(&[("One.bsl", 64), ("Two.bsl", 64), ("Three.bsl", 64)]);
        let (hub, gate, _refusals) = gated_blind_hub(
            vec![WatchTarget::recursive(a), WatchTarget::recursive(b.clone())],
            vec![b.clone()],
            64,
        );
        let cursor = hub.subscribe();
        gate.run_polls(1);
        let before = hub.materialize(cursor);
        assert!(
            !before.rescan_required,
            "the stand needs the first reading still under way when the root goes",
        );
        std::fs::remove_dir_all(&b).unwrap();
        assert!(hub.tick_now());
        assert!(
            eventually(|| !hub.is_partially_blind()),
            "the stand needs the gone root out of the blind set",
        );
        let owed = hub.materialize(cursor).rescan_required;
        // The hub's own record of an announcement still to come is settled too: left standing,
        // it would hold back the reconcile a newcomer is handed the next time a root goes blind.
        let settled = eventually(|| !hub.inner.blind_poll.reconcile_pending.load(Ordering::SeqCst));
        hub.shutdown();
        assert!(owed, "the reconcile a blind root owed was forgotten when the root went away");
        assert!(settled, "an announcement nobody will make was left pending");
    }

    /// A hub shut down while its blind poll waits returns promptly and leaves no poll behind.
    #[cfg(unix)]
    #[test]
    fn a_blind_poll_parked_before_its_first_reading_stops_with_the_hub() {
        let (_dir, a, b) = blind_fixture(&[("One.bsl", 64)]);
        let (hub, _gate, _refusals) = gated_blind_hub(
            vec![WatchTarget::recursive(a), WatchTarget::recursive(b.clone())],
            vec![b],
            64,
        );
        let started = Instant::now();
        hub.shutdown();
        assert!(eventually(|| !hub.blind_poll_running()), "the blind poll outlived the hub",);
        if cfg!(timing_contract) {
            assert!(started.elapsed() < Duration::from_secs(5));
        }
    }

    /// A hub whose blind root `b` holds two files, with `subscribers` cursors taken before its
    /// first reading, and the announcement that follows that reading parked at `point`.
    #[cfg(unix)]
    #[allow(clippy::type_complexity, reason = "a stand's parts, destructured at every call")]
    fn parked_announcement(
        point: AnnouncePoint,
        subscribers: usize,
    ) -> (
        tempfile::TempDir,
        PathBuf,
        WorkspaceChangeHub,
        Arc<PollGate>,
        Arc<AnnounceBarrier>,
        Arc<RefusedWatches>,
        Vec<SinkCursor>,
    ) {
        let (dir, a, b) = blind_fixture(&[("Edited.bsl", 64), ("Untouched.bsl", 64)]);
        let barrier = Arc::new(AnnounceBarrier::default());
        barrier.arm(point);
        let (hub, gate, refusals) = barred_blind_hub(
            vec![WatchTarget::recursive(a), WatchTarget::recursive(b.clone())],
            vec![b.clone()],
            64,
            Some(Arc::clone(&barrier)),
        );
        let cursors = (0..subscribers).map(|_| hub.subscribe()).collect();
        gate.allow(8);
        barrier.wait_parked();
        (dir, b, hub, gate, barrier, refusals, cursors)
    }

    #[cfg(unix)]
    fn finish_announcement(hub: &WorkspaceChangeHub, barrier: &AnnounceBarrier) {
        barrier.release();
        hub.wait_until_blindness_announced();
    }

    /// A consumer that subscribes while the blind reconcile is being issued, with nobody else
    /// listening, is owed that reconcile: it arrived after the reconcile flagged every cursor
    /// there was, and it has not been told the root is blind any other way. Its reconcile done,
    /// a same-stat edit is reported and an untouched file is not.
    #[cfg(unix)]
    #[test]
    fn a_newcomer_arriving_while_the_blind_reconcile_is_issued_is_owed_it() {
        let (_dir, b, hub, gate, barrier, _refusals, _) =
            parked_announcement(AnnouncePoint::AfterIssue, 0);
        let newcomer = hub.subscribe();
        finish_announcement(&hub, &barrier);
        let owed = hub.materialize(newcomer);
        let mut reported = Vec::new();
        if owed.rescan_required {
            hub.acknowledge(&owed);
            same_stat_edit(&b.join("Edited.bsl"), b'e');
            gate.run_polls(4);
            reported = reported_names(&hub.drain(owed.cursor));
        }
        hub.shutdown();
        assert!(
            owed.rescan_required,
            "a consumer subscribed during the announcement was never told"
        );
        assert!(
            reported.iter().any(|name| name == "Edited.bsl"),
            "a same-stat edit after the newcomer's reconcile was not reported: {reported:?}",
        );
        assert!(
            !reported.iter().any(|name| name == "Untouched.bsl"),
            "an untouched file was reported: {reported:?}",
        );
    }

    /// The same newcomer when the only other consumer has already settled its reconcile: there
    /// is no open window left to inherit, so the announcement itself has to reach it.
    #[cfg(unix)]
    #[test]
    fn a_newcomer_arriving_after_everyone_settled_the_issued_blind_reconcile_is_owed_it() {
        let (_dir, _b, hub, _gate, barrier, _refusals, cursors) =
            parked_announcement(AnnouncePoint::AfterIssue, 1);
        let taken = hub.materialize(cursors[0]);
        hub.acknowledge(&taken);
        let settled = !hub.materialize(taken.cursor).rescan_required;
        let newcomer = hub.subscribe();
        finish_announcement(&hub, &barrier);
        let owed = hub.materialize(newcomer).rescan_required;
        hub.shutdown();
        assert!(
            taken.rescan_required && settled,
            "the stand needs the reconcile issued and settled"
        );
        assert!(owed, "a consumer subscribed after the others settled was never told");
    }

    /// Let the gated poll run until the blind reconcile is announced.
    #[cfg(unix)]
    fn polls_until_announced(hub: &WorkspaceChangeHub, gate: &PollGate) {
        for _ in 0..30 {
            if !hub.inner.blind_poll.reconcile_pending.load(Ordering::SeqCst) {
                return;
            }
            gate.run_polls(1);
        }
        panic!("the reconcile announcing the blind root never came within 30 polls");
    }

    /// Countercontrol: while the blind reconcile is still to come, a newcomer inherits a window
    /// another consumer still owes, under that window's identity — and the announcement then
    /// reaches both as one loss.
    #[cfg(unix)]
    #[test]
    fn a_newcomer_before_the_blind_reconcile_inherits_a_window_still_owed() {
        let (_dir, a, b) = blind_fixture(&[("Edited.bsl", 64), ("Untouched.bsl", 64)]);
        let (hub, gate, _refusals) = gated_blind_hub(
            vec![WatchTarget::recursive(a), WatchTarget::recursive(b.clone())],
            vec![b],
            64,
        );
        let owing = hub.subscribe();
        hub.deliver_backend_error_for_test();
        let newcomer = hub.subscribe();
        let (window, inherited) = (hub.materialize(owing), hub.materialize(newcomer));
        polls_until_announced(&hub, &gate);
        let (owing, newcomer) = (hub.materialize(owing), hub.materialize(newcomer));
        hub.shutdown();
        assert!(window.rescan_required && inherited.rescan_required);
        assert_eq!(inherited.loss_token(), window.loss_token(), "one window is one loss");
        assert!(owing.rescan_required && newcomer.rescan_required);
        assert_eq!(newcomer.loss_token(), owing.loss_token(), "one announcement is one loss");
        assert_ne!(
            owing.loss_token(),
            window.loss_token(),
            "the announcement is a loss of its own"
        );
    }

    /// What the accumulator says about the blind reconcile right now: the window's reason, and
    /// the announcement the hub still owes.
    #[cfg(unix)]
    fn announcement_state(hub: &WorkspaceChangeHub) -> (Option<DegradeReason>, bool) {
        let reason = hub.inner.lock_acc().degrade_reason.clone();
        (reason, hub.inner.blind_poll.reconcile_pending.load(Ordering::SeqCst))
    }

    /// A consumer that subscribes BEFORE the reconcile is issued is flagged by the reconcile
    /// itself, under the window's identity — the same loss the consumer that was there all
    /// along is told about.
    ///
    /// The boundary is asserted, not assumed: at the barrier no window has been entered and the
    /// announcement is still owed, so a newcomer here cannot be answered by the published-
    /// blindness path in `subscribe` and its debt can only come from the reconcile.
    #[cfg(unix)]
    #[test]
    fn a_newcomer_before_the_blind_reconcile_is_issued_is_flagged_by_it() {
        let (_dir, _b, hub, _gate, barrier, _refusals, cursors) =
            parked_announcement(AnnouncePoint::BeforeIssue, 1);
        let (reason, pending) = announcement_state(&hub);
        let newcomer = hub.subscribe();
        let at_barrier = hub.materialize(newcomer);
        finish_announcement(&hub, &barrier);
        let (resident, flagged) = (hub.materialize(cursors[0]), hub.materialize(newcomer));
        hub.shutdown();
        assert_eq!(reason, None, "the stand needs a barrier before the reconcile is issued");
        assert!(pending, "the stand needs the announcement still owed at the barrier");
        assert!(!at_barrier.rescan_required, "a newcomer was answered before the reconcile");
        assert!(flagged.rescan_required, "the reconcile did not flag a consumer that was there");
        assert!(resident.rescan_required);
        assert_eq!(
            flagged.loss_token(),
            resident.loss_token(),
            "one reconcile reaching two cursors is one loss",
        );
    }

    /// A consumer that subscribes AFTER the reconcile is issued cannot be flagged by it, and is
    /// owed one of its own — a different loss, because it is a different event for this cursor.
    #[cfg(unix)]
    #[test]
    fn a_newcomer_after_the_blind_reconcile_is_issued_is_owed_one_of_its_own() {
        let (_dir, _b, hub, _gate, barrier, _refusals, cursors) =
            parked_announcement(AnnouncePoint::AfterIssue, 1);
        let (reason, pending) = announcement_state(&hub);
        let newcomer = hub.subscribe();
        let at_barrier = hub.materialize(newcomer);
        finish_announcement(&hub, &barrier);
        let (resident, owed) = (hub.materialize(cursors[0]), hub.materialize(newcomer));
        hub.shutdown();
        assert_eq!(
            reason,
            Some(DegradeReason::RewatchFailed),
            "the stand needs a barrier after the reconcile is issued",
        );
        assert!(!pending, "the announcement is published with the reconcile, under one hold");
        assert!(
            at_barrier.rescan_required,
            "a newcomer after the reconcile was left owing nothing"
        );
        assert!(owed.rescan_required && resident.rescan_required);
        assert_ne!(
            owed.loss_token(),
            resident.loss_token(),
            "a reconcile the newcomer was never inside was given its identity",
        );
    }

    /// Countercontrol: a consumer re-subscribing while the reconcile is being issued carries the
    /// debt it holds, under its identity.
    #[cfg(unix)]
    #[test]
    fn a_resubscription_while_the_blind_reconcile_is_issued_carries_its_debt() {
        let (_dir, _b, hub, _gate, barrier, _refusals, cursors) =
            parked_announcement(AnnouncePoint::AfterIssue, 1);
        let held = hub.materialize(cursors[0]);
        let (replaced, _) = hub.resubscribe(cursors[0]);
        finish_announcement(&hub, &barrier);
        let carried = hub.materialize(replaced);
        hub.shutdown();
        assert!(held.rescan_required, "the stand needs a debt to carry");
        assert!(carried.rescan_required, "the debt did not survive re-subscribing");
        assert_eq!(carried.loss_token(), held.loss_token());
    }

    /// Countercontrol: a batch taken before the blind reconcile was issued, acknowledged after,
    /// does not settle it.
    #[cfg(unix)]
    #[test]
    fn a_batch_taken_before_the_blind_reconcile_does_not_settle_it() {
        let (_dir, a, b) = blind_fixture(&[("Edited.bsl", 64), ("Untouched.bsl", 64)]);
        let (hub, gate, _refusals) = gated_blind_hub(
            vec![WatchTarget::recursive(a), WatchTarget::recursive(b.clone())],
            vec![b],
            64,
        );
        let cursor = hub.subscribe();
        let old = hub.materialize(cursor);
        polls_until_announced(&hub, &gate);
        hub.acknowledge(&old);
        let owed = hub.materialize(old.cursor).rescan_required;
        hub.shutdown();
        assert!(!old.rescan_required, "the stand needs a batch taken before the announcement");
        assert!(owed, "an acknowledgement of an older batch settled the blind reconcile");
    }

    /// The blind roots the hub has published, as the subscription path reads them.
    #[cfg(unix)]
    fn published_blind(hub: &WorkspaceChangeHub) -> Vec<PathBuf> {
        hub.inner.blind_targets.lock().unwrap().clone()
    }

    /// A root that joins the blind set while the poll is issuing the reconcile of the others:
    /// the declaration waits, so no reconcile is issued over files nobody has read — and the
    /// joining root's own reconcile follows its first reading.
    ///
    /// The declaration goes through the real path (`rearm`), on its own thread, because the
    /// hub thread is what the reconcile's hold of the poll state blocks. Its own reconcile —
    /// the one a declaration move owes — is counted before the barrier is released, so the
    /// blind announcement is never confused with it.
    #[cfg(unix)]
    #[test]
    fn a_root_joining_while_an_announcement_is_issued_waits_for_it() {
        let (_dir, a, b) = blind_fixture(&[("B1.bsl", 64)]);
        let c = a.parent().unwrap().join("c");
        std::fs::create_dir(&c).unwrap();
        for name in ["C1.bsl", "C2.bsl"] {
            std::fs::write(c.join(name), vec![b'c'; 64]).unwrap();
        }
        let barrier = Arc::new(AnnounceBarrier::default());
        barrier.arm(AnnouncePoint::BeforeIssue);
        let (hub, gate, _refusals) = barred_blind_hub(
            vec![WatchTarget::recursive(a.clone()), WatchTarget::recursive(b.clone())],
            vec![b.clone(), c.clone()],
            64,
            Some(Arc::clone(&barrier)),
        );
        let cursor = hub.subscribe();
        gate.allow(1);
        barrier.wait_parked();
        let issued = || hub.inner.lock_acc().losses_issued;
        let at_park = issued();

        let (asking, asked) = std::sync::mpsc::channel();
        let declaring = {
            let (hub, a, b, c) = (hub.clone(), a.clone(), b.clone(), c.clone());
            std::thread::spawn(move || {
                asking.send(()).unwrap();
                hub.rearm(
                    vec![
                        WatchTarget::recursive(a),
                        WatchTarget::recursive(b),
                        WatchTarget::recursive(c),
                    ],
                    Duration::from_secs(10),
                )
            })
        };
        asked
            .recv_timeout(crate::change_hub::test_support::STATE_CEILING)
            .expect("the declaration was never asked for");
        // The reconcile is held at the barrier, so the join it would announce cannot come yet. A
        // window can only hide such a join from this check, never invent one, so it is a window,
        // and only the timing profile waits it out.
        if cfg!(timing_contract) {
            std::thread::sleep(Duration::from_secs(2));
        }
        let joined_at_the_barrier = published_blind(&hub).contains(&c);

        barrier.release();
        // The declaration is acknowledged as NOT wholly armed: `c` is refused on purpose, which
        // is what puts it in the blind set at all.
        let wholly_armed = crate::test_wait::join(declaring, "declaration finishes")
            .expect("the declaring thread");
        let joined = eventually(|| unread_blind_files(&hub) == 2);
        let after_join = issued();

        let mut cursor = cursor;
        let mut announced_while_unread = Vec::new();
        let mut polls = 0;
        while unread_blind_files(&hub) > 0 && polls < 20 {
            let batch = hub.materialize(cursor);
            hub.acknowledge(&batch);
            cursor = batch.cursor;
            let before = issued();
            gate.run_polls(1);
            polls += 1;
            if issued() > before && unread_blind_files(&hub) > 0 {
                announced_while_unread.push(polls);
            }
        }
        let owed_after_reading = issued() > after_join && hub.materialize(cursor).rescan_required;
        hub.shutdown();
        assert!(
            !joined_at_the_barrier,
            "a root joined the blind set while the reconcile of the others was being issued",
        );
        assert!(!wholly_armed, "the stand needs the joining root refused, not watched");
        assert!(joined, "the stand needs the joining root in the blind set");
        assert!(after_join > at_park, "the stand needs the reconcile and the declaration's own");
        assert!(
            announced_while_unread.is_empty(),
            "announced over unread files at polls {announced_while_unread:?}",
        );
        assert!(owed_after_reading, "the joining root's reconcile never followed its reading");
    }

    /// The reconcile announcing a blind root already tells every consumer to re-read that root
    /// whole. Reporting each of its files as changed on top of that is a second full re-index
    /// of work just done — and it is every file, not a file that changed.
    #[cfg(unix)]
    #[test]
    fn a_root_turning_blind_does_not_report_its_untouched_files() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (a, b) = (root.join("a"), root.join("b"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        std::fs::write(b.join("Old.bsl"), "Процедура С() КонецПроцедуры\n").unwrap();
        std::fs::write(b.join("Older.bsl"), "Процедура Д() КонецПроцедуры\n").unwrap();
        let refusals = RefusedWatches::refusing(vec![b.clone()]);
        let hub = WorkspaceChangeHub::start_targets_refusing_polled(
            vec![WatchTarget::recursive(a.clone()), WatchTarget::recursive(b.clone())],
            Duration::from_secs(3600),
            &refusals,
            PollConfig { period: Duration::from_millis(50), verify_bytes: VERIFY_BYTES },
        );
        assert!(hub.wait_until_watching());
        hub.wait_until_blindness_announced();
        let cursor = hub.subscribe();
        let first = hub.drain(cursor);
        assert!(first.rescan_required, "the stand needs the reconcile that announces blindness");

        // Nothing is touched from here on. Several polls, so the first reading of every file
        // has certainly happened.
        let mut cursor = first.cursor;
        let mut reported: Vec<String> = Vec::new();
        for _ in 0..8 {
            std::thread::sleep(Duration::from_millis(60));
            let batch = hub.drain(cursor);
            cursor = batch.cursor;
            reported.extend(batch.entries.iter().map(|entry| entry.raw.display().to_string()));
        }
        hub.shutdown();
        assert!(
            reported.is_empty(),
            "the reconcile already covered these files and they never changed: {reported:#?}",
        );
    }

    /// An interrupted hub answers every waiter at once, however long it asked to wait, and
    /// keeps answering: a stop that woke one wait and let the next one sleep would park the
    /// owner right back.
    #[test]
    fn interrupted_waiters_return_at_once_and_stay_released() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start(vec![dir.path().to_path_buf()]);
        // Each wait below would sleep its whole budget. An ordinary run gives it one no run
        // reaches, so a wait that comes back at all was released; under `timing_contract` the
        // budget is a minute, and half of that tells a released wait from one that slept on.
        const WAIT: Duration = STATE_CEILING;
        let since = hub.generation();
        let waiter = {
            let hub = hub.clone();
            std::thread::spawn(move || {
                let started = Instant::now();
                hub.wait_for_change(since, WAIT);
                started.elapsed()
            })
        };
        // Nothing tells when the waiter has parked, and an interruption that lands before it
        // does must release it just the same; the timing profile aims at the parked wait.
        if cfg!(timing_contract) {
            std::thread::sleep(Duration::from_millis(100));
        }
        hub.interrupt_waiters();
        let parked = crate::test_wait::join(waiter, "interrupted hub waiter exits").unwrap();

        let started = Instant::now();
        hub.wait_for_change(hub.generation(), WAIT);
        let later = started.elapsed();
        let started = Instant::now();
        hub.watch_readiness(WAIT);
        let readiness = started.elapsed();
        if cfg!(timing_contract) {
            assert!(parked < WAIT / 2, "the parked wait slept on");
            assert!(later < WAIT / 2, "a later wait slept on");
            assert!(readiness < WAIT / 2, "a readiness wait slept on");
            assert!(parked < Duration::from_secs(5), "the parked wait slept on");
            assert!(later < Duration::from_secs(1), "a later wait slept on");
            assert!(readiness < Duration::from_secs(1), "a readiness wait slept on");
        }
        hub.shutdown();
    }

    #[test]
    fn events_seen_counts_every_raw_event() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start(vec![dir.path().to_path_buf()]);
        assert!(hub.wait_until_watching());
        assert_eq!(hub.events_seen(), 0);
        hub.ingest_for_test(change_event(
            EventKind::Create(CreateKind::Any),
            dir.path().join("a.bsl"),
        ));
        hub.ingest_for_test(change_event(
            EventKind::Remove(RemoveKind::Any),
            dir.path().join("a.bsl"),
        ));
        assert_eq!(hub.events_seen(), 2);
    }

    /// The default cache sits inside the recursive watch, so every index write the
    /// server performs would otherwise be an event about the workspace it analyzed.
    #[test]
    fn writes_inside_the_excluded_cache_are_not_workspace_changes() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let cache = dir.path().join(".build");
        std::fs::create_dir_all(&cache).unwrap();
        let hub = WorkspaceChangeHub::start_targets_excluding(
            vec![WatchTarget::recursive(dir.path().to_path_buf())],
            vec![cache.clone()],
        );
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();

        for name in ["writer.lease", "writer.tmp.4242", "writer.lease.lock"] {
            hub.ingest_for_test(change_event(EventKind::Create(CreateKind::Any), cache.join(name)));
        }
        assert!(hub.materialize(cursor).entries.is_empty(), "a cache write was recorded");

        // Positive control: a source file in the same root must still be recorded, or
        // the assertion above would hold on a hub that records nothing at all.
        hub.ingest_for_test(change_event(
            EventKind::Create(CreateKind::Any),
            dir.path().join("M.bsl"),
        ));
        assert_eq!(hub.materialize(cursor).entries.len(), 1, "a source edit was dropped");
    }

    #[test]
    fn editor_path_hints_use_bounded_ingress_and_current_disk_classification() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let file = dir.path().join("Saved.bsl");
        let outside = stdx::test_temp::tempdir().unwrap().path().join("Outside.bsl");
        std::fs::write(&file, "Функция Сохраненная() КонецФункции").unwrap();
        let hub = WorkspaceChangeHub::start_targets(vec![WatchTarget::recursive(
            dir.path().to_path_buf(),
        )]);
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();

        assert!(hub.notify_path_changed(&file));
        assert!(eventually(|| {
            hub.materialize(cursor).entries.iter().any(|entry| entry.raw == file)
        }));
        let batch = hub.drain(cursor);
        assert!(batch
            .entries
            .iter()
            .any(|entry| { entry.raw == file && entry.kind == ChangeKind::MaybeChanged }));

        // The caller only supplies a path. The generic ingress re-stats it after deletion
        // and derives the tombstone from the current filesystem state.
        std::fs::remove_file(&file).unwrap();
        assert!(hub.notify_path_changed(&file));
        assert!(eventually(|| {
            hub.materialize(cursor).entries.iter().any(|entry| entry.raw == file)
        }));
        let batch = hub.drain(cursor);
        assert!(batch
            .entries
            .iter()
            .any(|entry| { entry.raw == file && entry.kind == ChangeKind::MaybeRemoved }));

        assert!(!hub.notify_path_changed(&outside), "external paths are rejected by hub scope");
    }

    /// An event names the root by whichever spelling the watch was armed with, and that
    /// is the pre-canonical one. A filter built on the canonical spelling alone matches
    /// nothing on Windows (`\\?\C:\...` against `C:\...`) while staying green anywhere
    /// the two happen to coincide; a symlinked root is the same defect, reproducible here.
    #[cfg(unix)]
    #[test]
    fn the_excluded_root_is_recognised_under_either_spelling() {
        let real = stdx::test_temp::tempdir().unwrap();
        let links = stdx::test_temp::tempdir().unwrap();
        let link = links.path().join("link");
        std::os::unix::fs::symlink(real.path(), &link).unwrap();
        std::fs::create_dir_all(real.path().join(".build")).unwrap();

        let layout = crate::cache::WorkspaceCacheLayout::for_workspace(&link);
        let hub = WorkspaceChangeHub::start_targets_excluding(
            vec![WatchTarget::recursive(link.clone())],
            layout.spellings().iter().map(|p| p.to_path_buf()).collect(),
        );
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();

        for root in [link.join(".build"), real.path().join(".build")] {
            hub.ingest_for_test(change_event(
                EventKind::Create(CreateKind::Any),
                root.join("writer.lease"),
            ));
        }
        assert!(
            hub.materialize(cursor).entries.is_empty(),
            "the cache was recognised under only one of its two spellings"
        );
    }

    /// The exclusion is a path, not a name: `starts_with` on a `Path` compares whole
    /// components, and a filter that compared strings would swallow a sibling directory
    /// whose name merely begins the same way.
    #[test]
    fn a_sibling_sharing_the_cache_name_prefix_is_not_excluded() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start_targets_excluding(
            vec![WatchTarget::recursive(dir.path().to_path_buf())],
            vec![dir.path().join(".build")],
        );
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();

        std::fs::create_dir_all(dir.path().join(".buildfoo")).unwrap();
        let sibling = dir.path().join(".buildfoo").join("M.bsl");
        std::fs::write(&sibling, "").unwrap();
        hub.ingest_for_test(change_event(EventKind::Create(CreateKind::Any), sibling));
        assert_eq!(hub.materialize(cursor).entries.len(), 1, "a sibling directory was excluded");
    }

    #[cfg(unix)]
    #[test]
    fn a_runtime_subtree_is_pruned_before_entering_its_excluded_child() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().join("runtime");
        let blocked = root.join("blocked");
        std::fs::create_dir_all(&blocked).unwrap();
        std::fs::write(root.join("Allowed.bsl"), "").unwrap();
        std::fs::write(blocked.join("Hidden.bsl"), "").unwrap();
        std::os::unix::fs::symlink(&root, blocked.join("cycle")).unwrap();

        let mut records = Vec::new();
        let mut unreadable = Vec::new();
        collect_subtree_noting(
            &root,
            &mut records,
            Some(&mut unreadable),
            &ExcludedPaths::new([blocked.clone()]),
        );

        assert!(unreadable.is_empty(), "the runtime walk entered the excluded cycle");
        assert!(records.iter().any(|(_, path, _)| path == &root.join("Allowed.bsl")));
        assert!(
            records.iter().all(|(_, path, _)| !path.starts_with(&blocked)),
            "an excluded runtime descendant was collected: {records:?}"
        );
    }

    /// A file that an exclusion pattern names is left out of the runtime walk just as a
    /// directory it names is, so drift is never reported for a file the scan does not serve.
    /// The same walk without the pattern collects the file, which is what tells the two apart.
    #[test]
    fn a_runtime_subtree_leaves_out_files_matched_by_an_exclusion_pattern() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("runtime");
        for relative in ["Allowed.bsl", "temp/Hidden.bsl", "Ext/Generated.bsl"] {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
        let collected = |excluded: &ExcludedPaths| {
            let mut records = Vec::new();
            collect_subtree_noting(&root, &mut records, None, excluded);
            let mut files: Vec<PathBuf> = records
                .into_iter()
                .map(|(_, path, _)| path.strip_prefix(&root).unwrap().to_path_buf())
                .collect();
            files.sort();
            files
        };

        assert_eq!(
            collected(&ExcludedPaths::default()),
            ["Allowed.bsl", "Ext/Generated.bsl", "temp/Hidden.bsl"].map(PathBuf::from),
            "positive control: without a pattern every file is collected"
        );
        let patterns =
            ExcludedPaths::default().with_patterns(&root, ["temp", "**/Generated.bsl"]).unwrap();
        assert_eq!(collected(&patterns), [PathBuf::from("Allowed.bsl")]);
    }

    /// The default cache is lazy: it does not exist when the hub starts. The exclusion
    /// still has to hold once the first index write creates it.
    #[test]
    fn a_cache_created_after_the_hub_started_is_still_excluded() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let cache = dir.path().join(".build");
        let layout = crate::cache::WorkspaceCacheLayout::for_workspace(dir.path());
        assert!(!cache.exists(), "the fixture must start without the cache");
        let hub = WorkspaceChangeHub::start_targets_excluding(
            vec![WatchTarget::recursive(dir.path().to_path_buf())],
            layout.spellings().iter().map(|p| p.to_path_buf()).collect(),
        );
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();

        std::fs::create_dir_all(&cache).unwrap();
        hub.ingest_for_test(change_event(
            EventKind::Create(CreateKind::Any),
            cache.join("writer.lease"),
        ));
        assert!(hub.materialize(cursor).entries.is_empty(), "a lazily-created cache was watched");
    }

    /// The service directories of the workspace root are stated as exclusions, and the hub
    /// drops their events the same way it drops the cache's: `git fetch`, a build or a
    /// package-manager run can produce thousands of events in one burst, and every event
    /// that reaches the accumulator is a step toward the overflow that forces a full
    /// rescan — while the files it names were never workspace inputs. Stated as PATHS, not
    /// by name: a `target` deeper in the tree is nobody's to exclude, and stays in the
    /// universe.
    #[test]
    fn writes_inside_service_directories_are_not_workspace_changes() {
        let dir = stdx::test_temp::tempdir().unwrap();
        for service in [".git", "target", "node_modules"] {
            std::fs::create_dir_all(dir.path().join(service)).unwrap();
        }
        std::fs::create_dir_all(dir.path().join("sub").join("target")).unwrap();
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(dir.path());
        let hub = WorkspaceChangeHub::start_targets_excluding(
            vec![WatchTarget::recursive(dir.path().to_path_buf())],
            cache.exclusions(dir.path()),
        );
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();

        for path in [
            dir.path().join(".git").join("objects").join("ab").join("cdef"),
            dir.path().join("target").join("debug").join("build").join("x.out"),
            dir.path().join("node_modules").join("pkg").join("index.js"),
        ] {
            hub.ingest_for_test(change_event(EventKind::Create(CreateKind::Any), path));
        }
        assert!(
            hub.materialize(cursor).entries.is_empty(),
            "a service-directory write was recorded",
        );

        // Positive controls: the exclusion is a stated path, not a name — a nested
        // `target` is still a workspace directory — and a source file must survive.
        for path in [
            dir.path().join("sub").join("target").join("deep").join("file.o"),
            dir.path().join("M.bsl"),
        ] {
            hub.ingest_for_test(change_event(EventKind::Create(CreateKind::Any), path));
        }
        assert_eq!(
            hub.materialize(cursor).entries.len(),
            2,
            "a stated-path exclusion swallowed a nested directory by name",
        );
    }

    /// The exclusion must survive a real re-arm. `Scope` is rebuilt from the targets
    /// every time the watch is re-pointed, and `ensure_roots` is called by consumers
    /// that know the scan roots but nothing about the cache — so the gate has to force
    /// the path that rebuilds the scope, not the early return that skips it.
    #[test]
    fn a_rearm_onto_new_roots_keeps_the_exclusion() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let extension = stdx::test_temp::tempdir().unwrap();
        let cache = dir.path().join(".build");
        std::fs::create_dir_all(&cache).unwrap();
        let hub = WorkspaceChangeHub::start_targets_excluding(
            vec![WatchTarget::recursive(dir.path().to_path_buf())],
            vec![cache.clone()],
        );
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();

        // Before: the extension root is outside the scope, so its events are dropped.
        // This is what makes the re-arm below observable rather than assumed.
        hub.ingest_for_test(change_event(
            EventKind::Create(CreateKind::Any),
            extension.path().join("M.bsl"),
        ));
        assert!(hub.materialize(cursor).entries.is_empty());

        assert!(hub.rearm(
            vec![
                WatchTarget::recursive(dir.path().to_path_buf()),
                WatchTarget::recursive(extension.path().to_path_buf()),
            ],
            Duration::from_secs(5),
        ));
        hub.ingest_for_test(change_event(
            EventKind::Create(CreateKind::Any),
            cache.join("writer.lease"),
        ));
        assert!(hub.materialize(cursor).entries.is_empty(), "the re-arm dropped the exclusion");

        // Positive control: the added root is now live, which is the proof the re-arm
        // actually rebuilt the scope instead of returning early as a no-op.
        hub.ingest_for_test(change_event(
            EventKind::Create(CreateKind::Any),
            extension.path().join("M.bsl"),
        ));
        assert_eq!(hub.materialize(cursor).entries.len(), 1, "the re-arm was a no-op");
    }

    /// A cache outside the workspace changes nothing: the tree is watched as before.
    #[test]
    fn a_cache_outside_the_workspace_leaves_the_watch_untouched() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let outside = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start_targets_excluding(
            vec![WatchTarget::recursive(dir.path().to_path_buf())],
            vec![outside.path().to_path_buf()],
        );
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();

        hub.ingest_for_test(change_event(
            EventKind::Create(CreateKind::Any),
            dir.path().join("M.bsl"),
        ));
        assert_eq!(
            hub.materialize(cursor).entries.len(),
            1,
            "an external cache narrowed the watch"
        );
    }

    /// A wake costs every sink a full drain-and-apply pass, and a sink that writes
    /// into the watched tree turns that pass into the next event. The observable is
    /// the wake counter, not "did `wait_for_change` return": once the wait rechecks
    /// its predicate it swallows a spurious wake, so a gate phrased over the wait
    /// stays green on a hub that still disturbs everyone on every foreign event.
    #[test]
    fn an_event_filtered_to_nothing_wakes_nobody() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let outside = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start(vec![dir.path().to_path_buf()]);
        assert!(hub.wait_until_watching());

        let before = hub.notifications();
        hub.ingest_for_test(change_event(
            EventKind::Create(CreateKind::Any),
            outside.path().join("a.bsl"),
        ));
        assert_eq!(hub.notifications(), before, "an out-of-scope path woke the sinks");

        // Positive control: an in-scope path must still wake them, or the assert
        // above would hold on a hub that never wakes anyone at all.
        hub.ingest_for_test(change_event(
            EventKind::Create(CreateKind::Any),
            dir.path().join("a.bsl"),
        ));
        assert!(hub.notifications() > before, "an in-scope path failed to wake the sinks");
    }

    /// The exclusion is fixed when the hub is created; scan roots are declared again on
    /// every re-arm. A topology reload can therefore name a root under the cache long
    /// after the boot-time refusal has had its say, and the hub must not answer that by
    /// going quietly blind to the root it was just told to follow.
    #[test]
    fn a_scan_root_declared_under_the_excluded_cache_wins_over_it() {
        let ws = stdx::test_temp::tempdir().unwrap();
        let cache = ws.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let hub = WorkspaceChangeHub::start_targets_excluding(
            vec![WatchTarget::recursive(ws.path().to_path_buf())],
            vec![cache.clone()],
        );
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();

        assert!(hub.rearm(
            vec![
                WatchTarget::recursive(ws.path().to_path_buf()),
                WatchTarget::recursive(cache.join("newext")),
            ],
            Duration::from_secs(5),
        ));

        hub.ingest_for_test(change_event(
            EventKind::Create(CreateKind::Any),
            cache.join("newext").join("M.bsl"),
        ));
        assert_eq!(
            hub.materialize(cursor).entries.len(),
            1,
            "a root declared under the cache was silently dropped"
        );

        // Positive control: the rest of the cache stays excluded, so the carve-out is a
        // hole in the hole and not a way of switching the exclusion off.
        hub.ingest_for_test(change_event(
            EventKind::Create(CreateKind::Any),
            cache.join("writer.lease"),
        ));
        assert_eq!(
            hub.materialize(cursor).entries.len(),
            1,
            "the carve-out disabled the exclusion instead of narrowing it"
        );
    }

    /// A rescan notice says the stream lapsed, not that its path changed — so the scope
    /// filter must not swallow the wake it owes. FSEvents attaches a path to the notice
    /// (commonly the workspace directory, outside every scan root in a nested layout),
    /// and an excluded cache root reaches the same branch. Skipping the wake there costs
    /// the sink its whole timeout with every change in that window unseen.
    #[test]
    fn a_rescan_notice_whose_path_is_filtered_still_wakes_the_sink() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let cache = dir.path().join(".build");
        std::fs::create_dir_all(&cache).unwrap();
        let hub = WorkspaceChangeHub::start_targets_excluding(
            vec![WatchTarget::recursive(dir.path().to_path_buf())],
            vec![cache.clone()],
        );
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();
        let generation = hub.wait_for_change(0, Duration::from_millis(1));
        let before = hub.notifications();

        hub.ingest_for_test(Ok(Event::new(EventKind::Other)
            .add_path(cache.join("writer.lease"))
            .set_flag(watch_backend::event::Flag::Rescan)));

        assert!(hub.notifications() > before, "a rescan notice woke nobody");
        assert!(
            hub.wait_for_change(generation, Duration::from_millis(50)) > generation,
            "a rescan notice left the sink waiting for its own timeout"
        );
        assert!(hub.materialize(cursor).rescan_required, "the notice did not require a rescan");
    }

    /// A condition variable may wake without a signal, and every signal here is
    /// shared by every sink. Returning on the wake instead of on the predicate
    /// reports work that does not exist.
    #[test]
    fn wait_for_change_holds_until_the_generation_moves() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start(vec![dir.path().to_path_buf()]);
        assert!(hub.wait_until_watching());
        let generation = hub.wait_for_change(0, Duration::from_millis(1));

        let waker = hub.clone();
        std::thread::spawn(move || {
            for _ in 0..20 {
                std::thread::sleep(Duration::from_millis(5));
                waker.inner.notify();
            }
        });

        let started = Instant::now();
        let observed = hub.wait_for_change(generation, Duration::from_millis(250));
        assert_eq!(observed, generation, "a bare wake reported work that was not there");
        assert!(
            started.elapsed() >= Duration::from_millis(200),
            "the wait returned on a wake instead of on the deadline: {:?}",
            started.elapsed()
        );
    }

    /// Empirical check that a file created under a directory that did not exist
    /// when the watcher started is still observed. Bare `RecursiveMode::Recursive`
    /// races the OS watch arming; the hub closes that race by walking a
    /// freshly-created subtree on its create event.
    #[test]
    fn nested_directory_creation_is_observed() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start(vec![dir.path().to_path_buf()]);
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();

        let nested = dir.path().join("deep").join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        let file = nested.join("Module.bsl");
        std::fs::write(&file, "Процедура П()\nКонецПроцедуры").unwrap();

        let canonical = file.canonicalize().unwrap_or_else(|_| file.clone());
        let mut patience = test_support::Patience::new(
            test_support::STATE_CEILING,
            std::time::Duration::from_millis(50),
        );
        let mut seen = false;
        while patience.allows() {
            let batch = hub.drain(cursor);
            if batch.entries.iter().any(|e| e.canonical == canonical || e.raw == file) {
                seen = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(seen, "a file under a freshly-created subdirectory must be captured");
    }

    /// The hub watches EVERY root it is given (the config source root plus each extension
    /// root), so drift in a disjoint extension tree is event-delivered, not left to a scan.
    #[test]
    fn watches_all_roots() {
        let (_a, a) = resolved_tempdir();
        let (_b, b) = resolved_tempdir();
        let hub = WorkspaceChangeHub::start(vec![a.clone(), b.clone()]);
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();

        std::thread::sleep(Duration::from_millis(100));
        // A change in the SECOND root must be observed.
        let file = b.join("Ext.bsl");
        std::fs::write(&file, "Процедура П()\nКонецПроцедуры").unwrap();

        let mut patience = test_support::Patience::new(
            test_support::STATE_CEILING,
            std::time::Duration::from_millis(50),
        );
        let mut seen = false;
        while patience.allows() {
            let batch = hub.drain(cursor);
            if batch.entries.iter().any(|e| e.raw == file) {
                seen = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(seen, "a change in a secondary watch root must be captured");
    }

    /// In a nested layout the analyzer config sits ABOVE every scan root; the
    /// watch-target set must cover it as an individual file target, or a
    /// `dependsOn` edit would never be event-delivered to any consumer.
    #[test]
    fn watch_targets_cover_config_files_above_the_scan_roots() {
        let (_dir, root) = resolved_tempdir();
        let root = root.as_path();
        let source = root.join("src/cf");
        std::fs::create_dir_all(&source).unwrap();
        let toml = root.join("bsl-analyzer.toml");
        std::fs::write(&toml, "[source]\nroot = \"src/cf\"\n").unwrap();

        let hub = WorkspaceChangeHub::start_targets(watch_targets_for(root, &[source]));
        assert!(hub.wait_until_watching());
        let mut cursor = hub.subscribe();

        std::thread::sleep(Duration::from_millis(100));
        std::fs::write(&toml, "[source]\nroot = \"src/cf\"\nextensions = []\n").unwrap();

        let mut patience = test_support::Patience::new(
            test_support::STATE_CEILING,
            std::time::Duration::from_millis(50),
        );
        let mut seen = false;
        while patience.allows() {
            let batch = hub.drain(cursor);
            cursor = batch.cursor;
            if batch.entries.iter().any(|e| e.raw == toml || e.canonical == toml) {
                seen = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(seen, "an edit to the config file above the scan roots must be delivered");
    }

    /// The workspace-root dir watch must deliver a config file that did NOT exist
    /// at arm time (absent -> create) and keep delivering across editor-style
    /// atomic saves (write temp + rename over), which replace the inode and would
    /// permanently kill a watch on the file itself.
    #[test]
    fn config_creation_and_atomic_replace_are_delivered_via_the_root_watch() {
        let (_dir, root) = resolved_tempdir();
        let root = root.as_path();
        let source = root.join("src/cf");
        std::fs::create_dir_all(&source).unwrap();
        // NO config file exists yet.
        let hub = WorkspaceChangeHub::start_targets(watch_targets_for(root, &[source]));
        assert!(hub.wait_until_watching());
        let mut cursor = hub.subscribe();
        std::thread::sleep(Duration::from_millis(100));

        let toml = root.join("bsl-analyzer.toml");
        let expect_delivery = |cursor: &mut SinkCursor, what: &str| {
            let mut patience = test_support::Patience::new(
                test_support::STATE_CEILING,
                std::time::Duration::from_millis(50),
            );
            loop {
                let batch = hub.drain(*cursor);
                *cursor = batch.cursor;
                if batch.entries.iter().any(|e| e.raw == toml || e.canonical == toml) {
                    break;
                }
                assert!(patience.allows(), "config {what} must be delivered");
                std::thread::sleep(Duration::from_millis(50));
            }
        };

        std::fs::write(&toml, "[source]\nroot = \"src/cf\"\n").unwrap();
        expect_delivery(&mut cursor, "creation");

        for round in 0..2 {
            let tmp = root.join(format!(".bsl-analyzer.toml.tmp{round}"));
            std::fs::write(&tmp, format!("[source]\nroot = \"src/cf\"\n# v{round}\n")).unwrap();
            std::fs::rename(&tmp, &toml).unwrap();
            expect_delivery(&mut cursor, "atomic replace");
        }
    }

    /// A re-arm extends coverage to the new root without a hub restart: the cursor
    /// survives (same id, one rescan flag), and a change in the NEWLY-added root is
    /// event-delivered afterwards.
    #[test]
    fn rearm_extends_coverage_and_flags_cursors_to_rescan() {
        let (_a, a) = resolved_tempdir();
        let (_b, b) = resolved_tempdir();
        let hub = WorkspaceChangeHub::start(vec![a.clone()]);
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();

        assert!(
            hub.rearm(
                vec![WatchTarget::recursive(a.clone()), WatchTarget::recursive(b.clone())],
                Duration::from_secs(10)
            ),
            "the hub thread acknowledges the re-arm with full coverage"
        );
        let batch = hub.drain(cursor);
        assert!(batch.rescan_required, "a re-arm owes every cursor exactly one rescan");
        let cursor = batch.cursor;
        assert_eq!(hub.health(), Health::Healthy, "health recovers once cursors acknowledge");

        std::thread::sleep(Duration::from_millis(100));
        let file = b.join("Новый.bsl");
        std::fs::write(&file, "Процедура П()\nКонецПроцедуры").unwrap();

        let mut patience = test_support::Patience::new(
            test_support::STATE_CEILING,
            std::time::Duration::from_millis(50),
        );
        let mut seen = false;
        while patience.allows() {
            let batch = hub.drain(cursor);
            if batch.entries.iter().any(|e| e.raw == file) {
                seen = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(seen, "a change in the newly-armed root must be captured after the re-arm");
    }

    /// `ensure_roots` with the live set is free: no rescan round, no health blip —
    /// so calling it after EVERY rebuild is safe.
    #[test]
    fn ensure_roots_is_a_no_op_for_the_same_set() {
        let a = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start(vec![a.path().to_path_buf()]);
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();

        assert!(hub.ensure_roots(&[WatchTarget::recursive(a.path().to_path_buf())]));
        let batch = hub.drain(cursor);
        assert!(!batch.rescan_required, "an unchanged root set must not force a rescan");
        assert_eq!(hub.health(), Health::Healthy);
    }

    /// A re-arm onto a set the watcher is ALREADY holding must not touch the watcher at
    /// all on FSEvents, where an arm is a whole-stream swap: the stream is stopped,
    /// rebuilt and restarted from "now", so everything that happens in the tree while
    /// that is in flight is lost. A re-arm is asked for after every rebuild, which would
    /// make that a scheduled blind window over an unchanged watch set.
    ///
    /// Counted through the refusal seam, which the hub consults on every arm and on
    /// nothing else — `notify` reports no registration count of its own. The seam refuses
    /// nothing here, so the count is the arms that were actually attempted.
    ///
    /// The control is the second half: a root that is NOT yet armed must still be armed by
    /// the same re-arm, or the rule would read as "re-arms do nothing".
    #[cfg(target_os = "macos")]
    #[test]
    fn a_re_arm_does_not_touch_a_watch_the_backend_already_holds() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        // Disjoint, not nested: a root under a recursive one is absorbed by the minimal
        // cover and never reaches the watcher, so it could not be the control.
        let elsewhere = stdx::test_temp::tempdir().unwrap();
        let second = elsewhere.path().canonicalize().unwrap();

        let refusals = RefusedWatches::none();
        let hub = WorkspaceChangeHub::start_targets_refusing(
            vec![WatchTarget::recursive(root.clone())],
            Duration::from_secs(3600),
            &refusals,
        );
        assert!(hub.wait_until_watching());
        assert_eq!(refusals.arms_of(&root), 1, "the initial arm is the one being counted");

        refusals.forget_asks();
        assert!(hub.rearm(vec![WatchTarget::recursive(root.clone())], Duration::from_secs(10)));
        assert_eq!(
            refusals.arms_of(&root),
            0,
            "a re-arm onto the live set rebuilt the stream over a watch already held",
        );

        refusals.forget_asks();
        assert!(hub.rearm(
            vec![WatchTarget::recursive(root.clone()), WatchTarget::recursive(second.clone())],
            Duration::from_secs(10),
        ));
        assert_eq!(refusals.arms_of(&second), 1, "a root not yet armed must still be armed");
        assert_eq!(refusals.arms_of(&root), 0, "and the one already held still must not be");
    }

    /// A re-arm that cannot watch one of the new roots reports partial coverage (the
    /// armable subset is covered) and degrades health so consumers scan, instead of
    /// silently pretending the missing subtree is watched.
    #[test]
    fn rearm_onto_a_missing_root_degrades_but_still_acks() {
        let a = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start(vec![a.path().to_path_buf()]);
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();

        // Disjoint from `a`: a missing path nested under a watched recursive root
        // is legitimately covered (the recursive watch sees it once created).
        let elsewhere = stdx::test_temp::tempdir().unwrap();
        let missing = elsewhere.path().join("нет-такого-каталога");
        assert!(
            !hub.rearm(
                vec![
                    WatchTarget::recursive(a.path().to_path_buf()),
                    WatchTarget::recursive(missing),
                ],
                Duration::from_secs(10)
            ),
            "a re-arm that leaves a root unarmed must NOT read as covered"
        );
        assert!(matches!(hub.health(), Health::Degraded(_)), "an unwatchable root degrades health");
        let batch = hub.drain(cursor);
        assert!(batch.rescan_required, "the armable subset still owes a rescan");
    }

    /// `shutdown` terminates and joins the hub thread; later control requests fail
    /// fast and cursors keep draining the frozen stream.
    #[test]
    fn shutdown_joins_the_thread_and_freezes_the_stream() {
        let a = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start(vec![a.path().to_path_buf()]);
        assert!(hub.wait_until_watching());

        hub.shutdown();
        assert!(
            !hub.rearm(
                vec![WatchTarget::recursive(a.path().to_path_buf())],
                Duration::from_millis(100)
            ),
            "a re-arm after shutdown must report failure, not hang"
        );
        let cursor = hub.subscribe();
        let batch = hub.drain(cursor);
        assert!(batch.entries.is_empty(), "the frozen stream still drains cleanly");
        hub.shutdown();
    }

    /// The thread belongs to the handles collectively: it stops when the LAST one goes, not
    /// the first. A sink is handed a clone and the starter's handle is dropped — the stream
    /// has to survive that, or a daemon that hands its hub to a sink and keeps no copy of
    /// its own would silently lose every event.
    #[test]
    fn a_hub_lives_while_any_handle_still_holds_it() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let hub = WorkspaceChangeHub::start(vec![root.clone()]);
        assert!(hub.wait_until_watching());
        let survivor = hub.clone();
        let cursor = survivor.subscribe();
        drop(hub);

        std::fs::write(root.join("Module.bsl"), "x").unwrap();
        assert!(
            eventually(|| {
                entry_names(&survivor.drain(cursor)).iter().any(|n| n.ends_with("Module.bsl"))
            }),
            "the surviving clone still holds the hub, so its stream is still live"
        );
    }

    /// Dropping a hub whose thread will never read the stop message has to RETURN. The
    /// message is read in the message loop, and a thread parked short of arming has not
    /// reached it, so a stop that waited for the thread unconditionally would wedge whoever
    /// dropped the hub — in a test binary not a failure but a hang, the one outcome no run
    /// can report. The hold is deliberately kept for the whole drop, so nothing releases
    /// the thread and only the stop's own bound can end the wait; and the drop happens on
    /// another thread so that a regression here is reported instead of hanging the binary.
    #[test]
    fn dropping_a_hub_whose_thread_cannot_answer_returns() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let (hub, hold) = WorkspaceChangeHub::start_targets_held(vec![WatchTarget::recursive(
            dir.path().to_path_buf(),
        )]);
        assert_eq!(
            hub.watch_readiness(Duration::from_millis(50)),
            WatchReadiness::NotYet,
            "the hub is alive and short of arming, which is the state this is about"
        );

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            drop(hub);
            let _ = done_tx.send(());
        });
        assert!(
            done_rx.recv_timeout(test_utils::wait::hang_guard(STOP_BUDGET * 3)).is_ok(),
            "the drop of a hub nobody can join must end on its own budget"
        );
        // Only now: the thread is free to run out, and the temporary directory to go.
        drop(hold);
    }

    /// The guard on the hold is what keeps the case above from costing the whole budget:
    /// released as it goes, the parked thread arms, reaches its loop and reads the stop,
    /// so the drop joins a finished thread instead of waiting one out. Mutation: take the
    /// release out of the guard's `Drop` and this spends the budget it is asserting against.
    #[test]
    fn a_released_hold_lets_a_parked_hub_stop_at_once() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let (hub, hold) = WorkspaceChangeHub::start_targets_held(vec![WatchTarget::recursive(
            dir.path().to_path_buf(),
        )]);
        assert_eq!(hub.watch_readiness(Duration::ZERO), WatchReadiness::NotYet);

        let started = Instant::now();
        drop(hold);
        drop(hub);
        let waited = started.elapsed();
        if cfg!(timing_contract) {
            assert!(waited < STOP_BUDGET, "a released hub stops without its budget: {waited:?}");
        }
    }

    /// An explicit `shutdown` and the last handle's `Drop` reach the same stop, so the two
    /// in sequence must be as harmless as either alone. What this pins is that the second
    /// stop finds the thread already taken and treats that as nothing left to do — an
    /// implementation that assumed a handle would still be there would panic here.
    #[test]
    fn an_explicit_shutdown_before_the_last_drop_is_harmless() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let hub = WorkspaceChangeHub::start(vec![dir.path().to_path_buf()]);
        assert!(hub.wait_until_watching());

        hub.shutdown();
        hub.shutdown();
        let started = Instant::now();
        drop(hub);
        let waited = started.elapsed();
        if cfg!(timing_contract) {
            assert!(
                waited < STOP_BUDGET,
                "a stop with nothing left to stop is immediate: {waited:?}"
            );
        }
    }

    /// On FSEvents an arm is a whole-stream swap: the running stream is stopped and a
    /// new one started from "now", and every change anywhere in the tree during the swap
    /// is dropped for good. A directory that appeared under an armed recursive root is
    /// already covered there, so arming it costs a blind window and buys nothing.
    ///
    /// The negative controls are the point: a directory OUTSIDE every armed root, and one
    /// under a NON-recursive target (which covers only its direct children), still have to
    /// be armed — a rule that refused those would go blind to whole subtrees instead.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_directory_already_inside_a_recursive_watch_is_not_re_armed() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let recursive = root.join("scan");
        let config_dir = root.join("conf");
        let outside = root.join("elsewhere");
        let armed = vec![
            ArmedTarget::arming(WatchTarget::recursive(recursive.clone()), ArmOrigin::Declared),
            ArmedTarget::arming(
                WatchTarget { path: config_dir.clone(), recursive: false },
                ArmOrigin::Declared,
            ),
        ];

        let needs_arming = |dir: &Path| !an_armed_recursive_target_covers(&armed, dir);

        assert!(
            !needs_arming(&recursive.join("CommonModules")),
            "a directory the recursive root already covers must not restart the stream",
        );
        assert!(
            needs_arming(&config_dir.join("sub")),
            "a non-recursive target covers only its direct children, so this one needs arming",
        );
        assert!(
            needs_arming(&outside.join("sub")),
            "a directory no armed root covers needs arming",
        );
    }

    /// A root declared through a symlink is armed under the DECLARED spelling while its
    /// resolved one is what the watch captured, and the two callers hold different ones:
    /// the blind set has only the declared spelling, an event arrives under whatever the
    /// backend reports. A path written either way lies in the same place, so coverage has
    /// to answer the same for both — reading one spelling alone would report a watched
    /// subtree as blind on one caller and restart the stream for nothing on the other.
    #[cfg(unix)]
    #[test]
    fn coverage_of_an_armed_root_is_read_in_both_spellings() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let real = root.join("real");
        std::fs::create_dir_all(real.join("sub")).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let armed =
            vec![ArmedTarget::arming(WatchTarget::recursive(link.clone()), ArmOrigin::Declared)];

        assert!(
            an_armed_recursive_target_covers(&armed, &link.join("sub")),
            "the declared spelling missed",
        );
        assert!(
            an_armed_recursive_target_covers(&armed, &real.join("sub")),
            "the resolved spelling missed",
        );
        // A control, so the two above cannot be held by a predicate that covers everything.
        assert!(
            !an_armed_recursive_target_covers(&armed, &root.join("elsewhere").join("sub")),
            "a directory outside the root was called covered",
        );
    }

    /// A recursive watch covers a file-system SUBTREE, and neither backend follows a link
    /// out of it. So a symlink created inside a watched root — a vendored dependency, a
    /// shared common-module tree, a mount point — is a door into another tree, and nothing
    /// behind it is watched however plainly the spelling reads as "inside". It needs a
    /// watch of its own, and a coverage test decided lexically would suppress exactly that
    /// one and leave the linked tree silent.
    ///
    /// Measured before it was written: with the root armed and the link not, a write in
    /// the link's target is delivered only after the link itself is armed.
    #[cfg(unix)]
    #[test]
    fn a_linked_subtree_is_not_covered_by_the_root_it_hangs_in() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let outside = stdx::test_temp::tempdir().unwrap();
        let outside = outside.path().canonicalize().unwrap();
        let link = root.join("linked");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        std::fs::create_dir_all(root.join("plain")).unwrap();
        let armed =
            vec![ArmedTarget::arming(WatchTarget::recursive(root.clone()), ArmOrigin::Declared)];

        assert!(
            !an_armed_recursive_target_covers(&armed, &link),
            "a door into another tree was called covered, so its watch is never armed",
        );
        // The control that keeps the rule from reading as "nothing under a root is
        // covered": an ordinary directory created there is covered, which is the whole
        // point of not re-arming on FSEvents.
        assert!(
            an_armed_recursive_target_covers(&armed, &root.join("plain")),
            "an ordinary directory inside the root must stay covered",
        );
    }

    /// A hub over `first`, with a door out of the watched tree already armed, and a second
    /// declarable root beside it. The tree behind the door is what `arms_of` and the
    /// unwatch log both key on, so a stand can watch the door's whole life through it.
    #[cfg(unix)]
    fn hub_with_a_door() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        PathBuf,
        PathBuf,
        PathBuf,
        WorkspaceChangeHub,
        Arc<RefusedWatches>,
    ) {
        let (shared_dir, shared) = resolved_tempdir();
        std::fs::write(shared.join("Shared.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        let (dir, root) = resolved_tempdir();
        let (first, second) = (root.join("first"), root.join("second"));
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();

        let refusals = RefusedWatches::none();
        let hub = WorkspaceChangeHub::start_targets_refusing(
            vec![WatchTarget::recursive(first.clone())],
            Duration::from_secs(3600),
            &refusals,
        );
        assert!(hub.wait_until_watching());

        std::os::unix::fs::symlink(&shared, first.join("door")).unwrap();
        assert!(
            eventually(|| refusals.arms_of(&shared) >= 1),
            "the door out of the watched tree is armed",
        );
        assert!(hub.tick_now(), "the arm is in place");
        refusals.forget_asks();
        (shared_dir, dir, first, second, shared, hub, refusals)
    }

    #[cfg(unix)]
    fn unwatched(refusals: &RefusedWatches, path: &Path) -> bool {
        let key = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        refusals
            .calls()
            .iter()
            .any(|(kind, called)| *kind == WatchCallKind::Disarm && *called == key)
    }

    /// One spelling keeps one record — but a declaration is never taken over by a door.
    /// A declared root that is itself a link can be described by an event while its
    /// recorded resolution is already stale, and the declared entries are the whole of what
    /// a declaration is compared against: a set that had quietly demoted one would report
    /// an armed root as unwatched, and publish it away from the roots it names.
    #[test]
    fn a_record_replaces_only_its_own_kind() {
        let (_dir, root) = resolved_tempdir();
        let door = root.join("door");
        let mut armed =
            vec![ArmedTarget::arming(WatchTarget::recursive(door.clone()), ArmOrigin::Declared)];

        record_arm(
            &mut armed,
            ArmedTarget::arming(WatchTarget::recursive(door.clone()), ArmOrigin::Incidental),
        );
        assert!(
            armed.iter().any(|entry| entry.is_declared()),
            "a door took the place of the declaration that named the same path",
        );

        record_arm(
            &mut armed,
            ArmedTarget::arming(WatchTarget::recursive(door), ArmOrigin::Incidental),
        );
        assert_eq!(armed.len(), 2, "one spelling kept more than one record of a kind");
    }

    /// A watch armed because an event revealed a door out of the watched tree is a
    /// registration the declaration does not name, and the set holds it for one reason: so
    /// that a declaration which stops reaching it can take it away. Nothing else can — a
    /// re-arm builds only from what is declared — so a registration left out of the set
    /// outlives every topology that could justify it, for the life of the daemon.
    #[cfg(unix)]
    #[test]
    fn a_watch_armed_by_an_event_goes_when_the_declaration_stops_reaching_it() {
        let (_shared_dir, _dir, _first, second, shared, hub, refusals) = hub_with_a_door();

        assert!(hub.ensure_roots(&[WatchTarget::recursive(second)]));

        assert!(
            unwatched(&refusals, &shared),
            "the declaration stopped leading to the door and nothing dropped its watch: {:?}",
            refusals.calls(),
        );
    }

    /// A scope can narrow without the watch cover moving at all: a root declared inside an
    /// excluded subtree is absorbed by its recursive ancestor and never reaches the cover,
    /// while it does carve a hole back out of the exclusion. Dropping such a root leaves the
    /// cover identical and the scope smaller — and a door inside what the scope has stopped
    /// walking is a registration nothing else will ever hand to `unwatch`.
    #[cfg(unix)]
    #[test]
    fn a_door_the_scope_stopped_walking_goes_even_when_the_cover_did_not_move() {
        let (_shared_dir, shared) = resolved_tempdir();
        std::fs::write(shared.join("Shared.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        let (_dir, workspace) = resolved_tempdir();
        let cache = workspace.join("cache");
        let extension = cache.join("ext");
        std::fs::create_dir_all(&extension).unwrap();

        let refusals = RefusedWatches::none();
        let hub = WorkspaceChangeHub::start_seamed(
            vec![
                WatchTarget::recursive(workspace.clone()),
                WatchTarget::recursive(extension.clone()),
            ],
            DEFAULT_CAPACITY,
            Duration::from_secs(3600),
            false,
            None,
            Some(refusals.as_refusal()),
            vec![cache.clone()],
            PollConfig::PRODUCTION,
            BlindPollSeam::default(),
        );
        assert!(hub.wait_until_watching());

        std::os::unix::fs::symlink(&shared, extension.join("door")).unwrap();
        assert!(
            eventually(|| refusals.arms_of(&shared) >= 1),
            "a door inside the carved-out root is armed",
        );
        assert!(hub.tick_now(), "the arm is in place");
        refusals.forget_asks();

        let cursor = hub.drain(hub.subscribe()).cursor;
        assert!(hub.ensure_roots(&[WatchTarget::recursive(workspace)]));
        assert!(hub.tick_now(), "the declaration is applied");

        assert!(
            unwatched(&refusals, &shared),
            "the scope stopped walking the door and its watch was left standing: {:?}",
            refusals.calls(),
        );
        assert!(
            hub.materialize(cursor).rescan_required,
            "a registration was taken away, and on a backend that strips descendants with \
             it whatever lay beneath was taken and put back — a window nobody was told of",
        );
    }

    /// The point stream and the walk have to describe ONE file universe. A link named one
    /// thing onto a file named another resolves to a key the scan of the TARGET's root does
    /// list, and no walk of this root ever produces it — so delivering it reports a file
    /// from outside the workspace as drift inside it.
    #[cfg(unix)]
    #[test]
    fn a_point_event_on_a_role_mismatched_link_carries_nothing() {
        let (_dir, base) = resolved_tempdir();
        let outside = base.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let target = outside.join("Target.bsl");
        std::fs::write(&target, "Процедура П() КонецПроцедуры").unwrap();
        std::os::unix::fs::symlink(&target, base.join("Alias.txt")).unwrap();
        std::os::unix::fs::symlink(&target, base.join("Agreed.bsl")).unwrap();

        assert!(
            classify_path(&base.join("Alias.txt")).is_none(),
            "a link whose name and target disagree on role was taken into drift",
        );
        // The control, so this cannot read as "links are never taken".
        assert_eq!(
            classify_path(&base.join("Agreed.bsl")),
            Some((target, ChangeKind::MaybeChanged)),
            "a link both spellings agree about must be delivered, resolved",
        );
    }

    /// Every raise is its own window. Two in a row carry the same reason, so a shared
    /// counter left still would let a batch taken against the first still look current —
    /// and a sink already waiting on it would sleep out its whole timeout over a loss it
    /// has just been handed.
    #[test]
    fn a_second_window_moves_the_generation_a_sink_waits_on() {
        let mut acc = Accumulator::new(8);
        let id = acc.subscribe(None);

        acc.enter_rescan(false, DegradeReason::Rearmed);
        let taken = acc.materialize(id);
        let before = acc.generation;

        assert!(acc.enter_rescan_for_listeners(DegradeReason::Rearmed), "a second window opens");
        assert!(acc.generation > before, "a sink waiting on the generation was not woken");

        acc.acknowledge(&taken);
        assert!(
            acc.materialize(id).rescan_required,
            "the second window was cleared by an acknowledgement taken against the first",
        );
    }

    /// A declared root re-named to an equivalent spelling — another link to the same
    /// directory — leaves every door under it physically where it was. Judged on the
    /// dropped spelling alone a door goes with the alias, and nothing will name it again: a
    /// re-arm builds only from what is declared, and a link that merely stands there fires
    /// no event.
    ///
    /// Asked of the predicate rather than through a hub, because the spelling a door is
    /// recorded under is the backend's: FSEvents reports physical paths, so a door there is
    /// already recorded as `real/door` and the question never arises; inotify reports under
    /// the path it was given, which is where it does.
    #[cfg(unix)]
    #[test]
    fn a_door_is_in_scope_by_where_it_lies_not_only_by_how_it_is_spelled() {
        let (_shared_dir, shared) = resolved_tempdir();
        let (_dir, base) = resolved_tempdir();
        let real = base.join("real");
        std::fs::create_dir(&real).unwrap();
        let (first, second) = (base.join("first"), base.join("second"));
        std::os::unix::fs::symlink(&real, &first).unwrap();
        std::os::unix::fs::symlink(&real, &second).unwrap();
        std::os::unix::fs::symlink(&shared, real.join("door")).unwrap();

        let door =
            ArmedTarget::arming(WatchTarget::recursive(first.join("door")), ArmOrigin::Incidental);
        let scope =
            Scope::from_targets_for_test(&ResolvedTargets::here(vec![WatchTarget::recursive(
                second.clone(),
            )]));

        assert!(
            the_scope_still_reaches(&scope, &door),
            "the root was re-declared by an equivalent spelling and the door under it stops \
             counting as reached, though it stands exactly where it did",
        );
        // The control: a door under a root the declaration really dropped is not reached.
        let elsewhere =
            Scope::from_targets_for_test(&ResolvedTargets::here(vec![WatchTarget::recursive(
                base.join("nowhere"),
            )]));
        assert!(
            !the_scope_still_reaches(&elsewhere, &door),
            "a door no declared root leads to must not count as reached",
        );
    }

    /// A record carried onto the declaration's spelling still names a registration standing
    /// under the one it came from, and anything in the same pass may unwatch that one. On a
    /// backend without an unconditional defensive pass, only being marked as unwatched gets
    /// it armed under the name it now claims — otherwise the set names a tree nothing
    /// watches, and says so to every later declaration.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_record_carried_to_another_spelling_is_armed_under_the_one_it_now_names() {
        let (_dir, base) = resolved_tempdir();
        let (real_one, real_two) = (base.join("real1"), base.join("real2"));
        std::fs::create_dir(&real_one).unwrap();
        std::fs::create_dir(&real_two).unwrap();
        let root = base.join("root");
        std::os::unix::fs::symlink(&real_one, &root).unwrap();

        let refusals = RefusedWatches::none();
        let hub = WorkspaceChangeHub::start_targets_refusing(
            vec![WatchTarget::recursive(root.clone())],
            Duration::from_secs(3600),
            &refusals,
        );
        assert!(hub.wait_until_watching());

        // The root moves to another tree while a second spelling takes over the first.
        std::fs::remove_file(&root).unwrap();
        std::os::unix::fs::symlink(&real_two, &root).unwrap();
        let alias = base.join("alias");
        std::os::unix::fs::symlink(&real_one, &alias).unwrap();
        refusals.forget_asks();

        assert!(hub.ensure_roots(&[WatchTarget::recursive(root), WatchTarget::recursive(alias),]));
        assert!(
            refusals.arms_of(&real_one) >= 1,
            "the tree the surviving record names was left to nobody: {:?}",
            refusals.calls(),
        );
    }

    /// A record carried onto another spelling of the same directory leaves a registration
    /// standing under the one it came from. The backend is keyed by the path it was given,
    /// so that one has to go: left in place it holds the dropped alias for the life of the
    /// process, and a run of alias swaps piles up one registration per swap — and after the
    /// record has moved, nothing names the old one any more.
    #[cfg(unix)]
    #[test]
    fn an_alias_the_declaration_dropped_does_not_keep_its_registration() {
        let (_dir, base) = resolved_tempdir();
        let real = base.join("real");
        std::fs::create_dir(&real).unwrap();
        let (first, second) = (base.join("first"), base.join("second"));
        std::os::unix::fs::symlink(&real, &first).unwrap();
        std::os::unix::fs::symlink(&real, &second).unwrap();

        let refusals = RefusedWatches::none();
        let hub = WorkspaceChangeHub::start_targets_refusing(
            vec![WatchTarget::recursive(first)],
            Duration::from_secs(3600),
            &refusals,
        );
        assert!(hub.wait_until_watching());
        refusals.forget_asks();

        assert!(hub.ensure_roots(&[WatchTarget::recursive(second)]));
        assert!(hub.tick_now(), "the declaration is applied");

        let calls = refusals.calls();
        assert!(
            calls.iter().any(|(kind, _)| *kind == WatchCallKind::Disarm),
            "the alias the declaration dropped kept its registration: {calls:?}",
        );
    }

    /// A door whose target steps aside for a moment — a rebuild renaming a directory and
    /// putting it back — is not a door that has gone. Dropping its record there destroys the
    /// only thing able to re-point it: the link itself never changed, so no event will ever
    /// describe it again, and no declaration names it.
    #[cfg(unix)]
    #[test]
    fn a_door_whose_target_stepped_aside_survives_a_re_arm() {
        let (_shared_dir, shared) = resolved_tempdir();
        let slot = shared.join("current");
        std::fs::create_dir(&slot).unwrap();
        let (_dir, root) = resolved_tempdir();
        let (first, second) = (root.join("first"), root.join("second"));
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();

        let refusals = RefusedWatches::none();
        let hub = WorkspaceChangeHub::start_targets_refusing(
            vec![WatchTarget::recursive(first.clone())],
            Duration::from_secs(3600),
            &refusals,
        );
        assert!(hub.wait_until_watching());

        std::os::unix::fs::symlink(&slot, first.join("door")).unwrap();
        assert!(eventually(|| refusals.arms_of(&slot) >= 1), "the door is armed",);
        assert!(hub.tick_now(), "the arm is in place");

        // A declaration arrives while the target is away, and the target comes back.
        std::fs::rename(&slot, shared.join("previous")).unwrap();
        assert!(hub.ensure_roots(&[
            WatchTarget::recursive(first),
            WatchTarget::recursive(second.clone()),
        ]));
        std::fs::rename(shared.join("previous"), &slot).unwrap();
        refusals.forget_asks();

        // The record has to have survived, and the one observable of that is the only thing
        // a record is for: a declaration that stops reaching the door can still drop it.
        assert!(hub.ensure_roots(&[WatchTarget::recursive(second)]));
        assert!(
            unwatched(&refusals, &slot),
            "the record was thrown away while the target was away, so nothing was left able \
             to name the registration afterwards: {:?}",
            refusals.calls(),
        );
    }

    /// A cursor that arrives while blindness is being published is not a clean one. The
    /// standing blind set and the cursors live under two locks, taken in that order so
    /// neither path holds one while asking for the other, and a subscription can land in the
    /// gap — after the hub thread flagged everybody it could see, before this cursor
    /// existed. It is flagged after the fact, and alone: whoever was there already has the
    /// window.
    #[test]
    fn a_cursor_that_arrived_in_the_gap_is_flagged_alone() {
        let mut acc = Accumulator::new(8);
        let early = acc.subscribe(None);
        let late = acc.subscribe(None);

        acc.force_rescan(late, DegradeReason::RewatchFailed);

        assert!(acc.materialize(late).rescan_required, "the cursor that arrived in the gap");
        assert!(
            !acc.materialize(early).rescan_required,
            "nobody else is owed anything: the window, if there was one, found them",
        );
    }

    /// That nobody is here to be owed a new window says nothing about a reason recorded
    /// earlier. `health` reports the hub's condition to a status caller, and an unrelated
    /// operation that owes nothing must not answer for it.
    #[test]
    fn a_window_nobody_can_be_owed_does_not_erase_the_reason_before_it() {
        let mut acc = Accumulator::new(8);
        acc.enter_rescan(false, DegradeReason::RuntimeError);

        assert!(
            !acc.enter_rescan_for_listeners(DegradeReason::Rearmed),
            "with no cursor there is nobody to owe a window to",
        );
        assert_eq!(
            acc.health(),
            Health::Degraded(DegradeReason::RuntimeError),
            "the reason recorded before it was erased by an operation that owed nothing",
        );
    }

    /// A DECLARED target names an object too. A directory removed and recreated under one
    /// absolute path resolves identically, so a re-arm matching on the path alone carries
    /// the old record forward and leaves the backend watching what is gone — on the very
    /// pass the periodic check reached because it had already seen the object change.
    #[cfg(unix)]
    #[test]
    fn a_declared_directory_recreated_under_one_name_is_re_armed() {
        let (_dir, base) = resolved_tempdir();
        let root = base.join("root");
        std::fs::create_dir(&root).unwrap();

        let refusals = RefusedWatches::none();
        let hub = WorkspaceChangeHub::start_targets_refusing(
            vec![WatchTarget::recursive(root.clone())],
            Duration::from_secs(3600),
            &refusals,
        );
        assert!(hub.wait_until_watching());
        refusals.forget_asks();

        std::fs::rename(&root, base.join("previous")).unwrap();
        std::fs::create_dir(&root).unwrap();
        assert!(hub.tick_now(), "the periodic check reads the root");

        let calls = refusals.calls();
        assert!(
            calls.iter().any(|(kind, _)| *kind == WatchCallKind::Disarm)
                && calls.iter().any(|(kind, _)| *kind == WatchCallKind::Arm),
            "the watch stayed on the directory that is gone: {calls:?}",
        );
    }

    /// A check that reads one obstacle must not answer for another. The declared set being
    /// fully watched says nothing about a stream that was lost — and with no consumer there
    /// to acknowledge anything, the two would otherwise be closed together, erasing a loss
    /// nobody has read from the report that is the only place it appears.
    #[test]
    fn an_empty_blind_set_does_not_close_a_reason_it_never_read() {
        let (_dir, root) = resolved_tempdir();
        let hub = WorkspaceChangeHub::start_targets_with_period(
            vec![WatchTarget::recursive(root)],
            Duration::from_secs(3600),
        );
        assert!(hub.wait_until_watching());

        hub.ingest_for_test(Err(watch_backend::Error::generic("the stream is gone")));
        assert_eq!(hub.health(), Health::Degraded(DegradeReason::RuntimeError));

        assert!(hub.tick_now(), "the periodic check runs");
        assert_eq!(
            hub.health(),
            Health::Degraded(DegradeReason::RuntimeError),
            "a check that never read the lost stream closed the report of it",
        );
    }

    /// A `NotFound` on a nested spelling proves only that something on the way is missing.
    /// An ancestor whose target steps aside for a moment answers exactly that, and forgetting
    /// the record there destroys the only thing able to re-point the door once the way back
    /// opens — nothing else names it, and the link itself never changed.
    #[cfg(unix)]
    #[test]
    fn a_door_is_not_forgotten_because_the_way_to_it_was_briefly_shut() {
        let (_outer_dir, outer_target) = resolved_tempdir();
        let (_dir, root) = resolved_tempdir();
        let slot = root.join("slot");
        std::fs::rename(&outer_target, &slot).unwrap();
        let (_inner_dir, inner_target) = resolved_tempdir();

        let refusals = RefusedWatches::none();
        let hub = WorkspaceChangeHub::start_targets_refusing(
            vec![WatchTarget::recursive(root.clone())],
            Duration::from_secs(3600),
            &refusals,
        );
        assert!(hub.wait_until_watching());

        std::os::unix::fs::symlink(&slot, root.join("outer")).unwrap();
        std::os::unix::fs::symlink(&inner_target, slot.join("inner")).unwrap();
        assert!(
            eventually(|| refusals.arms_of(&inner_target) >= 1),
            "the door behind the outer link is armed",
        );
        assert!(hub.tick_now(), "the arm is in place");

        // The way to it is shut for a moment and opened again. Nothing about the door itself
        // changed, so nothing will ever describe it again.
        let aside = root.join("aside");
        std::fs::rename(&slot, &aside).unwrap();
        assert!(hub.tick_now(), "a check lands while the way is shut");
        std::fs::rename(&aside, &slot).unwrap();
        refusals.forget_asks();

        // Only a record can notice this: the door is re-pointed with no event to say so.
        let (_moved_dir, moved_to) = resolved_tempdir();
        std::fs::remove_file(slot.join("inner")).unwrap();
        std::os::unix::fs::symlink(&moved_to, slot.join("inner")).unwrap();
        assert!(hub.tick_now(), "the check reads the doors again");
        assert!(
            refusals.arms_of(&moved_to) >= 1,
            "the record was thrown away while the way to it was shut: {:?}",
            refusals.calls(),
        );
    }

    /// `RewatchFailed` has two producers, and the blind set is only one of them. A watch this
    /// module could not extend over a subtree an event revealed is a different obstacle, and
    /// a check that never read it must not close the only report of it.
    #[cfg(unix)]
    #[test]
    fn a_failed_arm_over_a_revealed_subtree_is_not_closed_by_the_blind_check() {
        let (_shared_dir, shared) = resolved_tempdir();
        let (_dir, root) = resolved_tempdir();

        let refusals = RefusedWatches::refusing(vec![shared.clone()]);
        let hub = WorkspaceChangeHub::start_targets_refusing(
            vec![WatchTarget::recursive(root.clone())],
            Duration::from_secs(3600),
            &refusals,
        );
        assert!(hub.wait_until_watching());

        std::os::unix::fs::symlink(&shared, root.join("door")).unwrap();
        assert!(
            eventually(|| { hub.health() == Health::Degraded(DegradeReason::RewatchFailed) }),
            "the arm over the revealed subtree failed and was reported",
        );

        assert!(hub.tick_now(), "the periodic check runs");
        assert_eq!(
            hub.health(),
            Health::Degraded(DegradeReason::RewatchFailed),
            "a check that read only the declared set closed the report of a subtree it \
             never looked at",
        );
    }

    /// A door that leads nowhere a watch can be placed — a dangling link, or one now
    /// pointing at a file — still holds the registration it was armed with, and that
    /// registration goes on delivering for a tree the door has stopped reaching. Every one
    /// of those events arrives spelled as though it were still inside the workspace.
    #[cfg(unix)]
    #[test]
    fn a_door_that_leads_nowhere_loses_the_registration_it_held() {
        let (_shared_dir, _dir, first, _second, shared, hub, refusals) = hub_with_a_door();
        let door = first.join("door");

        std::fs::remove_file(&door).unwrap();
        std::os::unix::fs::symlink(shared.join("never-was"), &door).unwrap();
        assert!(hub.tick_now(), "the periodic check reads the doors");

        // Named by the DOOR: the link no longer resolves, so that is the only key the
        // watcher was given and the only one it is logged under.
        assert!(
            unwatched(&refusals, &door),
            "the door leads nowhere and the watch it held on the old tree was left \
             standing: {:?}",
            refusals.calls(),
        );
    }

    /// A record names an OBJECT, not only a spelling. A directory removed and recreated
    /// under one name leaves the registration on the one that is gone while the door still
    /// reads as leading exactly where it did — and nothing else in the module would ever
    /// notice, because the link itself never changed and fires no event.
    #[cfg(unix)]
    #[test]
    fn a_door_whose_target_was_recreated_under_one_name_is_re_pointed() {
        let (_shared_dir, shared) = resolved_tempdir();
        let slot = shared.join("current");
        std::fs::create_dir(&slot).unwrap();
        let (_dir, root) = resolved_tempdir();

        let refusals = RefusedWatches::none();
        let hub = WorkspaceChangeHub::start_targets_refusing(
            vec![WatchTarget::recursive(root.clone())],
            Duration::from_secs(3600),
            &refusals,
        );
        assert!(hub.wait_until_watching());

        std::os::unix::fs::symlink(&slot, root.join("door")).unwrap();
        assert!(
            eventually(|| refusals.arms_of(&slot) >= 1),
            "the door is armed on the directory the slot holds now",
        );
        assert!(hub.tick_now(), "the arm is in place");

        // Same name, different directory — and the link is untouched, so nothing says so.
        std::fs::rename(&slot, shared.join("previous")).unwrap();
        std::fs::create_dir(&slot).unwrap();
        refusals.forget_asks();

        assert!(hub.tick_now(), "the periodic check reads the door");
        assert!(
            refusals.arms_of(&slot) >= 1,
            "the registration stayed on the directory that is gone: {:?}",
            refusals.calls(),
        );
    }

    /// A window raised before anyone subscribed is not INHERITED by whoever comes next: a
    /// cursor takes its debt from the blind set alone, never from the transient reason. The
    /// reason itself stands, because `health` reports the hub's condition to a status
    /// caller whether or not a consumer exists to be owed anything.
    #[test]
    fn a_window_raised_before_the_first_cursor_is_not_handed_to_it() {
        let mut acc = Accumulator::new(8);
        acc.enter_rescan(false, DegradeReason::RuntimeError);
        let id = acc.subscribe(None);
        assert!(
            !acc.materialize(id).rescan_required,
            "a consumer that arrived after the window was handed the window",
        );
    }

    /// A window nobody can be owed is a window that is over. With no cursor to acknowledge
    /// it, a reconcile raised before a full recovery would outlive that recovery and be
    /// handed to the first consumer to subscribe — for a window that ended before it
    /// arrived.
    #[cfg(unix)]
    #[test]
    fn a_recovery_with_nobody_listening_leaves_no_window_behind() {
        let (_dir, _a, b, hub, refusals) = partly_blind_hub();
        assert_eq!(
            hub.health(),
            Health::Degraded(DegradeReason::RewatchFailed),
            "the refused root is the obstacle the stand starts from",
        );

        refusals.allow(&b);
        assert!(hub.tick_now(), "the retry arms it");

        assert_eq!(hub.health(), Health::Healthy, "the obstacle is gone and so is the window");
        let newcomer = hub.subscribe();
        assert!(
            !hub.materialize(newcomer).rescan_required,
            "a consumer that arrived after the recovery inherited the window it closed",
        );
    }

    /// A door is reached only through its own spelling, so once the link is gone nothing
    /// will ever deliver an event under it again — and the registration it left behind is
    /// one only the periodic check can still name. Waiting for a declaration to arrive
    /// leaves it standing indefinitely, and every door created and removed since adds
    /// another.
    #[cfg(unix)]
    #[test]
    fn a_door_removed_from_disk_is_dropped_by_the_periodic_check() {
        let (_shared_dir, _dir, first, _second, _shared, hub, refusals) = hub_with_a_door();
        let door = first.join("door");

        std::fs::remove_file(&door).unwrap();
        assert!(hub.tick_now(), "the periodic check runs");

        // Named by the DOOR, not by the tree it led to: the spelling no longer resolves, so
        // that is the only key the watcher was given and the only one it is logged under.
        assert!(
            unwatched(&refusals, &door),
            "the door is gone from disk and its watch was left standing, with nothing able \
             to name it again: {:?}",
            refusals.calls(),
        );
    }

    /// A declared root that is itself a link is re-pointed the same way a door is, and an
    /// event describes it long before the periodic check re-reads its fingerprint. The
    /// event branch leaves it alone all the same: re-pointing a declared target is the
    /// check's work and it does the whole of it — the old registration dropped before the
    /// new one is placed, the record corrected, the defensive pass, the debt — where doing
    /// half of it from an event leaves a door's record beside a declared one that still
    /// names the tree it used to reach, and the check then pays for the swap a second time.
    /// What waiting costs is bounded by the period, which is the bound this module already
    /// accepts for a root re-pointed in place.
    #[cfg(unix)]
    #[test]
    fn a_declared_link_re_pointed_at_runtime_is_left_to_the_periodic_check() {
        let (_old_dir, old) = resolved_tempdir();
        let (_new_dir, new) = resolved_tempdir();
        std::fs::write(new.join("Moved.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        let (_dir, workspace) = resolved_tempdir();
        let extension = workspace.join("ext");
        std::os::unix::fs::symlink(&old, &extension).unwrap();

        let refusals = RefusedWatches::none();
        let hub = WorkspaceChangeHub::start_targets_refusing(
            vec![
                WatchTarget::recursive(workspace.clone()),
                WatchTarget::recursive(extension.clone()),
            ],
            Duration::from_secs(3600),
            &refusals,
        );
        assert!(hub.wait_until_watching());
        let mut cursor = hub.subscribe();
        refusals.forget_asks();

        std::fs::remove_file(&extension).unwrap();
        std::os::unix::fs::symlink(&new, &extension).unwrap();
        assert!(
            eventually(|| {
                let batch = hub.drain(cursor);
                cursor = batch.cursor;
                batch.entries.iter().any(|entry| entry.raw.to_string_lossy().contains("Moved"))
            }),
            "the hub saw the re-pointed root",
        );
        assert!(hub.tick_now(), "and handled the message carrying it");

        // ONE unwatch over the whole window: the event left the spelling alone and the
        // check re-pointed it once. Two is the event branch having done half the work and
        // the check having paid for the swap all over again.
        //
        // Counted on the unwatches and not on the arms, because how many arms a re-point
        // costs is platform-dependent by design here: off macOS the defensive pass arms
        // every kept target again after the unwatches, so a two-target declaration is three
        // arms for one re-point. The unwatch count is one on every backend.
        let calls = refusals.calls();
        assert_eq!(
            calls.iter().filter(|(kind, _)| *kind == WatchCallKind::Disarm).count(),
            1,
            "one re-point is one unwatch: {calls:?}",
        );
        let first_arm = calls.iter().position(|(kind, _)| *kind == WatchCallKind::Arm);
        let first_drop = calls.iter().position(|(kind, _)| *kind == WatchCallKind::Disarm);
        assert!(
            matches!((first_drop, first_arm), (Some(drop), Some(arm)) if drop < arm),
            "the old registration was left standing under the same spelling: {calls:?}",
        );
    }

    /// Whether the tree a door now leads to happens to be watched already says nothing about
    /// the registration the door used to hold. Deciding the arm first and the replacement
    /// second lets a door re-pointed INTO a covered tree keep its old registration on the
    /// outside one, which no event and no pass would ever name again.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_door_re_pointed_into_a_covered_tree_still_drops_what_it_held() {
        let (_shared_dir, _dir, first, _second, _shared, hub, refusals) = hub_with_a_door();
        let inside = first.join("inside");
        std::fs::create_dir(&inside).unwrap();
        let door = first.join("door");
        let cursor = hub.drain(hub.subscribe()).cursor;
        assert!(!hub.materialize(cursor).rescan_required, "the stand starts level");

        std::fs::remove_file(&door).unwrap();
        std::os::unix::fs::symlink(&inside, &door).unwrap();
        // No tick as a barrier: the periodic check re-points a moved door itself, and its
        // own debt would stand in for the one this stand is about.
        assert!(
            eventually(|| unwatched(&refusals, &inside)),
            "the door now leads inside the watched tree, and the watch it held on the tree \
             outside was left standing: {:?}",
            refusals.calls(),
        );
        // And the window that unwatch cost is owed. Whether a NEW watch is worth placing is
        // a later question — here the answer is no, because the tree is already covered —
        // and the debt must not ride on it.
        assert!(
            eventually(|| hub.materialize(cursor).rescan_required),
            "the unwatch restarted the stream and nobody was told",
        );
    }

    /// A replacement whose new arm fails has already dropped the old registration, and the
    /// record is what is left to try again from. Nothing else can: no declaration names a
    /// door, and a link that merely stands there fires no event — so a record thrown away on
    /// a transient refusal costs the subtree behind the door for the life of the daemon.
    /// Kept, it is stale by design, and staleness is exactly what the periodic check reads
    /// to know there is something to re-point.
    #[cfg(unix)]
    #[test]
    fn a_door_whose_replacement_failed_is_tried_again() {
        let (_shared_dir, _dir, first, _second, _shared, hub, refusals) = hub_with_a_door();
        let (_new_dir, moved_to) = resolved_tempdir();
        std::fs::write(moved_to.join("Moved.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        let door = first.join("door");

        refusals.refuse(&moved_to);
        std::fs::remove_file(&door).unwrap();
        std::os::unix::fs::symlink(&moved_to, &door).unwrap();
        assert!(
            eventually(|| refusals.arms_of(&moved_to) >= 1),
            "the hub tried to arm the door where it leads now, and was refused",
        );
        assert!(hub.tick_now(), "the attempt is over");

        refusals.allow(&moved_to);
        refusals.forget_asks();
        assert!(hub.tick_now(), "the periodic check tries again");

        assert!(
            refusals.arms_of(&moved_to) >= 1,
            "the obstacle cleared and nothing tried the door again: {:?}",
            refusals.calls(),
        );
    }

    /// A DECLARED spelling re-pointed at another directory is a retarget, not an addition,
    /// and the old registration has to go before the new one is taken. The kernel keys a
    /// watch by inode, so the same path over a new target takes a new descriptor while
    /// `notify` keys its map by path and forgets the old one — after which nothing can name
    /// it. Arming additions before removals is for a subtree that is in BOTH sets; the tree
    /// a retarget left is in neither.
    #[cfg(unix)]
    #[test]
    fn a_declared_retarget_drops_the_registration_it_replaces() {
        let (_dir, base) = resolved_tempdir();
        let (old, new) = (base.join("old"), base.join("new"));
        std::fs::create_dir(&old).unwrap();
        std::fs::create_dir(&new).unwrap();
        let root = base.join("root");
        std::os::unix::fs::symlink(&old, &root).unwrap();

        let refusals = RefusedWatches::none();
        let hub = WorkspaceChangeHub::start_targets_refusing(
            vec![WatchTarget::recursive(root.clone())],
            Duration::from_secs(3600),
            &refusals,
        );
        assert!(hub.wait_until_watching());
        refusals.forget_asks();

        std::fs::remove_file(&root).unwrap();
        std::os::unix::fs::symlink(&new, &root).unwrap();
        assert!(hub.tick_now(), "the periodic check sees the retarget");

        let calls = refusals.calls();
        let first_arm = calls.iter().position(|(kind, _)| *kind == WatchCallKind::Arm);
        let first_drop = calls.iter().position(|(kind, _)| *kind == WatchCallKind::Disarm);
        assert!(
            matches!((first_drop, first_arm), (Some(drop), Some(arm)) if drop < arm),
            "the root was armed on its new target before the watch on the old one was \
             dropped, so nothing can name that one again: {calls:?}",
        );
        assert_eq!(
            calls.iter().filter(|(kind, _)| *kind == WatchCallKind::Disarm).count(),
            1,
            "one retarget is one unwatch: a second, after the new registration is in place, \
             takes away exactly what the first made room for: {calls:?}",
        );
    }

    /// The restore that follows a dropped door answers a failure the way the same pass does
    /// in a re-arm: by DROPPING the record. A record is read as "already covered", so one
    /// left over a watch that may be gone keeps the blind set silent and the retry away for
    /// ever — the hub would call itself healthy over a declared root nothing watches.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn a_root_lost_while_restoring_it_is_reported_and_retried() {
        let (_shared_dir, shared) = resolved_tempdir();
        std::fs::write(shared.join("Shared.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        let (_dir, workspace) = resolved_tempdir();
        let cache = workspace.join("cache");
        let extension = cache.join("ext");
        std::fs::create_dir_all(&extension).unwrap();

        let refusals = RefusedWatches::none();
        let hub = WorkspaceChangeHub::start_seamed(
            vec![
                WatchTarget::recursive(workspace.clone()),
                WatchTarget::recursive(extension.clone()),
            ],
            DEFAULT_CAPACITY,
            Duration::from_secs(3600),
            false,
            None,
            Some(refusals.as_refusal()),
            vec![cache.clone()],
            PollConfig::PRODUCTION,
            BlindPollSeam::default(),
        );
        assert!(hub.wait_until_watching());

        std::os::unix::fs::symlink(&shared, extension.join("door")).unwrap();
        assert!(
            eventually(|| refusals.arms_of(&shared) >= 1),
            "a door inside the carved-out root is armed",
        );
        assert!(hub.tick_now(), "the arm is in place");

        // The restore of the workspace root fails, so its record must not survive — and the
        // declaration that caused it is answered "not covered", not acknowledged.
        refusals.refuse(&workspace);
        assert!(
            !hub.ensure_roots(&[WatchTarget::recursive(workspace.clone())]),
            "a declaration whose root was lost while restoring it is not covered",
        );
        assert!(hub.tick_now(), "the declaration is applied");
        assert_eq!(
            hub.health(),
            Health::Degraded(DegradeReason::RewatchFailed),
            "a root nothing watches is not health",
        );

        refusals.allow(&workspace);
        refusals.forget_asks();
        assert!(hub.tick_now(), "the periodic check retries it");
        assert!(
            refusals.arms_of(&workspace) >= 1,
            "the root was never tried again: {:?}",
            refusals.calls(),
        );
    }

    /// A door whose link is re-pointed is a registration on a tree its spelling no longer
    /// reaches, and arming again does not replace it: inotify keys a watch by inode, so the
    /// same path over a new target takes a new descriptor while `notify` keys its own map
    /// by path and forgets the old one — unremovable by anything afterwards.
    #[cfg(unix)]
    #[test]
    fn a_retargeted_door_drops_the_registration_it_replaces() {
        let (_shared_dir, _dir, first, _second, _old, hub, refusals) = hub_with_a_door();
        let (_new_dir, moved_to) = resolved_tempdir();
        std::fs::write(moved_to.join("Moved.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        let door = first.join("door");

        std::fs::remove_file(&door).unwrap();
        std::os::unix::fs::symlink(&moved_to, &door).unwrap();
        assert!(
            eventually(|| refusals.arms_of(&moved_to) >= 1),
            "the retargeted door is armed where it leads now",
        );
        assert!(hub.tick_now(), "the arm is in place");

        // Asserted on the ORDER, because the seam keys a call by where the path resolved
        // when it was made: by the time the old registration is dropped the link already
        // points elsewhere, so both ends of the replacement are logged under the new tree.
        // What distinguishes a replacement from a second registration is that the drop
        // comes first.
        let calls = refusals.calls();
        let first_arm = calls.iter().position(|(kind, _)| *kind == WatchCallKind::Arm);
        let first_drop = calls.iter().position(|(kind, _)| *kind == WatchCallKind::Disarm);
        assert!(
            matches!((first_drop, first_arm), (Some(drop), Some(arm)) if drop < arm),
            "the registration on the tree the door used to reach was left standing, and \
             nothing can name it again: {calls:?}",
        );
    }

    /// A door re-armed after it was retargeted has to leave a record of where it leads NOW.
    /// The only reader of that half is the re-arm's own decision about what to drop, so a
    /// record left on the old resolution inverts exactly the decision it exists for: the
    /// watch the declaration still reaches is dropped, and nothing can arm it again.
    #[cfg(unix)]
    #[test]
    fn a_door_re_armed_after_a_retarget_records_where_it_leads_now() {
        let (_shared_dir, _dir, first, second, _old, hub, refusals) = hub_with_a_door();
        let (_new_dir, moved_to) = resolved_tempdir();
        std::fs::write(moved_to.join("Moved.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        let door = first.join("door");

        std::fs::remove_file(&door).unwrap();
        std::os::unix::fs::symlink(&moved_to, &door).unwrap();
        assert!(
            eventually(|| refusals.arms_of(&moved_to) >= 1),
            "the retargeted door is armed where it leads now",
        );
        assert!(hub.tick_now(), "the arm is in place");
        refusals.forget_asks();

        assert!(hub.ensure_roots(&[WatchTarget::recursive(first), WatchTarget::recursive(second),]));
        assert!(
            !unwatched(&refusals, &moved_to),
            "the declaration still leads to the door and the door still leads to the tree, \
             yet the watch was dropped: {:?}",
            refusals.calls(),
        );
    }

    /// A watch re-pointed before any consumer exists has taken nothing from anyone. A debt
    /// raised over an empty cursor set is one nobody can acknowledge: it leaves the hub
    /// calling itself degraded for the rest of its life, and hands the first subscriber a
    /// full reconcile for a window it was never inside.
    #[test]
    fn a_re_arm_nobody_was_listening_to_owes_nothing() {
        let (_dir, root) = resolved_tempdir();
        let (_other, second) = resolved_tempdir();
        let hub = WorkspaceChangeHub::start_targets_with_period(
            vec![WatchTarget::recursive(root.clone())],
            Duration::from_secs(3600),
        );
        assert!(hub.wait_until_watching());

        assert!(hub.ensure_roots(&[WatchTarget::recursive(root), WatchTarget::recursive(second),]));

        assert_eq!(hub.health(), Health::Healthy, "a debt nobody can acknowledge is not health");
        let newcomer = hub.subscribe();
        assert!(
            !hub.materialize(newcomer).rescan_required,
            "a consumer that arrived after the swap inherited a reconcile for it",
        );
    }

    /// The role has to hold for BOTH spellings. A link named one thing onto a file named
    /// another resolves to a key the walk of the TARGET's root does list — and this walk was
    /// never entitled to reach it, so handing it over would register a file from outside
    /// the workspace as drift inside it.
    #[cfg(unix)]
    #[test]
    fn a_link_whose_two_spellings_disagree_on_role_is_not_handed_over() {
        let (_dir, base) = resolved_tempdir();
        let outside = base.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let target = outside.join("Target.bsl");
        std::fs::write(&target, "Процедура П() КонецПроцедуры").unwrap();
        let incoming = base.join("incoming");
        std::fs::create_dir_all(&incoming).unwrap();
        std::os::unix::fs::symlink(&target, incoming.join("Alias.txt")).unwrap();
        std::os::unix::fs::symlink(&target, incoming.join("Agreed.bsl")).unwrap();

        let mut records = Vec::new();
        collect_subtree(&incoming, &mut records);
        let keys: Vec<&PathBuf> = records.iter().map(|(canonical, _, _)| canonical).collect();

        assert_eq!(
            keys.len(),
            1,
            "a link whose name and target disagree on role was handed over: {keys:?}",
        );
        // The control: a link the walk WOULD take is still taken, resolved.
        assert_eq!(keys[0], &target, "a link both spellings agree about must be delivered");
    }

    /// Two doors into ONE tree are two registrations, and the set has to name both. The
    /// second lies under neither the first's spelling nor any declared root, so nothing
    /// else would ever hand it to `unwatch` — and a record kept only for the first would
    /// leave its twin watching a tree no topology declares, for the life of the daemon.
    #[cfg(unix)]
    #[test]
    fn every_watch_armed_by_an_event_is_named_by_the_set() {
        let (_shared_dir, _dir, first, second, shared, hub, refusals) = hub_with_a_door();

        std::os::unix::fs::symlink(&shared, first.join("other-door")).unwrap();
        assert!(
            eventually(|| refusals.arms_of(&shared) >= 1),
            "the second door into the same tree is armed too",
        );
        assert!(hub.tick_now(), "the arm is in place");
        refusals.forget_asks();

        assert!(hub.ensure_roots(&[WatchTarget::recursive(second)]));

        let key = shared.canonicalize().unwrap();
        let dropped = refusals
            .calls()
            .iter()
            .filter(|(kind, path)| *kind == WatchCallKind::Disarm && *path == key)
            .count();
        assert_eq!(
            dropped,
            2,
            "both registrations into the tree had to be dropped: {:?}",
            refusals.calls(),
        );
    }

    /// A door whose spelling the declaration takes over is the declaration's — but only
    /// once the declaration actually HOLDS it. An arm that failed placed nothing, and a
    /// record dropped on the strength of the intention leaves the old registration standing
    /// with nothing able to name it again.
    #[cfg(unix)]
    #[test]
    fn a_door_whose_promotion_failed_keeps_the_record_that_can_drop_it() {
        let (_shared_dir, _dir, first, second, shared, hub, refusals) = hub_with_a_door();
        let door = first.join("door");

        refusals.refuse(&door);
        assert!(
            !hub.ensure_roots(&[
                WatchTarget::recursive(first),
                WatchTarget::recursive(door.clone()),
            ]),
            "a declared root that will not arm is not full coverage",
        );
        refusals.allow(&door);
        refusals.forget_asks();

        assert!(hub.ensure_roots(&[WatchTarget::recursive(second)]));
        assert!(
            unwatched(&refusals, &shared),
            "the declaration never took the door's watch, and the record that could drop \
             it was thrown away anyway: {:?}",
            refusals.calls(),
        );
    }

    /// A door removed from disk keeps a spelling that still reads as inside the scope while
    /// the registration it placed hangs over a tree nothing will walk again. Deciding on
    /// the spelling alone is how such a watch survives every re-arm.
    #[cfg(unix)]
    #[test]
    fn a_door_that_is_gone_is_dropped_even_though_its_spelling_is_in_scope() {
        let (_shared_dir, _dir, first, second, _shared, hub, refusals) = hub_with_a_door();
        let door = first.join("door");

        std::fs::remove_file(&door).unwrap();
        refusals.forget_asks();

        assert!(hub.ensure_roots(&[WatchTarget::recursive(first), WatchTarget::recursive(second),]));
        assert!(
            unwatched(&refusals, &door),
            "the door is gone and its watch was kept because the spelling still reads as \
             inside the scope: {:?}",
            refusals.calls(),
        );
    }

    /// The defensive pass exists on backends where a recursive unwatch strips descendants,
    /// and a door that fails it is KEPT. Unlike a declared target — which the blind set
    /// reports and the retry puts back — a door is reached by neither, so its record is the
    /// only handle anything has on the registration; the pass is defensive, so the watch it
    /// names may well still stand, and dropping the record would leave it unnameable.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn a_door_that_fails_the_defensive_pass_keeps_the_record_that_can_drop_it() {
        let (_shared_dir, _dir, first, second, shared, hub, refusals) = hub_with_a_door();

        refusals.refuse(&shared);
        assert!(hub.ensure_roots(&[
            WatchTarget::recursive(first),
            WatchTarget::recursive(second.clone()),
        ]));
        refusals.allow(&shared);
        refusals.forget_asks();

        assert!(hub.ensure_roots(&[WatchTarget::recursive(second)]));
        assert!(
            unwatched(&refusals, &shared),
            "a defensive arm that failed threw away the only record that could drop the \
             watch: {:?}",
            refusals.calls(),
        );
    }

    /// And it must NOT go while the declaration still reaches it. No declaration names such
    /// a watch, so a re-arm cannot put it back, and nothing will reveal the door a second
    /// time — a symlink that merely stands there fires no event. Taking it away with the
    /// declared targets is the trade the obvious fix for the leak makes: coverage lost for
    /// coverage leaked, which is the worse half.
    #[cfg(unix)]
    #[test]
    fn a_watch_armed_by_an_event_survives_a_re_arm_that_still_reaches_it() {
        let (_shared_dir, _dir, first, second, shared, hub, refusals) = hub_with_a_door();

        assert!(hub.ensure_roots(&[WatchTarget::recursive(first), WatchTarget::recursive(second),]));

        assert!(
            !unwatched(&refusals, &shared),
            "a declaration that still leads to the door took its watch away, and nothing \
             will ever place it again: {:?}",
            refusals.calls(),
        );
    }

    /// On FSEvents an arm is a whole-stream swap: the running stream is stopped and a new
    /// one started from "now", so every change anywhere in the watched tree during the swap
    /// is dropped and never reported again. The arm SUCCEEDS, which is why nothing else
    /// here says a word about it — the blind set reports the opposite case, and a consumer
    /// that is never told cannot know to go looking.
    #[cfg(target_os = "macos")]
    #[test]
    fn arming_a_watch_over_a_revealed_subtree_owes_the_window_it_cost() {
        let (_shared_dir, shared) = resolved_tempdir();
        let (_dir, root) = resolved_tempdir();
        let hub = WorkspaceChangeHub::start_targets_with_period(
            vec![WatchTarget::recursive(root.clone())],
            Duration::from_secs(3600),
        );
        assert!(hub.wait_until_watching());
        let cursor = hub.drain(hub.subscribe()).cursor;
        assert!(!hub.materialize(cursor).rescan_required, "the stand starts level");

        std::os::unix::fs::symlink(&shared, root.join("door")).unwrap();

        assert!(
            eventually(|| hub.materialize(cursor).rescan_required),
            "the stream was restarted to reach the linked subtree, and the window that \
             cost is owed to every consumer",
        );
    }

    /// A target that does not exist YET — a declared root created later — cannot be
    /// canonicalised, and the raw spelling left over is not the spelling its recursive
    /// ancestor is remembered by once a link sits above them both. Compared that way the
    /// ancestor does not contain it, so it is armed on its own, fails on a path that is
    /// not there, and the whole set reports itself uncovered — over a subtree the
    /// ancestor's recursive watch is in fact already following.
    ///
    /// The second half is the control that keeps this from reading as "anything missing
    /// is absorbed": the resolution is real, so a missing path behind a link that leaves
    /// the root lands outside it and stays a target of its own.
    #[cfg(unix)]
    #[test]
    fn a_target_that_does_not_exist_yet_is_still_placed_against_its_ancestor() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let real = base.join("real");
        let elsewhere = base.join("elsewhere");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        std::os::unix::fs::symlink(&elsewhere, real.join("out")).unwrap();

        let inside = link.join("later").join("ext");
        let kept = dedup_targets(vec![
            WatchTarget::recursive(link.clone()),
            WatchTarget::recursive(inside),
        ]);
        assert_eq!(
            kept.iter().map(|(t, _)| t.path.clone()).collect::<Vec<_>>(),
            vec![link.clone()],
            "a root the ancestor's recursive watch covers was armed separately",
        );

        let out_of_the_root = link.join("out").join("ext");
        let kept = dedup_targets(vec![
            WatchTarget::recursive(link.clone()),
            WatchTarget::recursive(out_of_the_root.clone()),
        ]);
        let mut placed: Vec<PathBuf> = kept.iter().map(|(t, _)| t.path.clone()).collect();
        placed.sort();
        let mut expected = vec![link, out_of_the_root];
        expected.sort();
        assert_eq!(
            placed, expected,
            "a missing path that resolves OUT of the root is not covered by it",
        );
    }

    /// Nested targets collapse under a recursive ancestor so a subtree is never
    /// double-watched (which some backends would report as duplicate events),
    /// regardless of input order — while a NON-recursive ancestor absorbs nothing
    /// (it covers only direct children), and a recursive duplicate of the same
    /// path wins over a non-recursive one.
    #[test]
    fn dedup_targets_drops_subtrees_of_recursive_ancestors_only() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let parent = dir.path().join("parent");
        let child = parent.join("sub");
        let sibling = dir.path().join("sibling");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        let r = |p: &PathBuf| WatchTarget::recursive(p.clone());
        let nr = |p: &PathBuf| WatchTarget { path: p.clone(), recursive: false };
        let kept_paths = |targets: Vec<WatchTarget>| -> Vec<(PathBuf, bool)> {
            dedup_targets(targets).into_iter().map(|(t, _)| (t.path, t.recursive)).collect()
        };

        let kept = kept_paths(vec![r(&parent), r(&child), r(&sibling)]);
        assert!(kept.contains(&(parent.clone(), true)), "the ancestor is kept");
        assert!(kept.contains(&(sibling.clone(), true)), "a disjoint root is kept");
        assert!(!kept.iter().any(|(p, _)| p == &child), "a nested root is dropped");

        // Order-independent: the child listed first is still dropped.
        assert_eq!(kept_paths(vec![r(&child), r(&parent)]), vec![(parent.clone(), true)]);

        // A non-recursive ancestor does not absorb a recursive descendant.
        let kept = kept_paths(vec![nr(&parent), r(&child)]);
        assert!(kept.contains(&(parent.clone(), false)));
        assert!(kept.contains(&(child.clone(), true)), "non-recursive parent covers no subtree");

        // Same path, both modes: the recursive registration wins.
        assert_eq!(kept_paths(vec![nr(&parent), r(&parent)]), vec![(parent.clone(), true)]);
    }

    #[test]
    fn watch_targets_and_scope_record_edt_sibling_project_manifest_changes() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("erp_cf/src/Configuration")).unwrap();
        std::fs::write(
            root.join("erp_cf/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>ERP</name></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::create_dir_all(root.join("erp_cfe_patch/DT-INF")).unwrap();
        std::fs::create_dir_all(root.join("erp_cfe_patch/src/Configuration")).unwrap();
        let pmf = root.join("erp_cfe_patch/DT-INF/PROJECT.PMF");
        std::fs::write(&pmf, "Base-Project: erp_cf\n").unwrap();
        std::fs::write(
            root.join("erp_cfe_patch/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Fix</name><objectBelonging>Adopted</objectBelonging></mdclass:Configuration>"#,
        )
        .unwrap();

        let p = project_model::Project::new(root).unwrap();
        assert_eq!(p.extension_paths().len(), 1);
        let hub = WorkspaceChangeHub::start_targets(watch_targets_for(root, &p.source_roots()));
        let cursor = hub.subscribe();
        std::fs::write(&pmf, "Base-Project: other\n").unwrap();
        hub.ingest_for_test(change_event(EventKind::Modify(ModifyKind::Any), pmf));
        let drained = hub.drain(cursor);
        assert!(
            !drained.entries.is_empty(),
            "modifying sibling DT-INF/PROJECT.PMF must emit a change entry for MCP consumers"
        );
        assert!(project_model::Project::new(root).unwrap().extension_paths().is_empty());

        // A stray bsl-analyzer.toml inside sibling DT-INF/ must NOT be recorded as workspace config.
        // Filter by path so a delayed native watcher event for the PROJECT.PMF write above cannot
        // make this check fail spuriously.
        let nested_cfg = root.join("erp_cfe_patch/DT-INF/bsl-analyzer.toml");
        std::fs::write(&nested_cfg, "").unwrap();
        let nested_canon = nested_cfg.canonicalize().unwrap();
        hub.ingest_for_test(change_event(EventKind::Modify(ModifyKind::Any), nested_cfg.clone()));
        let nested_drained = hub.drain(cursor);
        assert!(
            !nested_drained
                .entries
                .iter()
                .any(|e| e.raw == nested_cfg || e.canonical == nested_canon),
            "sibling DT-INF/ must only accept PROJECT.PMF, not workspace config names: {:?}",
            nested_drained.entries
        );

        // Creating DT-INF/PROJECT.PMF inside a sibling that lacked DT-INF at hub startup is recorded.
        let dir2 = stdx::test_temp::tempdir().unwrap();
        let root2 = dir2.path();
        std::fs::create_dir_all(root2.join("erp_cf/src/Configuration")).unwrap();
        std::fs::write(
            root2.join("erp_cf/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>ERP</name></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::create_dir_all(root2.join("erp_cfe_new/src/Configuration")).unwrap();
        std::fs::write(
            root2.join("erp_cfe_new/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>New</name><objectBelonging>Adopted</objectBelonging></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::write(root2.join("bsl-analyzer.toml"), "[source]\nroot = \"erp_cf\"\n").unwrap();
        let p2 = project_model::Project::new(root2).unwrap();
        let hub2 = WorkspaceChangeHub::start_targets(watch_targets_for(root2, &p2.source_roots()));
        assert!(hub2.wait_until_watching(), "hub2 must arm cleanly on existing sibling dirs");
        let cursor2 = hub2.subscribe();
        std::fs::create_dir_all(root2.join("erp_cfe_new/DT-INF")).unwrap();
        let pmf2 = root2.join("erp_cfe_new/DT-INF/PROJECT.PMF");
        std::fs::write(&pmf2, "Base-Project: erp_cf\n").unwrap();
        let mut saw_pmf2 = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let drained = hub2.drain(cursor2);
            if !drained.entries.is_empty() || drained.rescan_required {
                saw_pmf2 = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(
            saw_pmf2,
            "creating DT-INF/PROJECT.PMF in an existing sibling must arrive through the real OS watcher"
        );
        assert_eq!(project_model::Project::new(root2).unwrap().extension_paths().len(), 1);

        // A brand-new sibling EDT project moved into the workspace after hub startup triggers
        // a recorded change when the OS delivers only the top-level Create(Folder) event.
        let staging = stdx::test_temp::tempdir().unwrap();
        let staged_brand_new = staging.path().join("brand_new_ext");
        std::fs::create_dir_all(staged_brand_new.join("DT-INF")).unwrap();
        std::fs::create_dir_all(staged_brand_new.join("src/Configuration")).unwrap();
        std::fs::write(staged_brand_new.join("DT-INF/PROJECT.PMF"), "Base-Project: erp_cf\n")
            .unwrap();
        std::fs::write(
            staged_brand_new.join("src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>BrandNew</name><objectBelonging>Adopted</objectBelonging></mdclass:Configuration>"#,
        )
        .unwrap();
        let cursor_brand_new = hub2.subscribe();
        let brand_new_dest = root2.join("brand_new_ext");
        std::fs::rename(&staged_brand_new, &brand_new_dest).unwrap();
        hub2.ingest_for_test(change_event(
            EventKind::Create(watch_backend::event::CreateKind::Folder),
            brand_new_dest,
        ));
        let drained_brand_new = hub2.drain(cursor_brand_new);
        assert!(
            !drained_brand_new.entries.is_empty() || drained_brand_new.rescan_required,
            "moving a brand-new sibling EDT project into workspace must record a hub change"
        );
        assert_eq!(project_model::Project::new(root2).unwrap().extension_paths().len(), 2);

        // Polling fallback also discovers a newly created sibling DT-INF/PROJECT.PMF
        // without needing the target list to be re-declared first.
        let dir3 = stdx::test_temp::tempdir().unwrap();
        let root3 = dir3.path();
        std::fs::create_dir_all(root3.join("erp_cf/src/Configuration")).unwrap();
        std::fs::write(
            root3.join("erp_cf/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>ERP</name></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::create_dir_all(root3.join("erp_cfe_new/src/Configuration")).unwrap();
        std::fs::write(
            root3.join("erp_cfe_new/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>New</name><objectBelonging>Adopted</objectBelonging></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::write(root3.join("bsl-analyzer.toml"), "[source]\nroot = \"erp_cf\"\n").unwrap();
        let p3 = project_model::Project::new(root3).unwrap();
        let t3 = ResolvedTargets::here(watch_targets_for(root3, &p3.source_roots()));
        let s3 = Scope::from_targets_for_test(&t3);
        let mut poller = Poller::default();
        poller.poll(t3.as_slice(), &s3, u64::MAX, true);
        std::fs::create_dir_all(root3.join("erp_cfe_new/DT-INF")).unwrap();
        let pmf3 = root3.join("erp_cfe_new/DT-INF/PROJECT.PMF");
        std::fs::write(&pmf3, "Base-Project: erp_cf\n").unwrap();
        let polled = poller.poll(t3.as_slice(), &s3, u64::MAX, false);
        assert!(
            polled.iter().any(|(_, raw, _)| raw == &pmf3),
            "polling fallback must detect newly created DT-INF/PROJECT.PMF: {polled:?}"
        );

        // Reverse order in polling fallback: PMF exists first, then `src/Configuration/Configuration.mdo` appears.
        let dir3b = stdx::test_temp::tempdir().unwrap();
        let root3b = dir3b.path();
        std::fs::create_dir_all(root3b.join("erp_cf/src/Configuration")).unwrap();
        std::fs::write(
            root3b.join("erp_cf/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>ERP</name></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::create_dir_all(root3b.join("erp_cfe_new/DT-INF")).unwrap();
        std::fs::write(root3b.join("erp_cfe_new/DT-INF/PROJECT.PMF"), "Base-Project: erp_cf\n")
            .unwrap();
        std::fs::write(root3b.join("bsl-analyzer.toml"), "[source]\nroot = \"erp_cf\"\n").unwrap();
        let p3b = project_model::Project::new(root3b).unwrap();
        let t3b = ResolvedTargets::here(watch_targets_for(root3b, &p3b.source_roots()));
        let s3b = Scope::from_targets_for_test(&t3b);
        let mut poller3b = Poller::default();
        poller3b.poll(t3b.as_slice(), &s3b, u64::MAX, true);
        let new_mdo = root3b.join("erp_cfe_new/src/Configuration/Configuration.mdo");
        std::fs::create_dir_all(new_mdo.parent().unwrap()).unwrap();
        std::fs::write(
            &new_mdo,
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>New</name><objectBelonging>Adopted</objectBelonging></mdclass:Configuration>"#,
        )
        .unwrap();
        let polled3b = poller3b.poll(t3b.as_slice(), &s3b, u64::MAX, false);
        assert!(
            polled3b.iter().any(|(_, raw, _)| raw == &new_mdo),
            "polling fallback must detect new src/Configuration/Configuration.mdo in sibling: {polled3b:?}"
        );

        // Creating an empty priority `cfe/` dir in workspace triggers rescan_required in MCP hub
        // AND is detected by polling fallback.
        let t_prio = ResolvedTargets::here(watch_targets_for(root, &p.source_roots()));
        let s_prio = Scope::from_targets_for_test(&t_prio);
        let mut poller_prio = Poller::default();
        poller_prio.poll(t_prio.as_slice(), &s_prio, u64::MAX, true);
        let cursor_cfe = hub.subscribe();
        let cfe_dir = root.join("cfe");
        std::fs::create_dir(&cfe_dir).unwrap();
        assert!(
            !poller_prio.poll(t_prio.as_slice(), &s_prio, u64::MAX, false).is_empty(),
            "polling fallback must report creation of empty priority cfe/ dir"
        );
        hub.ingest_for_test(change_event(
            EventKind::Create(watch_backend::event::CreateKind::Folder),
            cfe_dir,
        ));
        assert!(
            hub.drain(cursor_cfe).rescan_required,
            "creating priority cfe/ dir must signal rescan_required to MCP consumers"
        );

        // Nested EDT search parent (`root = "projects/erp_cf"`) with existing `root/src`:
        // `watch_targets_for` watches `root/src` so `mkdir root/src/cfe` signals rescan_required.
        let dir5 = stdx::test_temp::tempdir().unwrap();
        let root5 = dir5.path();
        std::fs::create_dir_all(root5.join("projects/erp_cf/src/Configuration")).unwrap();
        std::fs::write(
            root5.join("projects/erp_cf/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>ERP</name></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::create_dir_all(root5.join("projects/erp_cfe_patch/DT-INF")).unwrap();
        std::fs::create_dir_all(root5.join("projects/erp_cfe_patch/src/Configuration")).unwrap();
        std::fs::write(
            root5.join("projects/erp_cfe_patch/DT-INF/PROJECT.PMF"),
            "Base-Project: erp_cf\n",
        )
        .unwrap();
        std::fs::write(
            root5.join("projects/erp_cfe_patch/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Fix</name><objectBelonging>Adopted</objectBelonging></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::create_dir_all(root5.join("src")).unwrap();
        std::fs::write(root5.join("bsl-analyzer.toml"), "[source]\nroot = \"projects/erp_cf\"\n")
            .unwrap();
        let p5 = project_model::Project::new(root5).unwrap();
        let t5 = watch_targets_for(root5, &p5.source_roots());
        assert!(
            t5.iter().any(|w| w.path == root5.join("src")),
            "existing workspace src/ must be watched when base is nested under projects/"
        );
        let hub5 = WorkspaceChangeHub::start_targets(t5);
        assert!(hub5.wait_until_watching());
        let cursor5 = hub5.subscribe();
        std::fs::create_dir(root5.join("src/cfe")).unwrap();
        let mut saw_src_cfe5 = false;
        let deadline5 = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline5 {
            let drained = hub5.drain(cursor5);
            if !drained.entries.is_empty() || drained.rescan_required {
                saw_src_cfe5 = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(saw_src_cfe5, "creating root/src/cfe must trigger rescan in nested-project hub");

        // TOCTOU race: writing PROJECT.PMF right before/during watcher.arm on newly created
        // DT-INF must still be captured by post-arm reprobe.
        let dir4 = stdx::test_temp::tempdir().unwrap();
        let root4 = dir4.path();
        std::fs::create_dir_all(root4.join("erp_cf/src/Configuration")).unwrap();
        std::fs::write(
            root4.join("erp_cf/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>ERP</name></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::create_dir_all(root4.join("erp_cfe_new/src/Configuration")).unwrap();
        std::fs::write(
            root4.join("erp_cfe_new/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>New</name><objectBelonging>Adopted</objectBelonging></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::write(root4.join("bsl-analyzer.toml"), "[source]\nroot = \"erp_cf\"\n").unwrap();
        let p4 = project_model::Project::new(root4).unwrap();
        let dt_target = root4.join("erp_cfe_new/DT-INF");
        let raced = Arc::new(AtomicBool::new(false));
        let dt_for_seam = dt_target.clone();
        let raced_for_seam = Arc::clone(&raced);
        let hub4 = WorkspaceChangeHub::start_seamed(
            watch_targets_for(root4, &p4.source_roots()),
            DEFAULT_CAPACITY,
            Duration::from_secs(3600),
            false,
            None,
            Some(Arc::new(WatchSeams {
                refuses: Box::new(move |path| {
                    if path == dt_for_seam && !raced_for_seam.swap(true, Ordering::SeqCst) {
                        std::fs::write(path.join("PROJECT.PMF"), "Base-Project: erp_cf\n").unwrap();
                    }
                    false
                }),
                disarmed: Box::new(|_| {}),
            })),
            Vec::new(),
            PollConfig::PRODUCTION,
            BlindPollSeam::default(),
        );
        assert!(hub4.wait_until_watching());
        let cursor4 = hub4.subscribe();
        let _ = hub4.drain(cursor4);
        std::fs::create_dir(&dt_target).unwrap();
        let mut saw_raced = false;
        let deadline4 = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline4 {
            let drained = hub4.drain(cursor4);
            if !drained.entries.is_empty() || drained.rescan_required {
                saw_raced = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(
            saw_raced,
            "post-arm reprobe must capture PROJECT.PMF written during watcher.arm of DT-INF"
        );

        // Adding the first extension into an existing empty priority `cfe/` dir is detected
        // by polling fallback even when base is nested (`projects/erp_cf`).
        let dir6 = stdx::test_temp::tempdir().unwrap();
        let root6 = dir6.path();
        std::fs::create_dir_all(root6.join("projects/erp_cf/src/Configuration")).unwrap();
        std::fs::write(
            root6.join("projects/erp_cf/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>ERP</name></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::create_dir_all(root6.join("cfe")).unwrap();
        std::fs::write(root6.join("bsl-analyzer.toml"), "[source]\nroot = \"projects/erp_cf\"\n")
            .unwrap();
        let p6 = project_model::Project::new(root6).unwrap();
        let t6 = ResolvedTargets::here(watch_targets_for(root6, &p6.source_roots()));
        let s6 = Scope::from_targets_for_test(&t6);
        let mut poller6 = Poller::default();
        poller6.poll(t6.as_slice(), &s6, u64::MAX, true);
        let new_cfe_xml = root6.join("cfe/New/Configuration.xml");
        std::fs::create_dir_all(new_cfe_xml.parent().unwrap()).unwrap();
        std::fs::write(
            &new_cfe_xml,
            "<MetaDataObject><Configuration><Properties><Name>New</Name><ConfigurationExtensionPurpose>AddOn</ConfigurationExtensionPurpose></Properties></Configuration></MetaDataObject>",
        )
        .unwrap();
        assert_eq!(project_model::Project::new(root6).unwrap().extension_paths().len(), 1);
        let polled6 = poller6.poll(t6.as_slice(), &s6, u64::MAX, false);
        assert!(
            polled6.iter().any(|(_, raw, _)| raw == &new_cfe_xml),
            "polling fallback must detect first extension added inside empty cfe/: {polled6:?}"
        );

        // Symlink cycle inside a sibling directory (`src -> .`, `Configuration -> .`) must
        // never cause unbounded reprobe expansion.
        #[cfg(unix)]
        {
            let cyc_dir = root2.join("cyc_sibling");
            std::fs::create_dir_all(&cyc_dir).unwrap();
            std::os::unix::fs::symlink(".", cyc_dir.join("src")).unwrap();
            std::os::unix::fs::symlink(".", cyc_dir.join("Configuration")).unwrap();
            let mut q = vec![cyc_dir];
            for _ in 0..5 {
                q = q
                    .into_iter()
                    .flat_map(|p| {
                        hub2.inner.reprobe_edt_sibling_dir(&p).into_iter().map(|t| t.path)
                    })
                    .collect();
            }
            assert!(q.is_empty(), "reprobe_edt_sibling_dir must terminate on self-symlink cycles");
        }

        // Sibling EDT external project with an existing empty object directory
        // (`P/src/ExternalReports/T`) must be covered by watch_targets_for so adding `T.mdo`
        // later is observed by the hub.
        let dir7 = stdx::test_temp::tempdir().unwrap();
        let root7 = dir7.path();
        std::fs::create_dir_all(root7.join("erp_cf/src/Configuration")).unwrap();
        std::fs::write(
            root7.join("erp_cf/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>ERP</name></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::create_dir_all(root7.join("P/DT-INF")).unwrap();
        std::fs::write(root7.join("P/DT-INF/PROJECT.PMF"), "Base-Project: erp_cf\n").unwrap();
        let empty_obj = root7.join("P/src/ExternalReports/T");
        std::fs::create_dir_all(&empty_obj).unwrap();
        std::fs::write(root7.join("bsl-analyzer.toml"), "[source]\nroot = \"erp_cf\"\n").unwrap();
        let p7 = project_model::Project::new(root7).unwrap();
        let targets7 = watch_targets_for(root7, &p7.source_roots());
        assert!(
            targets7.iter().any(|t| t.path == empty_obj),
            "watch_targets_for must cover existing empty EDT external object dir {empty_obj:?}: {targets7:?}"
        );
        let scope7 = Scope::from_targets_for_test(&ResolvedTargets::here(targets7));
        let t_mdo = empty_obj.join("T.mdo");
        std::fs::write(
            &t_mdo,
            r#"<m:ExternalReport xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>T</name></m:ExternalReport>"#,
        )
        .unwrap();
        assert_eq!(project_model::Project::new(root7).unwrap().external_paths().len(), 1);
        assert!(
            scope7.may_record(&t_mdo),
            "ChangeHub Scope::may_record must accept external .mdo descriptor {t_mdo:?}"
        );

        // Post-arm `reprobe_edt_sibling_dir` on an external object directory closes the TOCTOU
        // window when `T.mdo` is written between initial inspection and `watcher.arm`.
        let hub7 = WorkspaceChangeHub::start_targets(watch_targets_for(root7, &p7.source_roots()));
        let cursor7 = hub7.subscribe();
        let _ = hub7.drain(cursor7);
        hub7.inner.reprobe_edt_sibling_dir(&empty_obj);
        let drained7 = hub7.drain(cursor7);
        assert!(
            drained7.entries.iter().any(|e| e.raw == t_mdo),
            "reprobe_edt_sibling_dir must capture T.mdo in external object dir: {:?}",
            drained7.entries
        );

        // Polling fallback discovers a newly created `P/src/ExternalReports/T/T.mdo`.
        let dir8 = stdx::test_temp::tempdir().unwrap();
        let root8 = dir8.path();
        std::fs::create_dir_all(root8.join("erp_cf/src/Configuration")).unwrap();
        std::fs::write(
            root8.join("erp_cf/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>ERP</name></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::create_dir_all(root8.join("P/DT-INF")).unwrap();
        std::fs::write(root8.join("P/DT-INF/PROJECT.PMF"), "Base-Project: erp_cf\n").unwrap();
        std::fs::write(root8.join("bsl-analyzer.toml"), "[source]\nroot = \"erp_cf\"\n").unwrap();
        let p8 = project_model::Project::new(root8).unwrap();
        let t8 = ResolvedTargets::here(watch_targets_for(root8, &p8.source_roots()));
        let s8 = Scope::from_targets_for_test(&t8);
        let mut poller8 = Poller::default();
        poller8.poll(t8.as_slice(), &s8, u64::MAX, true);
        let new_ext_mdo = root8.join("P/src/ExternalReports/T/T.mdo");
        std::fs::create_dir_all(new_ext_mdo.parent().unwrap()).unwrap();
        std::fs::write(
            &new_ext_mdo,
            r#"<m:ExternalReport xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>T</name></m:ExternalReport>"#,
        )
        .unwrap();
        let polled8 = poller8.poll(t8.as_slice(), &s8, u64::MAX, false);
        assert!(
            polled8.iter().any(|(_, p, _)| p == &new_ext_mdo),
            "polling fallback must detect new external T.mdo: {polled8:?}"
        );

        // Moving `src/` carrying `src/epf` into workspace triggers rescan_required.
        let dir9 = stdx::test_temp::tempdir().unwrap();
        let root9 = dir9.path();
        std::fs::create_dir_all(root9.join("cf")).unwrap();
        std::fs::write(root9.join("cf/Configuration.xml"), "<Configuration/>").unwrap();
        std::fs::create_dir_all(root9.join("epf/P/Tool")).unwrap();
        std::fs::write(
            root9.join("epf/P/Tool.xml"),
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses"><ExternalDataProcessor uuid="1"><Properties><Name>Tool</Name></Properties></ExternalDataProcessor></MetaDataObject>"#,
        )
        .unwrap();
        std::fs::write(root9.join("bsl-analyzer.toml"), "[source]\nroot = \"cf\"\n").unwrap();
        let p9 = project_model::Project::new(root9).unwrap();
        let hub9 = WorkspaceChangeHub::start_targets(watch_targets_for(root9, &p9.source_roots()));
        std::fs::create_dir_all(root9.join("src/epf")).unwrap();
        let cursor9 = hub9.subscribe();
        let _ = hub9.drain(cursor9);
        hub9.ingest_for_test(change_event(
            EventKind::Create(watch_backend::event::CreateKind::Folder),
            root9.join("src"),
        ));
        assert!(
            hub9.drain(cursor9).rescan_required,
            "moving src/ containing epf/ must trigger rescan_required"
        );

        // Staged Designer export (`epf/P/Tool.xml` already present, `epf/P/Tool/` created later):
        // both native Create(Folder) and Poller fallback detect the newly valid export.
        let dir9b = stdx::test_temp::tempdir().unwrap();
        let root9b = dir9b.path();
        std::fs::create_dir_all(root9b.join("cf")).unwrap();
        std::fs::write(root9b.join("cf/Configuration.xml"), "<Configuration/>").unwrap();
        std::fs::create_dir_all(root9b.join("epf/P")).unwrap();
        let staged_xml9b = root9b.join("epf/P/Tool.xml");
        std::fs::write(
            &staged_xml9b,
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses"><ExternalDataProcessor uuid="1"><Properties><Name>Tool</Name></Properties></ExternalDataProcessor></MetaDataObject>"#,
        )
        .unwrap();
        std::fs::write(root9b.join("bsl-analyzer.toml"), "[source]\nroot = \"cf\"\n").unwrap();
        let p9b = project_model::Project::new(root9b).unwrap();
        assert!(p9b.external_paths().is_empty());
        let t9b_vec = watch_targets_for(root9b, &p9b.source_roots());
        let t9b = ResolvedTargets::here(t9b_vec.clone());
        let s9b = Scope::from_targets_for_test(&t9b);
        let walk_before = Poller::walk(t9b.as_slice(), &s9b);
        let hub9b = WorkspaceChangeHub::start_targets(t9b_vec);
        let cursor9b = hub9b.subscribe();
        let _ = hub9b.drain(cursor9b);
        std::fs::create_dir_all(root9b.join("epf/P/Tool")).unwrap();
        hub9b.ingest_for_test(change_event(
            EventKind::Create(watch_backend::event::CreateKind::Folder),
            root9b.join("epf/P/Tool"),
        ));
        let drained9b = hub9b.drain(cursor9b);
        assert!(
            drained9b.entries.iter().any(|e| e.raw == staged_xml9b),
            "Create(Folder) for epf/P/Tool must record sibling Tool.xml: {:?}",
            drained9b.entries
        );
        let walk_after = Poller::walk(t9b.as_slice(), &s9b);
        assert_ne!(
            walk_before.priority_dirs, walk_after.priority_dirs,
            "Poller::walk must detect new Designer companion object dir epf/P/Tool"
        );

        // Declared external normalized to `my_epf/src` with `extensions = []` still watches
        // unnormalized `my_epf/` AND existing `my_epf/ExternalReports/U/` (plus external
        // `../P` outside workspace root) so creating `Old.xml` or `U.mdo` is observed in MCP.
        let dir10 = stdx::test_temp::tempdir().unwrap();
        let root10 = dir10.path().join("ws");
        std::fs::create_dir_all(root10.join("cf")).unwrap();
        std::fs::write(root10.join("cf/Configuration.xml"), "<Configuration/>").unwrap();
        std::fs::create_dir_all(root10.join("my_epf/src/ExternalReports/T")).unwrap();
        std::fs::create_dir_all(root10.join("my_epf/ExternalReports/U")).unwrap();
        std::fs::write(
            root10.join("my_epf/src/ExternalReports/T/T.mdo"),
            r#"<m:ExternalReport xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>T</name></m:ExternalReport>"#,
        )
        .unwrap();
        let ext_outside = dir10.path().join("P");
        std::fs::create_dir_all(ext_outside.join("src/ExternalReports/Q")).unwrap();
        std::fs::write(
            ext_outside.join("src/ExternalReports/Q/Q.mdo"),
            r#"<m:ExternalReport xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Q</name></m:ExternalReport>"#,
        )
        .unwrap();
        std::fs::write(
            root10.join("bsl-analyzer.toml"),
            "[source]\nroot = \"cf\"\nextensions = []\nexternals = [{ name = \"E\", path = \"my_epf\" }, { name = \"Out\", path = \"../P\" }]\n",
        )
        .unwrap();
        let p10 = project_model::Project::new(&root10).unwrap();
        let t10 = watch_targets_for_scoped(
            &root10,
            &p10.source_roots(),
            p10.source_exclusions(),
            p10.auto_discovers_topology(),
        );
        assert!(
            t10.iter().any(|w| w.path == root10.join("my_epf")),
            "watch_targets_for_scoped must watch unnormalized parent dir of declared my_epf/src: {t10:?}"
        );
        assert!(
            t10.iter().any(|w| w.path == root10.join("my_epf/ExternalReports/U")),
            "watch_targets_for_scoped must watch existing ExternalReports/U above my_epf/src: {t10:?}"
        );
        assert!(
            t10.iter().any(|w| w.path.canonicalize().ok() == ext_outside.canonicalize().ok()),
            "watch_targets_for_scoped must watch unnormalized ../P outside workspace root: {t10:?}"
        );
        let s10 = Scope::from_targets_for_test(&ResolvedTargets::here(t10));
        assert!(
            s10.may_record(&root10.join("my_epf/Old.xml")),
            "Scope::may_record must accept Old.xml in unnormalized my_epf/"
        );
        assert!(
            s10.may_record(&root10.join("my_epf/ExternalReports/U/U.mdo")),
            "Scope::may_record must accept U.mdo above my_epf/src"
        );
        // The watcher reports a child under the spelling its directory was armed with, so
        // the event path carries the declared `..` rather than the tidy `<tmp>/P`.
        assert!(
            s10.may_record(&root10.join("../P").join("Old.xml")),
            "Scope::may_record must accept Old.xml in declared ../P outside workspace root"
        );
        assert!(
            s10.may_record(&ext_outside.canonicalize().unwrap().join("Old.xml")),
            "Scope::may_record must accept Old.xml under canonical spelling of ../P"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_incidental_child_watch_is_dropped_when_its_root_leaves_scope() {
        let (_da, a) = resolved_tempdir();
        let (_db, b) = resolved_tempdir();
        let refusals = RefusedWatches::none();
        let hub = WorkspaceChangeHub::start_targets_refusing(
            vec![WatchTarget::recursive(a.clone())],
            Duration::from_secs(3600),
            &refusals,
        );
        assert!(hub.wait_until_watching());

        let sub = a.join("sub");
        std::fs::create_dir(&sub).unwrap();
        let cursor = hub.drain(hub.subscribe()).cursor;
        std::fs::write(sub.join("Inside.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        assert!(
            eventually(|| {
                hub.materialize(cursor).entries.iter().any(|e| e.raw.ends_with("Inside.bsl"))
            }),
            "a created subdirectory inside a recursive root must deliver events"
        );
        assert!(hub.tick_now());

        // Ordinary subdirectories under a recursive root are not recorded as incidental
        // doors, so updating declarations does not re-arm them individually.
        refusals.forget_asks();
        assert!(hub
            .ensure_roots(&[WatchTarget::recursive(a.clone()), WatchTarget::recursive(b.clone())]));
        assert_eq!(
            refusals.arms_of(&sub),
            0,
            "ordinary subdirectory under a recursive root must not be re-armed as a door"
        );

        assert!(hub.ensure_roots(&[WatchTarget::recursive(b)]));
        let seen_before = hub.events_seen();
        std::fs::write(sub.join("X.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        assert!(
            !eventually_within(25, || hub.events_seen() > seen_before),
            "an unwatched root's subdirectory must not keep delivering events after switching roots"
        );
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn preexisting_linked_dir_under_root_is_watched() {
        let (_dw, ws) = resolved_tempdir();
        let (_de, ext) = resolved_tempdir();
        std::fs::write(ext.join("Module.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        std::os::unix::fs::symlink(&ext, ws.join("libs")).unwrap();

        let hub = WorkspaceChangeHub::start_targets(vec![WatchTarget::recursive(ws)]);
        assert!(hub.wait_until_watching());
        assert!(hub.tick_now());
        let cursor = hub.drain(hub.subscribe()).cursor;

        std::fs::write(ext.join("New.bsl"), "Процедура Н() КонецПроцедуры").unwrap();
        assert!(
            eventually(|| {
                hub.materialize(cursor).entries.iter().any(|e| e.raw.ends_with("New.bsl"))
            }),
            "a symlink directory already present under a recursive root must be watched"
        );
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn nested_declared_root_beneath_replaced_door_stays_watched() {
        let (_s, _w, first, second, shared, hub, refusals) = hub_with_a_door();
        let (_e, ext) = resolved_tempdir();
        std::os::unix::fs::symlink(&ext, shared.join("inner")).unwrap();
        let targets = [
            WatchTarget::recursive(first.clone()),
            WatchTarget::recursive(first.join("door/inner")),
        ];
        assert!(hub.ensure_roots(&targets));
        assert!(hub.tick_now());
        refusals.forget_asks();

        std::os::unix::fs::symlink(&shared, second.join("tmp")).unwrap();
        std::fs::rename(second.join("tmp"), first.join("door")).unwrap();
        assert!(eventually(|| refusals.arms_of(&shared) > 0));
        assert!(hub.tick_now());
        assert!(hub.ensure_roots(&targets));
        let cursor = hub.drain(hub.subscribe()).cursor;

        std::fs::write(ext.join("Probe.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        assert!(
            eventually(|| {
                hub.materialize(cursor).entries.iter().any(|e| e.raw.ends_with("Probe.bsl"))
            }),
            "a declared root beneath an atomically replaced door must stay watched"
        );
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn a_retargeted_door_stops_delivering_events_from_its_old_target() {
        let (_d_ws, ws) = resolved_tempdir();
        let (_d_slot, slot_parent) = resolved_tempdir();
        let old_target = slot_parent.join("cur");
        let moved_away = slot_parent.join("old");
        std::fs::create_dir(&old_target).unwrap();

        let refusals = RefusedWatches::none();
        let hub = WorkspaceChangeHub::start_targets_refusing(
            vec![WatchTarget::recursive(ws.clone())],
            Duration::from_secs(3600),
            &refusals,
        );
        assert!(hub.wait_until_watching());

        let door = ws.join("door");
        std::os::unix::fs::symlink(&old_target, &door).unwrap();
        assert!(eventually(|| refusals.arms_of(&old_target) > 0), "door must be armed");
        assert!(hub.tick_now());

        // Move the target out from under the symlink without touching the link itself,
        // so only `coverage_tick` -> `watcher.disarm_incidental(&door)` removes the stale watch.
        std::fs::rename(&old_target, &moved_away).unwrap();
        assert!(hub.tick_now());
        let cursor = hub.drain(hub.subscribe()).cursor;

        std::fs::write(moved_away.join("Probe.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        assert!(
            !eventually_within(25, || {
                hub.materialize(cursor).entries.iter().any(|e| e.raw.ends_with("Probe.bsl"))
            }),
            "a disarmed symlink door must not keep delivering events from its previous target"
        );
        hub.shutdown();
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn an_unreadable_subdirectory_denies_coverage_and_recovers_after_chmod() {
        use std::os::unix::fs::PermissionsExt;

        let (_da, a) = resolved_tempdir();
        let (_db, b) = resolved_tempdir();
        let locked = b.join("locked");
        std::fs::create_dir(&locked).unwrap();
        let set_mode =
            |mode: u32| std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(mode));
        set_mode(0).unwrap();

        // Skip under root / CAP_DAC_READ_SEARCH where mode 000 remains readable.
        if std::fs::read_dir(&locked).is_ok() {
            let _ = set_mode(0o700);
            return;
        }

        let targets = vec![WatchTarget::recursive(a), WatchTarget::recursive(b)];
        let hub = WorkspaceChangeHub::start_targets(targets.clone());
        assert!(hub.wait_until_watching());
        let covered = hub.rearm(targets, Duration::from_secs(5));
        assert!(!covered, "a root with an unreadable subdirectory must not claim full coverage");

        set_mode(0o700).unwrap();
        assert!(hub.tick_now());
        let cursor = hub.drain(hub.subscribe()).cursor;

        std::fs::write(locked.join("New.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        assert!(
            eventually(|| {
                hub.materialize(cursor).entries.iter().any(|e| e.raw.ends_with("New.bsl"))
            }),
            "after permissions recover, the previously blind root must be re-armed and deliver writes"
        );
        hub.shutdown();
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_door_whose_defensive_rearm_hit_an_unreadable_subdir_recovers_after_chmod() {
        use std::os::unix::fs::PermissionsExt;

        let (_s, _w, first, second, shared, hub, _refusals) = hub_with_a_door();
        let locked = shared.join("locked");
        std::fs::create_dir(&locked).unwrap();
        let set_mode =
            |mode: u32| std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(mode));
        set_mode(0).unwrap();
        if std::fs::read_dir(&locked).is_ok() {
            let _ = set_mode(0o700);
            return;
        }

        // `first` does not traverse `first/door`, so declared roots stay covered while
        // only the incidental door fails defensive re-arm and records `needs_rearm`.
        assert!(hub.ensure_roots(&[WatchTarget::recursive(first), WatchTarget::recursive(second)]));
        set_mode(0o700).unwrap();
        assert!(hub.tick_now());
        let cursor = hub.drain(hub.subscribe()).cursor;

        std::fs::write(shared.join("Probe.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        assert!(
            eventually(|| {
                hub.materialize(cursor).entries.iter().any(|e| e.raw.ends_with("Probe.bsl"))
            }),
            "an incidental door whose defensive re-arm failed must be retried on tick"
        );
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn nested_doors_release_old_descriptors_when_inner_target_moves() {
        let (_s, _w, _first, second, shared, hub, refusals) = hub_with_a_door();
        let slot = second.join("slot");
        let old = second.join("old");
        std::fs::create_dir(&slot).unwrap();
        std::os::unix::fs::symlink(&slot, shared.join("inner")).unwrap();
        assert!(eventually(|| refusals.arms_of(&slot) > 0), "nested door must be armed");
        assert!(hub.tick_now());

        std::fs::rename(&slot, &old).unwrap();
        assert!(hub.tick_now());
        let cursor = hub.drain(hub.subscribe()).cursor;

        std::fs::write(old.join("Probe.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        assert!(
            !eventually_within(25, || {
                hub.materialize(cursor).entries.iter().any(|e| e.raw.ends_with("Probe.bsl"))
            }),
            "a disarmed nested door must not keep delivering events from its old target"
        );
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn dangling_nested_door_survives_parent_door_replacement_and_recovers() {
        let (_s, _w, first, second, shared, hub, refusals) = hub_with_a_door();
        let slot = second.join("slot");
        let old = second.join("old");
        std::fs::create_dir(&slot).unwrap();
        std::os::unix::fs::symlink(&slot, shared.join("inner")).unwrap();
        assert!(eventually(|| refusals.arms_of(&slot) > 0), "nested door must be armed");
        assert!(hub.tick_now());

        std::fs::rename(&slot, &old).unwrap();
        assert!(hub.tick_now());
        refusals.forget_asks();

        std::os::unix::fs::symlink(&shared, second.join("tmp")).unwrap();
        std::fs::rename(second.join("tmp"), first.join("door")).unwrap();
        assert!(eventually(|| refusals.arms_of(&shared) > 0));
        assert!(hub.tick_now());

        std::fs::rename(&old, &slot).unwrap();
        assert!(hub.tick_now());
        let cursor = hub.drain(hub.subscribe()).cursor;

        std::fs::write(slot.join("Probe.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        assert!(
            eventually(|| {
                hub.materialize(cursor).entries.iter().any(|e| e.raw.ends_with("Probe.bsl"))
            }),
            "a temporarily dangling nested door must be retried after its target returns"
        );
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn renamed_non_scan_declared_parent_and_nested_root_recover_after_roundtrip() {
        let (_d, ws) = resolved_tempdir();
        let src = ws.join("real/P/src");
        std::fs::create_dir_all(&src).unwrap();
        let link = ws.join("projects");
        std::os::unix::fs::symlink(ws.join("real"), &link).unwrap();
        let targets =
            watch_targets_for_scoped(&ws, &[link.join("P/src")], &ExcludedPaths::default(), true);
        let hub = WorkspaceChangeHub::start_targets_with_period(
            targets.clone(),
            Duration::from_secs(3600),
        );
        assert!(hub.wait_until_watching());

        std::fs::rename(&link, ws.join("tmp")).unwrap();
        std::fs::rename(ws.join("tmp"), &link).unwrap();
        assert!(eventually(|| hub.events_seen() >= 2));
        assert!(hub.tick_now());
        assert!(hub.ensure_roots(&targets));
        let cursor = hub.drain(hub.subscribe()).cursor;

        std::fs::write(src.join("Probe.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        assert!(
            eventually(|| {
                hub.materialize(cursor).entries.iter().any(|e| e.raw.ends_with("Probe.bsl"))
            }),
            "a declared parent symlink moved away and back between ticks must be re-armed"
        );
        hub.shutdown();
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn excluded_symlink_with_unreadable_target_does_not_block_root_startup() {
        use std::os::unix::fs::PermissionsExt;

        let (_d, ws) = resolved_tempdir();
        let skip = ws.join("skip");
        std::fs::create_dir(&skip).unwrap();
        std::fs::create_dir(ws.join("src")).unwrap();
        std::os::unix::fs::symlink(&skip, ws.join("src/alias")).unwrap();
        std::fs::set_permissions(&skip, std::fs::Permissions::from_mode(0o0)).unwrap();
        if std::fs::read_dir(&skip).is_ok() {
            let _ = std::fs::set_permissions(&skip, std::fs::Permissions::from_mode(0o700));
            return;
        }

        let hub = WorkspaceChangeHub::start_targets_scoped(
            vec![WatchTarget::recursive(ws)],
            vec![],
            ExcludedPaths::new([skip.clone()]),
        );
        let ready = hub.wait_until_watching();
        std::fs::set_permissions(&skip, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(ready, "an unreadable excluded directory reached via a symlink must not fail arm");
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn an_atomically_replaced_symlink_root_resumes_delivering_events() {
        for with_trailing_slash in [false, true] {
            let (_dw, ws) = resolved_tempdir();
            let (_de, ext) = resolved_tempdir();
            let link = ws.join("ext");
            let declared_link = if with_trailing_slash { link.join("") } else { link.clone() };
            let tmp = ext
                .parent()
                .unwrap()
                .join(format!("{}.new", ext.file_name().unwrap().to_string_lossy()));
            std::os::unix::fs::symlink(&ext, &link).unwrap();

            let hub = WorkspaceChangeHub::start_targets_with_period(
                vec![
                    WatchTarget { path: ws, recursive: false },
                    WatchTarget::recursive(declared_link),
                ],
                Duration::from_secs(3600),
            );
            assert!(hub.wait_until_watching());
            let rearms_before = hub.self_rearm_count();

            std::os::unix::fs::symlink(&ext, &tmp).unwrap();
            std::fs::rename(&tmp, &link).unwrap();
            assert!(eventually(|| hub.events_seen() > 0));
            assert!(hub.tick_now());
            assert_eq!(
                hub.self_rearm_count(),
                rearms_before + 1,
                "first tick after atomic symlink replacement must re-arm once"
            );
            assert!(hub.tick_now());
            assert_eq!(
                hub.self_rearm_count(),
                rearms_before + 1,
                "second tick must not repeat the re-arm"
            );
            let cursor = hub.drain(hub.subscribe()).cursor;

            std::fs::write(ext.join("New.bsl"), "Процедура П() КонецПроцедуры").unwrap();
            assert!(
                eventually(|| {
                    hub.materialize(cursor).entries.iter().any(|e| e.raw.ends_with("New.bsl"))
                }),
                "an atomically replaced symlink (trailing_slash={with_trailing_slash}) must remain watched"
            );
            hub.shutdown();
        }
    }

    #[cfg(unix)]
    #[test]
    fn doors_under_a_surviving_root_are_restored_when_a_covering_root_leaves() {
        let (_dw, ws) = resolved_tempdir();
        let (_de, ext) = resolved_tempdir();
        std::os::unix::fs::symlink(&ext, ws.join("libs")).unwrap();
        let w = WatchTarget::recursive(ws);
        let hub =
            WorkspaceChangeHub::start_targets(vec![w.clone(), WatchTarget::recursive(ext.clone())]);
        assert!(hub.wait_until_watching());

        assert!(hub.ensure_roots(&[w]));
        assert!(hub.tick_now());
        let cursor = hub.drain(hub.subscribe()).cursor;

        std::fs::write(ext.join("New.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        assert!(
            eventually(|| {
                hub.materialize(cursor).entries.iter().any(|e| e.raw.ends_with("New.bsl"))
            }),
            "a symlink door under a surviving root must be armed once its separate covering root leaves"
        );
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn doors_under_a_root_are_discovered_after_an_alias_swap() {
        let (_dr, root) = resolved_tempdir();
        let real = root.join("real");
        std::fs::create_dir(&real).unwrap();
        let (_de, ext) = resolved_tempdir();
        std::os::unix::fs::symlink(&ext, real.join("doors")).unwrap();
        std::os::unix::fs::symlink(&real, root.join("alias")).unwrap();

        let hub =
            WorkspaceChangeHub::start_targets(vec![WatchTarget::recursive(root.join("alias"))]);
        assert!(hub.wait_until_watching());

        std::fs::remove_file(root.join("alias")).unwrap();
        assert!(hub.ensure_roots(&[WatchTarget::recursive(real)]));
        assert!(hub.tick_now());
        let cursor = hub.drain(hub.subscribe()).cursor;

        std::fs::write(ext.join("Probe.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        assert!(
            eventually(|| {
                hub.materialize(cursor).entries.iter().any(|e| e.raw.ends_with("Probe.bsl"))
            }),
            "symlink doors inside a root must be discovered after switching from an alias to the canonical root"
        );
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn doors_moved_in_during_a_disk_transaction_are_discovered_on_tick() {
        let (_dw, ws) = resolved_tempdir();
        let (_ds, staging) = resolved_tempdir();
        let (_de, ext) = resolved_tempdir();
        std::os::unix::fs::symlink(&ext, staging.join("lib")).unwrap();

        let hub = WorkspaceChangeHub::start_targets_with_period(
            vec![WatchTarget::recursive(ws.clone())],
            Duration::from_secs(3600),
        );
        assert!(hub.wait_until_watching());
        let cursor = hub.drain(hub.subscribe()).cursor;

        let gate = hub.disk_gate();
        let mut writer = gate.begin_write(Duration::from_secs(1), &|| false).unwrap();
        writer.mark_writing();
        std::fs::rename(&staging, ws.join("import")).unwrap();
        assert!(eventually(|| hub.materialize(cursor).rescan_required));
        writer.finish();
        hub.reconcile_after_disk_transaction();
        assert!(hub.tick_now());
        let cursor = hub.drain(cursor).cursor;

        std::fs::write(ext.join("Later.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        assert!(
            eventually(|| {
                hub.materialize(cursor).entries.iter().any(|e| e.raw.ends_with("Later.bsl"))
            }),
            "a symlink door moved in while disk_gate deferred classification must be armed on tick"
        );
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn a_new_door_whose_first_arm_fails_on_walk_error_recovers_on_tick() {
        use std::os::unix::fs::PermissionsExt;

        let (_dw, ws) = resolved_tempdir();
        let (_de, ext) = resolved_tempdir();
        let locked = ext.join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o0)).unwrap();
        if std::fs::read_dir(&locked).is_ok() {
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
            return;
        }

        let hub = WorkspaceChangeHub::start_targets_with_period(
            vec![WatchTarget::recursive(ws.clone())],
            Duration::from_secs(3600),
        );
        assert!(hub.wait_until_watching());
        let cursor = hub.drain(hub.subscribe()).cursor;

        std::os::unix::fs::symlink(&ext, ws.join("lib")).unwrap();
        assert!(eventually(|| hub.materialize(cursor).rescan_required));
        assert!(hub.tick_now());

        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(hub.tick_now());
        let cursor = hub.drain(cursor).cursor;

        std::fs::write(ext.join("Probe.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        assert!(
            eventually(|| {
                hub.materialize(cursor).entries.iter().any(|e| e.raw.ends_with("Probe.bsl"))
            }),
            "a newly revealed door whose initial watch failed must be retried on tick"
        );
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_directory_inside_an_excluded_cache_does_not_fail_root_arm() {
        use std::os::unix::fs::PermissionsExt;

        let (_dr, root) = resolved_tempdir();
        let cache = root.join(".build");
        let locked = cache.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o0)).unwrap();
        if std::fs::read_dir(&locked).is_ok() {
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
            return;
        }

        let hub = WorkspaceChangeHub::start_targets_excluding(
            vec![WatchTarget::recursive(root)],
            vec![cache],
        );
        let watching = hub.wait_until_watching();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            watching,
            "an unreadable directory inside an excluded cache must not fail watching the root"
        );
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn pre_existing_door_inside_a_carved_out_cache_root_is_armed_at_startup() {
        let (_dw, ws) = resolved_tempdir();
        let cache = ws.join("cache");
        let extension = cache.join("ext");
        std::fs::create_dir_all(&extension).unwrap();
        let (_ds, shared) = resolved_tempdir();
        std::os::unix::fs::symlink(&shared, extension.join("door")).unwrap();

        let refusals = RefusedWatches::none();
        let hub = WorkspaceChangeHub::start_seamed(
            vec![WatchTarget::recursive(ws), WatchTarget::recursive(extension)],
            DEFAULT_CAPACITY,
            Duration::from_secs(3600),
            false,
            None,
            Some(refusals.as_refusal()),
            vec![cache],
            PollConfig::PRODUCTION,
            BlindPollSeam::default(),
        );
        assert!(hub.wait_until_watching());
        assert!(
            refusals.arms_of(&shared) >= 1,
            "a pre-existing symlink door under a carved-out root inside an excluded cache must be armed"
        );
        let cursor = hub.drain(hub.subscribe()).cursor;
        std::fs::write(shared.join("New.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        assert!(eventually(|| {
            hub.materialize(cursor).entries.iter().any(|e| e.raw.ends_with("New.bsl"))
        }));
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn repeated_door_discovery_does_not_reenter_external_symlink_cycles() {
        let (_dw, ws) = resolved_tempdir();
        let (_da, a) = resolved_tempdir();
        let (_db, b) = resolved_tempdir();
        std::os::unix::fs::symlink(&a, ws.join("d")).unwrap();
        std::os::unix::fs::symlink(&b, a.join("next")).unwrap();
        std::os::unix::fs::symlink(&a, b.join("back")).unwrap();

        // Event-driven subtree walk on `ws/d/next` must also recognize `ws/d -> a` as a
        // walked ancestor and refuse to enqueue `ws/d/next/back`.
        let manual = WorkspaceChangeHub::start_manual(
            vec![WatchTarget::recursive(ws.clone())],
            vec![],
            ExcludedPaths::default(),
        );
        let event_rewatch = manual.inner.ingest_event(Ok(Event::new(EventKind::Modify(
            watch_backend::event::ModifyKind::Name(watch_backend::event::RenameMode::To),
        ))
        .add_path(ws.join("d/next"))));
        assert!(
            !event_rewatch.contains(&ws.join("d/next/back")),
            "event walk must not enqueue cycle back-link: {event_rewatch:?}"
        );

        let raw_arms: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&raw_arms);
        let seams = Arc::new(WatchSeams {
            refuses: Box::new(move |path: &Path| {
                recorded.lock().unwrap_or_else(PoisonError::into_inner).push(path.to_path_buf());
                false
            }),
            disarmed: Box::new(|_| {}),
        });
        let hub = WorkspaceChangeHub::start_seamed(
            vec![WatchTarget::recursive(ws.clone())],
            DEFAULT_CAPACITY,
            Duration::from_secs(3600),
            false,
            None,
            Some(seams),
            Vec::new(),
            PollConfig::PRODUCTION,
            BlindPollSeam::default(),
        );
        assert!(hub.wait_until_watching());
        let cursor = hub.subscribe();
        hub.reconcile_after_disk_transaction();
        let _cursor = hub.drain(cursor).cursor;
        assert!(hub.tick_now());

        let asked = raw_arms.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(
            asked.contains(&ws.join("d")),
            "raw arm seam must observe the symlink door spelling: {asked:?}"
        );
        assert!(
            !asked.iter().any(|p| p.components().any(|c| c.as_os_str() == "back")),
            "cycle path `d/next/back` must never be armed: {asked:?}"
        );
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn carved_out_cache_root_added_later_discovers_pre_existing_doors() {
        let (_dw, ws) = resolved_tempdir();
        let cache = ws.join("cache");
        let extension = cache.join("ext");
        std::fs::create_dir_all(&extension).unwrap();
        let (_ds, shared) = resolved_tempdir();
        std::os::unix::fs::symlink(&shared, extension.join("door")).unwrap();

        let refusals = RefusedWatches::none();
        let hub = WorkspaceChangeHub::start_seamed(
            vec![WatchTarget::recursive(ws.clone())],
            DEFAULT_CAPACITY,
            Duration::from_secs(3600),
            false,
            None,
            Some(refusals.as_refusal()),
            vec![cache],
            PollConfig::PRODUCTION,
            BlindPollSeam::default(),
        );
        assert!(hub.wait_until_watching());
        assert_eq!(refusals.arms_of(&shared), 0);

        assert!(hub.ensure_roots(&[WatchTarget::recursive(ws), WatchTarget::recursive(extension)]));
        assert!(hub.tick_now());
        assert!(
            refusals.arms_of(&shared) >= 1,
            "adding a carved-out root inside an excluded cache must discover its pre-existing doors"
        );
        let cursor = hub.drain(hub.subscribe()).cursor;
        std::fs::write(shared.join("New.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        assert!(eventually(|| {
            hub.materialize(cursor).entries.iter().any(|e| e.raw.ends_with("New.bsl"))
        }));
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn symlink_to_parent_above_declared_root_is_armed_at_startup() {
        let (_dp, parent) = resolved_tempdir();
        let ws = parent.join("ws");
        std::fs::create_dir(&ws).unwrap();
        std::fs::create_dir(parent.join("lib")).unwrap();
        std::os::unix::fs::symlink("..", ws.join("up")).unwrap();
        let file = parent.join("lib/Module.bsl");
        std::fs::write(&file, "before").unwrap();

        let refusals = RefusedWatches::none();
        let hub = WorkspaceChangeHub::start_targets_refusing(
            vec![WatchTarget::recursive(ws)],
            Duration::from_secs(3600),
            &refusals,
        );
        assert!(hub.wait_until_watching());
        assert!(
            refusals.arms_of(&parent) > 0,
            "a link from a scan root to its enclosing parent must be armed so sibling trees are observed"
        );
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn reconcile_after_disk_transaction_preserves_edt_sibling_watches() {
        let (_dw, ws) = resolved_tempdir();
        let src = ws.join("erp_cf/src");
        std::fs::create_dir_all(&src).unwrap();
        let refusals = RefusedWatches::none();
        let hub = WorkspaceChangeHub::start_targets_refusing(
            vec![WatchTarget::recursive(src), WatchTarget { path: ws.clone(), recursive: false }],
            Duration::from_secs(3600),
            &refusals,
        );
        assert!(hub.wait_until_watching());

        let dt = ws.join("patch/DT-INF");
        std::fs::create_dir_all(&dt).unwrap();
        assert!(eventually(|| refusals.arms_of(&dt) > 0));
        assert!(hub.tick_now());
        refusals.forget_asks();

        hub.reconcile_after_disk_transaction();
        assert!(hub.tick_now());
        assert!(
            !unwatched(&refusals, &dt),
            "reconciling after a disk transaction must not drop incidental EDT sibling watches"
        );

        let cursor = hub.drain(hub.subscribe()).cursor;
        std::fs::write(dt.join("PROJECT.PMF"), "Base-Project: erp_cf\n").unwrap();
        assert!(
            eventually(|| {
                hub.materialize(cursor).entries.iter().any(|e| e.raw.ends_with("PROJECT.PMF"))
            }),
            "DT-INF/PROJECT.PMF written after disk-transaction reconcile must be delivered"
        );
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn carved_out_root_behind_excluded_symlink_can_link_to_its_physical_parent() {
        let (_dw, ws) = resolved_tempdir();
        let (_dp, p) = resolved_tempdir();
        let cache = ws.join("cache");
        std::fs::create_dir(&cache).unwrap();
        std::fs::create_dir(p.join("ext")).unwrap();
        std::os::unix::fs::symlink(&p, cache.join("link")).unwrap();
        std::os::unix::fs::symlink("..", p.join("ext/up")).unwrap();
        let ext = cache.join("link/ext");

        let hub = WorkspaceChangeHub::start_targets_excluding(
            vec![WatchTarget::recursive(ws), WatchTarget::recursive(ext)],
            vec![cache],
        );
        assert!(hub.wait_until_watching());
        let cursor = hub.drain(hub.subscribe()).cursor;

        std::fs::write(p.join("Module.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        assert!(
            eventually(|| {
                hub.materialize(cursor).entries.iter().any(|e| e.raw.ends_with("Module.bsl"))
            }),
            "cycle ancestor checks must stop at excluded cache boundaries"
        );
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn declared_root_with_dotdot_escape_discovers_parent_symlink_door() {
        let (_dp, parent) = resolved_tempdir();
        let ws = parent.join("ws");
        std::fs::create_dir(&ws).unwrap();
        std::fs::create_dir(parent.join("ext")).unwrap();
        std::os::unix::fs::symlink("..", parent.join("ext/up")).unwrap();

        let refusals = RefusedWatches::none();
        let hub = WorkspaceChangeHub::start_targets_refusing(
            vec![WatchTarget::recursive(ws.clone()), WatchTarget::recursive(ws.join("../ext"))],
            Duration::from_secs(3600),
            &refusals,
        );
        assert!(hub.wait_until_watching());
        assert!(
            refusals.arms_of(&parent) > 0,
            "a declared root spelled via `..` starts its own cycle walk and must arm `up -> ..`"
        );
        let cursor = hub.drain(hub.subscribe()).cursor;
        std::fs::write(parent.join("Module.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        assert!(eventually(|| {
            hub.materialize(cursor).entries.iter().any(|e| e.raw.ends_with("Module.bsl"))
        }));
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn declared_alias_into_cache_appearing_before_arm_still_discovers_its_doors() {
        let (_dw, ws) = resolved_tempdir();
        let (_ds, shared) = resolved_tempdir();
        let cache = ws.join("cache");
        std::fs::create_dir(&cache).unwrap();
        let ext = cache.join("ext");
        let alias = ws.join("alias");
        std::os::unix::fs::symlink(&ext, &alias).unwrap();

        let ext_check = cache.join("ext");
        let dest = shared.clone();
        let refusals = RefusedWatches::none();
        let hub = WorkspaceChangeHub::start_seamed(
            vec![WatchTarget::recursive(ws), WatchTarget::recursive(alias)],
            DEFAULT_CAPACITY,
            Duration::from_secs(3600),
            false,
            Some(Arc::new(move || {
                std::fs::create_dir_all(ext.join("src")).unwrap();
                std::os::unix::fs::symlink(&dest, ext.join("src/door")).unwrap();
            })),
            Some(refusals.as_refusal()),
            vec![cache],
            PollConfig::PRODUCTION,
            BlindPollSeam::default(),
        );
        assert!(hub.wait_until_watching());
        assert!(hub.tick_now());
        assert!(
            refusals.arms_of(&shared) > 0,
            "a declared alias whose cache target appears before arm must still arm nested doors"
        );
        let probe = ext_check.join("src/M.bsl");
        assert!(
            hub.inner.scope().may_walk(&probe),
            "discover_doors_from_declared must publish the refreshed scope for newly reachable aliases"
        );
        let cursor = hub.drain(hub.subscribe()).cursor;
        std::fs::write(&probe, "x").unwrap();
        assert!(
            eventually(|| hub.materialize(cursor).entries.iter().any(|e| e.canonical == probe)),
            "events inside a declared alias that appeared before arm must pass scope filtering"
        );
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn event_walk_under_dotdot_root_prunes_backlink_cycle_to_root() {
        for create_ws_before_scope in [true, false] {
            let (_tmp, parent) = resolved_tempdir();
            if create_ws_before_scope {
                std::fs::create_dir(parent.join("ws")).unwrap();
            }
            std::fs::write(parent.join("Stable.bsl"), "before").unwrap();
            let root = parent.join("ws/..");

            let hub = WorkspaceChangeHub::start_manual(
                vec![WatchTarget::recursive(root.clone())],
                vec![],
                ExcludedPaths::default(),
            );
            let cursor = hub.drain(hub.subscribe()).cursor;
            if !create_ws_before_scope {
                std::fs::create_dir(parent.join("ws")).unwrap();
            }
            let incoming = root.join("incoming");
            std::fs::create_dir(&incoming).unwrap();
            std::os::unix::fs::symlink("..", incoming.join("back")).unwrap();

            let rewatch = hub.inner.ingest_event(Ok(Event::new(EventKind::Modify(
                watch_backend::event::ModifyKind::Name(watch_backend::event::RenameMode::To),
            ))
            .add_path(incoming.clone())));
            assert!(
                !rewatch.contains(&incoming.join("back")),
                "backlink to a root ending in `..` (create_before={create_ws_before_scope}) must be pruned as a cycle: {rewatch:?}"
            );
            assert!(
                !hub.materialize(cursor)
                    .entries
                    .iter()
                    .any(|e| e.raw == incoming.join("back/Stable.bsl")),
                "files reached only through a backlink cycle to the root must not be emitted"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn door_discovery_does_not_enter_excluded_cache_via_parent_symlink() {
        let (_dw, ws) = resolved_tempdir();
        let (_ds, shared) = resolved_tempdir();
        let src = ws.join("src");
        let cache = ws.join(".build");
        std::fs::create_dir(&src).unwrap();
        std::fs::create_dir(&cache).unwrap();
        std::os::unix::fs::symlink("..", src.join("up")).unwrap();
        std::os::unix::fs::symlink(&shared, cache.join("door")).unwrap();

        let refusals = RefusedWatches::none();
        let hub = WorkspaceChangeHub::start_seamed(
            vec![WatchTarget::recursive(src)],
            DEFAULT_CAPACITY,
            Duration::from_secs(3600),
            false,
            None,
            Some(refusals.as_refusal()),
            vec![cache],
            PollConfig::PRODUCTION,
            BlindPollSeam::default(),
        );
        assert!(hub.wait_until_watching());
        assert_eq!(
            refusals.arms_of(&shared),
            0,
            "an excluded cache reached via `src/up -> ..` must not be walked or have its doors armed"
        );
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn retargeting_intermediate_door_into_cache_still_discovers_declared_nested_root_doors() {
        let (_tmp, parent) = resolved_tempdir();
        let ws = parent.join("ws");
        let cache = ws.join("cache");
        let shared = parent.join("shared");
        let switch = parent.join("switch");
        for dir in
            [ws.join("plain"), cache.join("layer/ext"), parent.join("old/layer"), shared.clone()]
        {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::os::unix::fs::symlink(ws.join("plain"), parent.join("old/layer/ext")).unwrap();
        std::os::unix::fs::symlink(parent.join("old"), &switch).unwrap();
        std::os::unix::fs::symlink(&switch, ws.join("link")).unwrap();
        std::os::unix::fs::symlink(&shared, cache.join("layer/ext/door")).unwrap();

        let refusals = RefusedWatches::none();
        let hub = WorkspaceChangeHub::start_seamed(
            vec![
                WatchTarget::recursive(ws.clone()),
                WatchTarget::recursive(ws.join("link/layer/ext")),
            ],
            DEFAULT_CAPACITY,
            Duration::from_secs(3600),
            false,
            None,
            Some(refusals.as_refusal()),
            vec![cache.clone()],
            PollConfig::PRODUCTION,
            BlindPollSeam::default(),
        );
        assert!(hub.wait_until_watching());
        assert_eq!(refusals.arms_of(&shared), 0);

        std::fs::remove_file(&switch).unwrap();
        std::os::unix::fs::symlink(&cache, &switch).unwrap();
        assert!(hub.tick_now());
        assert!(
            refusals.arms_of(&shared) > 0,
            "re-arming an intermediate door into an excluded cache must still discover declared roots nested behind an excluded layer"
        );
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn event_subtree_walk_keeps_files_in_declared_roots_behind_soft_cache() {
        // Case 1: a declared alias inside an incoming directory resolves into a soft cache.
        let (_tmp, ws) = resolved_tempdir();
        let cache = ws.join("cache");
        let incoming = ws.join("incoming");
        let alias = incoming.join("ext");
        std::fs::create_dir_all(cache.join("ext")).unwrap();
        std::fs::write(cache.join("ext/Module.bsl"), "x").unwrap();
        let hub = WorkspaceChangeHub::start_manual(
            vec![WatchTarget::recursive(ws), WatchTarget::recursive(alias.clone())],
            vec![cache.clone()],
            ExcludedPaths::default(),
        );
        let cursor = hub.drain(hub.subscribe()).cursor;
        std::fs::create_dir(&incoming).unwrap();
        std::os::unix::fs::symlink(cache.join("ext"), &alias).unwrap();
        hub.inner.ingest_event(Ok(Event::new(EventKind::Modify(
            watch_backend::event::ModifyKind::Name(watch_backend::event::RenameMode::To),
        ))
        .add_path(incoming)));
        assert!(
            hub.materialize(cursor).entries.iter().any(|e| e.raw == alias.join("Module.bsl")),
            "event walk must record files inside a declared alias resolving into a soft cache"
        );

        // Case 2: an incoming subtree contains a soft cache with a carved-out root inside.
        let (_tmp2, ws2) = resolved_tempdir();
        let incoming2 = ws2.join("incoming");
        let cache2 = incoming2.join("cache");
        let ext2 = cache2.join("ext");
        std::fs::create_dir_all(&ext2).unwrap();
        let file2 = ext2.join("Module.bsl");
        std::fs::write(&file2, "x").unwrap();
        let hub2 = WorkspaceChangeHub::start_manual(
            vec![WatchTarget::recursive(ws2), WatchTarget::recursive(ext2.clone())],
            vec![cache2],
            ExcludedPaths::default(),
        );
        assert!(hub2.inner.scope().may_walk(&ext2));
        let cursor2 = hub2.drain(hub2.subscribe()).cursor;
        hub2.inner.ingest_event(Ok(Event::new(EventKind::Modify(
            watch_backend::event::ModifyKind::Name(watch_backend::event::RenameMode::To),
        ))
        .add_path(incoming2)));
        assert!(
            hub2.materialize(cursor2).entries.iter().any(|e| e.raw == file2),
            "event walk must not drop files in a carved-out root behind a soft cache"
        );
    }

    #[cfg(unix)]
    #[test]
    fn event_subtree_walk_prunes_symlinks_leaving_excluded_cache_and_refreshes_scope() {
        // Case 1: entering an excluded cache via symlink and exiting via another symlink
        // (`incoming/cache -> .build`, `.build/out -> shared`, `shared/deep -> other`)
        // must neither arm `deep` nor record `other/M.bsl`.
        let (_tmp, parent) = resolved_tempdir();
        let src = parent.join("ws/src");
        let cache = parent.join("ws/.build");
        let incoming = src.join("incoming");
        let shared = parent.join("shared");
        let other = parent.join("other");
        for dir in [&src, &cache, &shared, &other] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::os::unix::fs::symlink(&shared, cache.join("out")).unwrap();
        std::os::unix::fs::symlink(&other, shared.join("deep")).unwrap();
        std::fs::write(other.join("M.bsl"), "x").unwrap();

        let hub = WorkspaceChangeHub::start_manual(
            vec![WatchTarget::recursive(src), WatchTarget::recursive(shared.clone())],
            vec![cache.clone()],
            ExcludedPaths::default(),
        );
        let cursor = hub.drain(hub.subscribe()).cursor;
        std::fs::create_dir(&incoming).unwrap();
        std::os::unix::fs::symlink(&cache, incoming.join("cache")).unwrap();
        let dirs = hub
            .inner
            .ingest_event(Ok(Event::new(EventKind::Create(watch_backend::event::CreateKind::Any))
                .add_path(incoming.clone())));
        assert!(
            !dirs.contains(&incoming.join("cache/out/deep")),
            "symlinks leaving an excluded cache (even into an independent declared root) must not be armed: {dirs:?}"
        );
        assert!(
            !hub.materialize(cursor).entries.iter().any(|e| e.canonical == other.join("M.bsl")),
            "files reached only through an excluded cache must not be recorded"
        );

        // Case 2: a declared alias into an excluded cache appears with an incoming tree
        // while another declared root (`later`) is missing; subsequent events must still
        // pass the refreshed scope filter.
        let (_tmp2, parent2) = resolved_tempdir();
        let ws2 = parent2.join("ws");
        let inc2 = ws2.join("incoming");
        let cache2 = inc2.join("cache");
        let ext2 = cache2.join("ext");
        let alias2 = ws2.join("alias");
        let later2 = ws2.join("later");
        let shared2 = parent2.join("shared");
        std::fs::create_dir(&ws2).unwrap();
        std::fs::create_dir(&shared2).unwrap();
        std::os::unix::fs::symlink(&ext2, &alias2).unwrap();

        let hub2 = WorkspaceChangeHub::start_manual(
            vec![
                WatchTarget::recursive(ws2),
                WatchTarget::recursive(alias2.clone()),
                WatchTarget::recursive(later2),
            ],
            vec![cache2],
            ExcludedPaths::default(),
        );
        std::fs::create_dir_all(&ext2).unwrap();
        let door2 = ext2.join("door");
        std::os::unix::fs::symlink(&shared2, &door2).unwrap();
        let dirs2 = hub2
            .inner
            .ingest_event(Ok(
                Event::new(EventKind::Create(watch_backend::event::CreateKind::Any)).add_path(inc2)
            ));
        assert!(
            dirs2.contains(&alias2.join("door")),
            "carved-out root door must be discovered: {dirs2:?}"
        );

        let cursor2 = hub2.drain(hub2.subscribe()).cursor;
        let file2 = alias2.join("door/New.bsl");
        std::fs::write(&file2, "x").unwrap();
        hub2.inner
            .ingest_event(Ok(Event::new(EventKind::Create(watch_backend::event::CreateKind::Any))
                .add_path(file2.clone())));
        assert!(
            hub2.materialize(cursor2).entries.iter().any(|e| e.raw == file2),
            "subsequent events on a newly carved-out root's armed door spelling must pass scope"
        );
    }

    #[cfg(unix)]
    #[test]
    fn event_subtree_walk_handles_direct_cache_symlink_transient_alias_and_indirect_carveout() {
        // Case 1: event directory itself is a symlink to the excluded cache (`ws/incoming -> .build`)
        // with an outgoing symlink (`.build/out -> shared`) at depth 1.
        let (_t1, p1) = resolved_tempdir();
        let ws1 = p1.join("ws");
        let cache1 = ws1.join(".build");
        let shared1 = p1.join("shared");
        let link1 = ws1.join("incoming");
        std::fs::create_dir_all(&cache1).unwrap();
        std::fs::create_dir(&shared1).unwrap();
        std::os::unix::fs::symlink(&shared1, cache1.join("out")).unwrap();
        let hub1 = WorkspaceChangeHub::start_manual(
            vec![WatchTarget::recursive(ws1)],
            vec![cache1.clone()],
            ExcludedPaths::default(),
        );
        std::os::unix::fs::symlink(&cache1, &link1).unwrap();
        let dirs1 = hub1
            .inner
            .ingest_event(Ok(Event::new(EventKind::Create(watch_backend::event::CreateKind::Any))
                .add_path(link1.clone())));
        assert!(
            !dirs1.contains(&link1) && !dirs1.contains(&link1.join("out")),
            "neither a symlink to an excluded cache nor its outgoing door may be armed: {dirs1:?}"
        );

        // Case 2: unrelated directory creation while a declared alias into a soft cache is
        // transiently missing must not strip that carve-out from the live scope.
        let (_t2, ws2) = resolved_tempdir();
        let cache2 = ws2.join(".build");
        let ext2 = cache2.join("ext");
        let alias2 = ws2.join("alias");
        let new2 = ws2.join("new");
        std::fs::create_dir_all(&ext2).unwrap();
        std::os::unix::fs::symlink(&ext2, &alias2).unwrap();
        let hub2 = WorkspaceChangeHub::start_manual(
            vec![WatchTarget::recursive(ws2), WatchTarget::recursive(alias2)],
            vec![cache2],
            ExcludedPaths::default(),
        );
        let create = |p: &Path| {
            hub2.inner.ingest_event(Ok(Event::new(EventKind::Create(
                watch_backend::event::CreateKind::Any,
            ))
            .add_path(p.to_path_buf())))
        };
        std::fs::remove_dir(&ext2).unwrap();
        std::fs::create_dir(&new2).unwrap();
        create(&new2);
        std::fs::create_dir(&ext2).unwrap();
        create(&ext2);
        let cursor2 = hub2.drain(hub2.subscribe()).cursor;
        let file2 = ext2.join("M.bsl");
        std::fs::write(&file2, "x").unwrap();
        create(&file2);
        assert!(
            hub2.materialize(cursor2).entries.iter().any(|e| e.canonical == file2),
            "transient absence of a declared alias must not drop its carve-out on unrelated events"
        );

        // Case 3: declared alias becomes valid via a symlink inside an arriving directory
        // (`ws/alias -> ws/incoming/link/ext`, `ws/incoming/link -> ws/.build`).
        let (_t3, p3) = resolved_tempdir();
        let ws3 = p3.join("ws");
        let cache3 = ws3.join(".build");
        let ext3 = cache3.join("ext");
        let inc3 = ws3.join("incoming");
        let alias3 = ws3.join("alias");
        let shared3 = p3.join("shared");
        std::fs::create_dir_all(&ext3).unwrap();
        std::fs::create_dir(&shared3).unwrap();
        std::fs::write(ext3.join("M.bsl"), "x").unwrap();
        std::os::unix::fs::symlink(&shared3, ext3.join("door")).unwrap();
        std::os::unix::fs::symlink(inc3.join("link/ext"), &alias3).unwrap();
        let hub3 = WorkspaceChangeHub::start_manual(
            vec![WatchTarget::recursive(ws3), WatchTarget::recursive(alias3)],
            vec![cache3.clone()],
            ExcludedPaths::default(),
        );
        let cursor3 = hub3.drain(hub3.subscribe()).cursor;
        std::fs::create_dir(&inc3).unwrap();
        std::os::unix::fs::symlink(&cache3, inc3.join("link")).unwrap();
        let dirs3 = hub3.inner.ingest_event(Ok(Event::new(EventKind::Modify(
            watch_backend::event::ModifyKind::Name(watch_backend::event::RenameMode::To),
        ))
        .add_path(inc3)));
        assert!(
            hub3.materialize(cursor3).entries.iter().any(|e| e.canonical == ext3.join("M.bsl")),
            "file in a declared root reached through an arriving link must be recorded"
        );
        assert!(
            dirs3.iter().any(|d| d.canonicalize().ok().as_ref() == Some(&shared3)),
            "door in a declared root reached through an arriving link must be queued: {dirs3:?}"
        );

        // Case 4: declared root behind a soft-excluded cache links to its physical parent
        // (`incoming/cache/link/ext` with `link -> p` and `p/ext/up -> ..`); the separate
        // carved-out walk must not inherit `p` from the pruned outer walk.
        let (_t4, ws4) = resolved_tempdir();
        let (_tp4, p4) = resolved_tempdir();
        let inc4 = ws4.join("incoming");
        let cache4 = inc4.join("cache");
        let ext4 = cache4.join("link/ext");
        let hub4 = WorkspaceChangeHub::start_manual(
            vec![WatchTarget::recursive(ws4), WatchTarget::recursive(ext4.clone())],
            vec![cache4.clone()],
            ExcludedPaths::default(),
        );
        let cursor4 = hub4.drain(hub4.subscribe()).cursor;
        std::fs::create_dir_all(&cache4).unwrap();
        std::fs::create_dir(p4.join("ext")).unwrap();
        std::fs::write(p4.join("M.bsl"), "x").unwrap();
        std::os::unix::fs::symlink(&p4, cache4.join("link")).unwrap();
        std::os::unix::fs::symlink("..", p4.join("ext/up")).unwrap();
        let dirs4 = hub4.inner.ingest_event(Ok(Event::new(EventKind::Modify(
            watch_backend::event::ModifyKind::Name(watch_backend::event::RenameMode::To),
        ))
        .add_path(inc4)));
        assert!(
            dirs4.contains(&ext4.join("up"))
                && hub4.materialize(cursor4).entries.iter().any(|e| e.canonical == p4.join("M.bsl")),
            "carved-out root behind a pruned soft cache must start its own cycle boundary: {dirs4:?}"
        );

        // Case 5: a hard-excluded symlink (`ignored -> p`) under an arriving directory must
        // never be treated as a soft hole or trigger a walk of an independent declared root `p/lib`.
        let (_t5, d5) = resolved_tempdir();
        let w5 = d5.join("ws");
        let i5 = w5.join("incoming");
        let p5 = d5.join("p");
        let r5 = p5.join("lib");
        std::fs::create_dir_all(&i5).unwrap();
        std::fs::create_dir_all(&r5).unwrap();
        std::fs::write(r5.join("M.bsl"), "x").unwrap();
        let h5 = WorkspaceChangeHub::start_manual(
            vec![WatchTarget::recursive(w5.clone()), WatchTarget::recursive(r5.clone())],
            vec![w5.join(".build")],
            ExcludedPaths::default().with_patterns(&w5, ["ignored"]).unwrap(),
        );
        let c5 = h5.drain(h5.subscribe()).cursor;
        std::os::unix::fs::symlink(&p5, i5.join("ignored")).unwrap();
        let dirs5 = h5
            .inner
            .ingest_event(Ok(
                Event::new(EventKind::Create(watch_backend::event::CreateKind::Any)).add_path(i5)
            ));
        assert!(
            h5.materialize(c5).entries.is_empty() && !dirs5.contains(&r5),
            "hard-excluded symlink must not trigger walking an independent declared root: {dirs5:?}"
        );

        // Case 6: a declared alias whose intermediate symlink chain passes through a pruned
        // soft cache and exits to an external target (`ws/alias -> incoming/cache/link/ext`,
        // `cache/link -> p`) must still be walked when `incoming` arrives.
        let (_t6, d6) = resolved_tempdir();
        let w6 = d6.join("ws");
        let i6 = w6.join("incoming");
        let k6 = i6.join("cache");
        let a6 = w6.join("alias");
        let p6 = d6.join("p");
        let f6 = p6.join("ext/M.bsl");
        std::fs::create_dir(&w6).unwrap();
        std::fs::create_dir_all(p6.join("ext")).unwrap();
        std::fs::write(&f6, "x").unwrap();
        std::os::unix::fs::symlink(k6.join("link/ext"), &a6).unwrap();
        let h6 = WorkspaceChangeHub::start_manual(
            vec![WatchTarget::recursive(w6), WatchTarget::recursive(a6.clone())],
            vec![k6.clone()],
            ExcludedPaths::default(),
        );
        let c6 = h6.drain(h6.subscribe()).cursor;
        std::fs::create_dir_all(&k6).unwrap();
        std::os::unix::fs::symlink(&p6, k6.join("link")).unwrap();
        assert!(a6.is_dir());
        h6.inner.ingest_event(Ok(Event::new(EventKind::Modify(
            watch_backend::event::ModifyKind::Name(watch_backend::event::RenameMode::To),
        ))
        .add_path(i6)));
        assert!(
            h6.materialize(c6).entries.iter().any(|e| e.canonical == f6),
            "declared alias traversing a pruned soft cache via intermediate symlink must be walked"
        );

        // Case 7: transiently unlinking a declared alias with `[source].exclude` rules keeps
        // those exclusion bindings on its physical target even when another alias newly resolves.
        let (_t7, w7) = resolved_tempdir();
        let k7 = w7.join(".build");
        let e7 = k7.join("ext");
        let e7b = k7.join("ext2");
        let a7 = w7.join("alias");
        let a7b = w7.join("alias2");
        let f7 = e7.join("private/M.bsl");
        std::fs::create_dir_all(e7.join("private")).unwrap();
        std::os::unix::fs::symlink(&e7, &a7).unwrap();
        std::os::unix::fs::symlink(&e7b, &a7b).unwrap();
        let h7 = WorkspaceChangeHub::start_manual(
            vec![
                WatchTarget::recursive(w7.clone()),
                WatchTarget::recursive(a7.clone()),
                WatchTarget::recursive(a7b),
            ],
            vec![k7],
            ExcludedPaths::default().with_patterns(&w7, ["alias/private/**"]).unwrap(),
        );
        assert!(!h7.inner.scope().may_record(&f7));
        let c7 = h7.drain(h7.subscribe()).cursor;
        std::fs::remove_file(&a7).unwrap();
        std::fs::write(&f7, "x").unwrap();
        h7.inner
            .ingest_event(Ok(Event::new(EventKind::Create(watch_backend::event::CreateKind::Any))
                .add_path(f7.clone())));
        assert!(
            h7.materialize(c7).entries.is_empty(),
            "user exclusion bound via a transiently unlinked alias must still reject files"
        );
        std::fs::create_dir_all(&e7b).unwrap();
        h7.inner
            .ingest_event(Ok(
                Event::new(EventKind::Create(watch_backend::event::CreateKind::Any)).add_path(e7b)
            ));
        assert!(
            !h7.inner.scope().may_record(&f7),
            "refreshing scope for a sibling alias must keep user exclusion bindings for absent aliases"
        );

        // Case 8: a soft-excluded regular file (such as a git worktree `.git` file) must not
        // be emitted when its parent directory arrives.
        let (_t8, w8) = resolved_tempdir();
        let f8 = w8.join(".git");
        std::fs::write(&f8, "gitdir: ../repo/.git/worktrees/w").unwrap();
        let h8 = WorkspaceChangeHub::start_manual(
            vec![WatchTarget::recursive(w8.clone())],
            vec![f8.clone()],
            ExcludedPaths::default(),
        );
        let c8 = h8.drain(h8.subscribe()).cursor;
        assert!(h8.inner.scope().is_excluded(&f8));
        h8.inner
            .ingest_event(Ok(
                Event::new(EventKind::Create(watch_backend::event::CreateKind::Any)).add_path(w8)
            ));
        assert!(
            h8.materialize(c8).entries.is_empty(),
            "soft-excluded regular file must be skipped during arriving directory walk"
        );

        // Case 9: retargeting a declared alias into a soft cache via `tick_now()` must keep
        // the carved-out target live if the alias is then transiently removed.
        let (_t9, d9) = resolved_tempdir();
        let w9 = d9.join("ws");
        let k9 = w9.join(".build");
        let b9 = k9.join("ext");
        let a9 = d9.join("alias");
        let old9 = d9.join("old");
        std::fs::create_dir_all(&b9).unwrap();
        std::fs::create_dir(&old9).unwrap();
        std::os::unix::fs::symlink(&old9, &a9).unwrap();
        let h9 = WorkspaceChangeHub::start_seamed(
            vec![WatchTarget::recursive(w9), WatchTarget::recursive(a9.clone())],
            DEFAULT_CAPACITY,
            Duration::from_secs(3600),
            false,
            None,
            None,
            vec![k9],
            PollConfig::PRODUCTION,
            BlindPollSeam::default(),
        );
        assert!(h9.wait_until_watching());
        std::fs::remove_file(&a9).unwrap();
        std::os::unix::fs::symlink(&b9, &a9).unwrap();
        assert!(h9.tick_now());
        assert!(h9.inner.scope().may_walk(&b9));
        std::fs::remove_file(&a9).unwrap();
        let f9 = b9.join("M.bsl");
        let c9 = h9.drain(h9.subscribe()).cursor;
        std::fs::write(&f9, "x").unwrap();
        h9.inner
            .ingest_event(Ok(Event::new(EventKind::Create(watch_backend::event::CreateKind::Any))
                .add_path(f9.clone())));
        assert!(
            h9.inner.scope().may_walk(&b9)
                && h9.materialize(c9).entries.iter().any(|e| e.canonical == f9),
            "events while a declared alias is transiently absent must not mutate scope"
        );
        h9.shutdown();

        // Case 10: a declared alias pointing directly to an arriving soft-excluded symlink
        // (`ws/alias -> ws/incoming/cache`, `cache -> p/ext`) must be walked when `incoming` arrives.
        let (_t10, d10) = resolved_tempdir();
        let w10 = d10.join("ws");
        let i10 = w10.join("incoming");
        let k10 = i10.join("cache");
        let a10 = w10.join("alias");
        let p10 = d10.join("p");
        let f10 = p10.join("ext/M.bsl");
        std::fs::create_dir(&w10).unwrap();
        std::fs::create_dir_all(p10.join("ext")).unwrap();
        std::fs::write(&f10, "x").unwrap();
        std::os::unix::fs::symlink(&k10, &a10).unwrap();
        let h10 = WorkspaceChangeHub::start_manual(
            vec![WatchTarget::recursive(w10), WatchTarget::recursive(a10.clone())],
            vec![k10.clone()],
            ExcludedPaths::default(),
        );
        let c10 = h10.drain(h10.subscribe()).cursor;
        std::fs::create_dir_all(&i10).unwrap();
        std::os::unix::fs::symlink(p10.join("ext"), &k10).unwrap();
        assert!(a10.is_dir());
        h10.inner.ingest_event(Ok(Event::new(EventKind::Modify(
            watch_backend::event::ModifyKind::Name(watch_backend::event::RenameMode::To),
        ))
        .add_path(i10)));
        assert!(
            h10.materialize(c10).entries.iter().any(|e| e.canonical == f10),
            "declared alias chained directly onto an arriving soft-excluded symlink must be walked"
        );

        // Case 11: transient removal and restoration of a declared alias around an unrelated
        // excluded-path event must keep nested soft exclusions via the alias intact.
        let (_t12, w12) = resolved_tempdir();
        let a12 = w12.join("alias");
        let r12 = w12.join("real");
        let k12 = w12.join("target");
        let g12 = w12.join(".git");
        std::fs::create_dir_all(r12.join("cache")).unwrap();
        std::os::unix::fs::symlink(&r12, &a12).unwrap();
        std::os::unix::fs::symlink(r12.join("cache"), &k12).unwrap();
        let h12 = WorkspaceChangeHub::start_manual(
            vec![WatchTarget::recursive(w12), WatchTarget::recursive(a12.clone())],
            vec![k12, g12.clone()],
            ExcludedPaths::default(),
        );
        let f12 = a12.join("cache/X.bsl");
        assert!(h12.inner.scope().is_excluded(&f12));
        std::fs::remove_file(&a12).unwrap();
        std::fs::create_dir(&g12).unwrap();
        h12.inner
            .ingest_event(Ok(
                Event::new(EventKind::Create(watch_backend::event::CreateKind::Any)).add_path(g12)
            ));
        std::os::unix::fs::symlink(&r12, &a12).unwrap();
        let c12 = h12.drain(h12.subscribe()).cursor;
        std::fs::write(&f12, "x").unwrap();
        h12.inner
            .ingest_event(Ok(
                Event::new(EventKind::Create(watch_backend::event::CreateKind::Any)).add_path(f12)
            ));
        assert!(
            h12.materialize(c12).entries.is_empty(),
            "restored alias must retain soft exclusion on its nested cache"
        );

        // Case 12: replacing an unlinked alias's old target with a symlink into a soft exclusion
        // must never carve out that soft exclusion.
        let (_t13, w13) = resolved_tempdir();
        let a13 = w13.join("alias");
        let v13 = w13.join("vendor");
        let k13 = w13.join("target");
        std::fs::create_dir(&v13).unwrap();
        std::os::unix::fs::symlink(&v13, &a13).unwrap();
        let h13 = WorkspaceChangeHub::start_manual(
            vec![WatchTarget::recursive(w13), WatchTarget::recursive(a13.clone())],
            vec![k13.clone()],
            ExcludedPaths::default(),
        );
        let c13 = h13.drain(h13.subscribe()).cursor;
        std::fs::remove_file(a13).unwrap();
        std::fs::remove_dir(&v13).unwrap();
        std::fs::create_dir(&k13).unwrap();
        std::os::unix::fs::symlink(&k13, &v13).unwrap();
        let f13 = k13.join("writer.lease");
        std::fs::write(&f13, "x").unwrap();
        h13.inner
            .ingest_event(Ok(
                Event::new(EventKind::Create(watch_backend::event::CreateKind::Any)).add_path(f13)
            ));
        assert!(
            h13.materialize(c13).entries.is_empty(),
            "old target of an absent alias redirected into a soft exclusion must stay excluded"
        );

        // Case 13: transient creation/removal of a soft-exclusion symlink onto an in-scope dir
        // must not silently swallow Modify events inside that dir without notifying consumers.
        let (_t14, w14) = resolved_tempdir();
        let k14 = w14.join("target");
        let l14 = w14.join("lib");
        let f14 = l14.join("M.bsl");
        std::fs::create_dir(&l14).unwrap();
        std::fs::write(&f14, "old").unwrap();
        let h14 = WorkspaceChangeHub::start_manual(
            vec![WatchTarget::recursive(w14)],
            vec![k14.clone()],
            ExcludedPaths::default(),
        );
        let c14 = h14.drain(h14.subscribe()).cursor;
        std::os::unix::fs::symlink(&l14, &k14).unwrap();
        h14.inner
            .ingest_event(Ok(Event::new(EventKind::Create(watch_backend::event::CreateKind::Any))
                .add_path(k14.clone())));
        std::fs::write(&f14, "new").unwrap();
        h14.inner
            .ingest_event(Ok(Event::new(EventKind::Modify(watch_backend::event::ModifyKind::Any))
                .add_path(f14.clone())));
        std::fs::remove_file(&k14).unwrap();
        h14.inner
            .ingest_event(Ok(
                Event::new(EventKind::Remove(watch_backend::event::RemoveKind::Any)).add_path(k14)
            ));
        let b14 = h14.materialize(c14);
        assert!(
            b14.rescan_required || b14.entries.iter().any(|e| e.canonical == f14),
            "temporary soft-exclusion symlink must not hide file edits without rescan"
        );

        // Case 14: removing the physical directory behind an excluded symlink (`target -> artifacts`)
        // must stay excluded and not emit a spurious removal of sources.
        let (_t15, w15) = resolved_tempdir();
        let k15 = w15.join("target");
        let d15 = w15.join("artifacts");
        std::fs::create_dir(&d15).unwrap();
        std::os::unix::fs::symlink(&d15, &k15).unwrap();
        let h15 = WorkspaceChangeHub::start_manual(
            vec![WatchTarget::recursive(w15)],
            vec![k15.clone()],
            ExcludedPaths::default(),
        );
        let c15 = h15.drain(h15.subscribe()).cursor;
        assert!(h15.inner.scope().is_excluded(&d15));
        std::fs::remove_dir(&d15).unwrap();
        h15.inner.ingest_event(Ok(Event::new(EventKind::Remove(
            watch_backend::event::RemoveKind::Folder,
        ))
        .add_path(d15)));
        assert!(
            h15.materialize(c15).entries.is_empty(),
            "removing the target of a soft-excluded symlink must not emit a source removal"
        );

        // Case 15: a declared alias pointing directly to an arriving soft-excluded REAL
        // directory (`ws/alias -> ws/incoming/cache`) must be walked when `incoming` arrives.
        let (_t16, d16) = resolved_tempdir();
        let w16 = d16.join("ws");
        let i16 = w16.join("incoming");
        let k16 = i16.join("cache");
        let a16 = w16.join("alias");
        let f16 = k16.join("M.bsl");
        std::fs::create_dir(&w16).unwrap();
        std::os::unix::fs::symlink(&k16, &a16).unwrap();
        let h16 = WorkspaceChangeHub::start_manual(
            vec![WatchTarget::recursive(w16), WatchTarget::recursive(a16.clone())],
            vec![k16.clone()],
            ExcludedPaths::default(),
        );
        let c16 = h16.drain(h16.subscribe()).cursor;
        std::fs::create_dir_all(&k16).unwrap();
        std::fs::write(&f16, "x").unwrap();
        h16.inner.ingest_event(Ok(Event::new(EventKind::Modify(
            watch_backend::event::ModifyKind::Name(watch_backend::event::RenameMode::To),
        ))
        .add_path(i16)));
        assert!(
            h16.materialize(c16).entries.iter().any(|e| e.canonical == f16),
            "declared alias pointing directly to an arriving soft-excluded real directory must be walked"
        );
    }

    #[cfg(unix)]
    #[test]
    fn event_subtree_walk_prunes_excluded_cache_reached_via_parent_symlink() {
        let (_tmp, parent) = resolved_tempdir();
        let src = parent.join("ws/src");
        let cache = parent.join("ws/.build");
        let incoming = src.join("incoming");
        let shared = parent.join("shared");
        for dir in [&src, &cache, &shared] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::os::unix::fs::symlink(&shared, cache.join("door")).unwrap();
        let hub = WorkspaceChangeHub::start_manual(
            vec![WatchTarget::recursive(src)],
            vec![cache],
            ExcludedPaths::default(),
        );
        std::fs::create_dir(&incoming).unwrap();
        std::os::unix::fs::symlink("../..", incoming.join("up")).unwrap();

        let dirs = hub.inner.ingest_event(Ok(Event::new(EventKind::Modify(
            watch_backend::event::ModifyKind::Name(watch_backend::event::RenameMode::To),
        ))
        .add_path(incoming.clone())));
        assert!(
            !dirs.contains(&incoming.join("up/.build/door")),
            "event subtree walk must prune soft excluded caches reached via parent symlinks: {dirs:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn door_moved_out_and_back_during_disk_transaction_is_rearmed_on_tick() {
        let (_dw, ws) = resolved_tempdir();
        let (_ds, staging) = resolved_tempdir();
        let (_de, ext) = resolved_tempdir();
        std::os::unix::fs::symlink(&ext, ws.join("lib")).unwrap();

        let hub = WorkspaceChangeHub::start_targets_with_period(
            vec![WatchTarget::recursive(ws.clone())],
            Duration::from_secs(3600),
        );
        assert!(hub.wait_until_watching());
        let cursor = hub.drain(hub.subscribe()).cursor;

        let gate = hub.disk_gate();
        let mut writer = gate.begin_write(Duration::from_secs(1), &|| false).unwrap();
        writer.mark_writing();
        std::fs::rename(ws.join("lib"), staging.join("lib")).unwrap();
        assert!(eventually(|| hub.inner.watches_reconcile_needed.swap(false, Ordering::AcqRel)));
        std::fs::rename(staging.join("lib"), ws.join("lib")).unwrap();
        assert!(eventually(|| hub.inner.watches_reconcile_needed.load(Ordering::Acquire)));
        writer.finish();
        hub.reconcile_after_disk_transaction();
        assert!(hub.tick_now());
        let cursor = hub.drain(cursor).cursor;

        std::fs::write(ext.join("Later.bsl"), "Процедура П() КонецПроцедуры").unwrap();
        assert!(
            eventually(|| {
                hub.materialize(cursor).entries.iter().any(|e| e.raw.ends_with("Later.bsl"))
            }),
            "a door moved out and back during a disk transaction must be re-armed on tick"
        );
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn first_recursive_arm_of_new_external_door_notes_arming_window() {
        let (_dw, ws) = resolved_tempdir();
        let (_de, ext) = resolved_tempdir();
        let hub = WorkspaceChangeHub::start_targets_with_period(
            vec![WatchTarget::recursive(ws.clone())],
            Duration::from_secs(3600),
        );
        assert!(hub.wait_until_watching());
        let cursor = hub.drain(hub.subscribe()).cursor;

        std::os::unix::fs::symlink(&ext, ws.join("ext")).unwrap();
        assert!(
            eventually(|| hub.materialize(cursor).rescan_required),
            "first recursive arm of a newly discovered external door must flag an arming window"
        );
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn retargeting_external_door_into_soft_cache_disarms_and_never_arms_cache() {
        let (_tmp, parent) = resolved_tempdir();
        let ws = parent.join("ws");
        let cache = ws.join("cache");
        let outside1 = parent.join("outside1");
        let outside2 = parent.join("outside2");
        let switch = parent.join("switch");
        for dir in [&ws, &cache, &outside1, &outside2] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::os::unix::fs::symlink(&outside1, &switch).unwrap();
        std::os::unix::fs::symlink(&switch, ws.join("door")).unwrap();

        let refusals = RefusedWatches::none();
        let hub = WorkspaceChangeHub::start_seamed(
            vec![WatchTarget::recursive(ws)],
            DEFAULT_CAPACITY,
            Duration::from_secs(3600),
            false,
            None,
            Some(refusals.as_refusal()),
            vec![cache.clone()],
            PollConfig::PRODUCTION,
            BlindPollSeam::default(),
        );
        assert!(hub.wait_until_watching());
        assert!(refusals.arms_of(&outside1) > 0);
        assert_eq!(refusals.arms_of(&cache), 0);

        std::fs::remove_file(&switch).unwrap();
        std::os::unix::fs::symlink(&cache, &switch).unwrap();
        // Even before a tick runs `rearm_doors_that_moved`, a defensive `rearm` of other
        // declared roots must check the door's current target and never arm the cache.
        assert!(hub.rearm(
            vec![
                WatchTarget::recursive(parent.join("ws")),
                WatchTarget::recursive(outside2.clone())
            ],
            Duration::from_secs(10),
        ));
        assert_eq!(
            refusals.arms_of(&cache),
            0,
            "re-arming unrelated declared roots before tick must not arm a door retargeted into an exclusion"
        );
        assert!(hub.tick_now());
        assert_eq!(
            refusals.arms_of(&cache),
            0,
            "retargeting an external door into a soft exclusion must disarm it without arming the cache"
        );
        assert!(hub.rearm(vec![WatchTarget::recursive(parent.join("ws"))], Duration::from_secs(10)));
        assert_eq!(
            refusals.arms_of(&cache),
            0,
            "re-arming declared roots after tick must keep the excluded door disarmed"
        );

        std::fs::remove_file(&switch).unwrap();
        std::os::unix::fs::symlink(&outside2, &switch).unwrap();
        assert!(hub.tick_now());
        assert!(
            refusals.arms_of(&outside2) > 0,
            "moving the door back out of the soft exclusion must re-arm it on the next tick"
        );
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn moving_soft_excluded_cache_into_workspace_walks_carved_out_declared_root() {
        let (_tmp, parent) = resolved_tempdir();
        let ws = parent.join("ws");
        let cache = ws.join("cache");
        let carved = cache.join("ext");
        let staging = parent.join("staging");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(staging.join("ext")).unwrap();
        std::fs::write(staging.join("ext/Module.bsl"), "x").unwrap();

        let hub = WorkspaceChangeHub::start_manual(
            vec![WatchTarget::recursive(ws), WatchTarget::recursive(carved.clone())],
            vec![cache.clone()],
            ExcludedPaths::default(),
        );
        let cursor = hub.drain(hub.subscribe()).cursor;

        std::fs::rename(&staging, &cache).unwrap();
        let rewatch = hub.inner.ingest_event(Ok(Event::new(EventKind::Modify(
            watch_backend::event::ModifyKind::Name(watch_backend::event::RenameMode::To),
        ))
        .add_path(cache.clone())));
        let expected = carved.join("Module.bsl");
        assert!(
            hub.materialize(cursor).entries.iter().any(|e| e.canonical == expected),
            "moving an excluded cache directory into place must still walk carved-out declared roots inside it"
        );
        assert!(
            rewatch.contains(&carved),
            "carved-out declared root inside an arriving soft exclusion must be queued for rewatch"
        );
    }

    #[cfg(unix)]
    #[test]
    fn removing_first_sibling_alias_rediscovers_shared_door_on_tick() {
        let (_tmp, parent) = resolved_tempdir();
        let ws = parent.join("ws");
        let shared = parent.join("shared");
        let ext = parent.join("ext");
        for dir in [&ws, &shared, &ext] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::os::unix::fs::symlink(&ext, shared.join("lib")).unwrap();
        std::os::unix::fs::symlink(&shared, ws.join("a")).unwrap();
        std::os::unix::fs::symlink(&shared, ws.join("b")).unwrap();

        let armed_spellings: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&armed_spellings);
        let seams: WatchRefusal = Arc::new(WatchSeams {
            refuses: Box::new(move |path: &Path| {
                recorded.lock().unwrap().push(path.to_path_buf());
                false
            }),
            disarmed: Box::new(|_| {}),
        });
        let hub = WorkspaceChangeHub::start_seamed(
            vec![WatchTarget::recursive(ws.clone())],
            DEFAULT_CAPACITY,
            Duration::from_secs(3600),
            false,
            None,
            Some(seams),
            vec![],
            PollConfig::PRODUCTION,
            BlindPollSeam::default(),
        );
        assert!(hub.wait_until_watching());
        let lib_spellings: Vec<PathBuf> = armed_spellings
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.ends_with("lib"))
            .cloned()
            .collect();
        assert_eq!(
            lib_spellings.len(),
            1,
            "startup discovery deduplicates `ws/a/lib` and `ws/b/lib` to a single watch: {lib_spellings:?}"
        );
        let armed_alias =
            if lib_spellings[0] == ws.join("a/lib") { ws.join("a") } else { ws.join("b") };
        let surviving_lib =
            if armed_alias == ws.join("a") { ws.join("b/lib") } else { ws.join("a/lib") };

        std::fs::remove_file(&armed_alias).unwrap();
        assert!(hub.tick_now());
        assert!(
            armed_spellings.lock().unwrap().contains(&surviving_lib),
            "dropping the alias that held the deduplicated door watch must re-discover it through the surviving sibling alias"
        );
        let cursor = hub.drain(hub.subscribe()).cursor;
        std::fs::write(ext.join("AfterDrop.bsl"), "x").unwrap();
        assert!(
            eventually(|| {
                hub.materialize(cursor).entries.iter().any(|e| e.raw.ends_with("AfterDrop.bsl"))
            }),
            "events through the surviving sibling alias must arrive after the first alias is removed"
        );
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn non_recursive_marker_watch_does_not_suppress_recursive_door_arm() {
        let (_tmp, parent) = resolved_tempdir();
        let ws = parent.join("ws");
        let ext = parent.join("ext");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(ext.join("sub")).unwrap();
        let door = ws.join("P");
        std::os::unix::fs::symlink(&ext, &door).unwrap();

        let refusals = RefusedWatches::refusing(vec![door.clone()]);
        let hub = WorkspaceChangeHub::start_seamed(
            vec![WatchTarget::recursive(ws), WatchTarget { path: door.clone(), recursive: false }],
            DEFAULT_CAPACITY,
            Duration::from_secs(3600),
            false,
            None,
            Some(refusals.as_refusal()),
            vec![],
            PollConfig::PRODUCTION,
            BlindPollSeam::default(),
        );
        assert!(hub.wait_until_watching());
        refusals.allow(&door);
        assert!(hub.tick_now());
        let cursor = hub.drain(hub.subscribe()).cursor;

        std::fs::write(ext.join("sub/Deep.bsl"), "x").unwrap();
        assert!(
            eventually(|| {
                hub.materialize(cursor).entries.iter().any(|e| e.raw.ends_with("Deep.bsl"))
            }),
            "a non-recursive marker watch on a symlink door must not prevent or downgrade recursive door coverage"
        );
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn unrelated_door_removal_does_not_drop_scope_of_temporarily_absent_alias() {
        let (_tmp, parent) = resolved_tempdir();
        let ws = parent.join("ws");
        let cache = ws.join("cache");
        let ext = cache.join("ext");
        let other = parent.join("other");
        let alias = parent.join("alias");
        for dir in [&ext, &other] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::os::unix::fs::symlink(&ext, &alias).unwrap();
        std::os::unix::fs::symlink(&other, ws.join("door")).unwrap();

        let hub = WorkspaceChangeHub::start_seamed(
            vec![WatchTarget::recursive(ws.clone()), WatchTarget::recursive(alias.clone())],
            DEFAULT_CAPACITY,
            Duration::from_secs(3600),
            false,
            None,
            None,
            vec![cache],
            PollConfig::PRODUCTION,
            BlindPollSeam::default(),
        );
        assert!(hub.wait_until_watching());
        assert!(hub.inner.scope().may_walk(&ext));

        std::fs::remove_file(&alias).unwrap();
        std::fs::remove_file(ws.join("door")).unwrap();
        assert!(hub.tick_now());
        std::os::unix::fs::symlink(&ext, &alias).unwrap();
        assert!(hub.tick_now());
        assert!(
            hub.inner.scope().may_walk(&ext),
            "removing an unrelated door while an absorbed alias is transiently absent must not overwrite scope"
        );
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn arming_window_is_noted_after_nested_doors_beneath_new_door_are_armed() {
        let (_tmp, parent) = resolved_tempdir();
        let ws = parent.join("ws");
        let ext = parent.join("ext");
        let shared = parent.join("shared");
        for dir in [&ws, &ext, &shared] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let door = ws.join("door");
        let nested_lib = door.join("lib");
        let ext_for_seam = ext.clone();
        let shared_for_seam = shared.clone();
        let door_for_seam = door.clone();
        let lib_for_seam = nested_lib.clone();
        let entered = Arc::new(std::sync::Barrier::new(2));
        let release = Arc::new(std::sync::Barrier::new(2));
        let entered_seam = Arc::clone(&entered);
        let release_seam = Arc::clone(&release);
        let created_nested = Arc::new(AtomicBool::new(false));
        let seams: WatchRefusal = Arc::new(WatchSeams {
            refuses: Box::new(move |path: &Path| {
                if path == door_for_seam && !created_nested.swap(true, Ordering::AcqRel) {
                    let _ = std::os::unix::fs::symlink(&shared_for_seam, ext_for_seam.join("lib"));
                } else if path == lib_for_seam {
                    entered_seam.wait();
                    release_seam.wait();
                }
                false
            }),
            disarmed: Box::new(|_| {}),
        });
        let hub = WorkspaceChangeHub::start_seamed(
            vec![WatchTarget::recursive(ws)],
            DEFAULT_CAPACITY,
            Duration::from_secs(3600),
            false,
            None,
            Some(seams),
            vec![],
            PollConfig::PRODUCTION,
            BlindPollSeam::default(),
        );
        assert!(hub.wait_until_watching());
        let cursor = hub.drain(hub.subscribe()).cursor;

        std::os::unix::fs::symlink(&ext, &door).unwrap();
        entered.wait();
        let mid = hub.drain(cursor);
        let file = shared.join("M.bsl");
        std::fs::write(&file, "x").unwrap();
        release.wait();
        assert!(hub.tick_now());
        let after = hub.materialize(mid.cursor);
        assert!(
            after.rescan_required || after.entries.iter().any(|e| e.canonical == file),
            "consumer draining before nested door arms must still observe rescan_required or the file write"
        );
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn rescope_while_door_target_is_transiently_moved_rearms_door_on_return() {
        let (_tmp, parent) = resolved_tempdir();
        let ws = parent.join("ws");
        let outside = parent.join("outside");
        let parked = parent.join("parked");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(outside.join("tree")).unwrap();
        std::os::unix::fs::symlink(outside.join("tree"), ws.join("door")).unwrap();

        let hub = WorkspaceChangeHub::start_targets_with_period(
            vec![WatchTarget::recursive(ws)],
            Duration::from_secs(3600),
        );
        assert!(hub.wait_until_watching());

        std::fs::rename(&outside, &parked).unwrap();
        assert!(hub.rescope(
            ExcludedPaths::new([parent.join("unused")]),
            1,
            Duration::from_secs(10),
        ));
        std::fs::rename(&parked, &outside).unwrap();
        assert!(hub.tick_now());

        let cursor = hub.drain(hub.subscribe()).cursor;
        std::fs::write(outside.join("tree/M.bsl"), "x").unwrap();
        assert!(
            eventually(|| {
                hub.materialize(cursor).entries.iter().any(|e| e.raw.ends_with("M.bsl"))
            }),
            "a door transiently unreachable during rescope must be re-armed on tick once its target returns"
        );
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn tick_rearm_notes_window_after_nested_doors_beneath_repointed_door_are_armed() {
        let (_tmp, parent) = resolved_tempdir();
        let ws = parent.join("ws");
        let old = parent.join("old");
        let new = parent.join("new");
        let shared = parent.join("shared");
        let switch = parent.join("switch");
        for dir in [&ws, &old, &new, &shared] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::os::unix::fs::symlink(&shared, new.join("lib")).unwrap();
        std::os::unix::fs::symlink(&old, &switch).unwrap();
        let door = ws.join("door");
        std::os::unix::fs::symlink(&switch, &door).unwrap();

        let nested_lib = door.join("lib");
        let entered = Arc::new(std::sync::Barrier::new(2));
        let release = Arc::new(std::sync::Barrier::new(2));
        let entered_seam = Arc::clone(&entered);
        let release_seam = Arc::clone(&release);
        let seams: WatchRefusal = Arc::new(WatchSeams {
            refuses: Box::new(move |path: &Path| {
                if path == nested_lib {
                    entered_seam.wait();
                    release_seam.wait();
                }
                false
            }),
            disarmed: Box::new(|_| {}),
        });
        let hub = WorkspaceChangeHub::start_seamed(
            vec![WatchTarget::recursive(ws)],
            DEFAULT_CAPACITY,
            Duration::from_secs(3600),
            false,
            None,
            Some(seams),
            vec![],
            PollConfig::PRODUCTION,
            BlindPollSeam::default(),
        );
        assert!(hub.wait_until_watching());
        let cursor = hub.drain(hub.subscribe()).cursor;

        std::fs::remove_file(&switch).unwrap();
        std::os::unix::fs::symlink(&new, &switch).unwrap();
        let file = shared.join("M.bsl");
        let mid_cursor = std::thread::scope(|s| {
            let tick = s.spawn(|| assert!(hub.tick_now()));
            entered.wait();
            let mid = hub.drain(cursor);
            std::fs::write(&file, "x").unwrap();
            release.wait();
            tick.join().unwrap();
            mid.cursor
        });
        let after = hub.materialize(mid_cursor);
        assert!(
            after.rescan_required || after.entries.iter().any(|e| e.canonical == file),
            "consumer draining before tick re-arm places nested doors must still observe rescan_required or the file write"
        );
        hub.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn rescope_while_door_points_into_cache_never_arms_cache_and_rearms_on_return() {
        let (_tmp, parent) = resolved_tempdir();
        let ws = parent.join("ws");
        let cache = parent.join("cache");
        let outside1 = parent.join("outside1");
        let switch = parent.join("switch");
        for dir in [&ws, &cache, &outside1] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::os::unix::fs::symlink(&outside1, &switch).unwrap();
        std::os::unix::fs::symlink(&switch, ws.join("door")).unwrap();

        let refusals = RefusedWatches::refusing(vec![cache.clone()]);
        let hub = WorkspaceChangeHub::start_seamed(
            vec![WatchTarget::recursive(ws.clone())],
            DEFAULT_CAPACITY,
            Duration::from_secs(3600),
            false,
            None,
            Some(refusals.as_refusal()),
            vec![cache.clone()],
            PollConfig::PRODUCTION,
            BlindPollSeam::default(),
        );
        assert!(hub.wait_until_watching());

        // Redirect `switch -> cache`, then run `rescope` introducing a hard exclusion inside
        // `ws` (which narrows `ws`). Narrowing `ws` must not follow symlink `ws/door` into
        // `cache`, and `rescope` must stay covered.
        std::fs::remove_file(&switch).unwrap();
        std::os::unix::fs::symlink(&cache, &switch).unwrap();
        let ok = hub.rescope(ExcludedPaths::new([ws.join("private")]), 1, Duration::from_secs(10));
        assert!(
            ok,
            "narrowing ws during rescope must not fail by following symlink door into cache"
        );
        assert_eq!(
            refusals.arms_of(&cache),
            0,
            "narrowing ws during rescope must not arm a soft-excluded cache via symlink door"
        );

        // Return `switch -> outside1` before the next tick: `apply_rescope` disarmed the
        // door and marked it `needs_rearm`, so `tick_now` must re-arm `outside1`.
        refusals.forget_asks();
        std::fs::remove_file(&switch).unwrap();
        std::os::unix::fs::symlink(&outside1, &switch).unwrap();
        assert!(hub.tick_now());
        assert!(
            refusals.arms_of(&outside1) > 0,
            "returning a door from soft cache to its prior target after rescope must re-arm it on tick"
        );
        hub.shutdown();
    }
}
