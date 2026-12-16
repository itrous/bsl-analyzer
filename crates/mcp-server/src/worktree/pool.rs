//! Daemon-wide accounting. A permit protects work in flight, a reservation
//! follows the storage until the last reader drops the published generation.

use std::{
    io,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        mpsc::{sync_channel, SyncSender},
        Arc, Condvar, Mutex,
    },
    time::{Duration, Instant},
};

use ide_host_core::{WorkspaceCatalog, WorktreeBackend};
use project_model::WorktreeProject;

use crate::{broker::transport::AdmissionFailure, WorkspaceCacheLayout};

const MIB: usize = 1 << 20;
const LIMIT: usize = 6144 * MIB;
const PARALLEL: usize = 2;
pub(super) const INITIAL: usize = 8 * MIB;
pub(super) const EXHAUSTED: &str =
    "worktree_resource_exhausted: retry after another session closes";

struct Capacity {
    limit: usize,
    used: AtomicUsize,
    peak: AtomicUsize,
    parallel: usize,
    max_request_time: Duration,
    active: Mutex<Workers>,
    wake: Condvar,
    next: AtomicU64,
    sync: Mutex<Option<SyncSender<()>>>,
    completed_vectors: AtomicUsize,
}

#[derive(Default)]
struct Workers {
    running: usize,
    vector: bool,
    waiting: usize,
}

/// One pool for all MCP and LSP connections of a broker.
#[derive(Clone)]
pub struct Pool(Arc<Capacity>);

impl Default for Pool {
    fn default() -> Self {
        Self::for_idle_ttl(Duration::MAX)
    }
}

/// A validated connection, holding its initial reservation until adopted or dropped.
pub struct Ticket {
    pub(super) id: u64,
    pub(super) view: Arc<WorktreeProject>,
    pub(super) catalog: WorkspaceCatalog,
    pub(super) opener: Arc<dyn base_db::DiskFileOpener>,
    pub(super) cache: WorkspaceCacheLayout,
    pub(super) budget: Option<(u64, u64)>,
    pub(super) storage: Reservation,
}

impl Pool {
    /// Keep a slow HTTP request within the daemon's idle budget. Leave the other
    /// half of the interval available for cancellation and resource release.
    pub fn for_idle_ttl(ttl: Duration) -> Self {
        Self::new(LIMIT, PARALLEL, ttl)
    }

    pub(super) fn max_request_time(&self) -> Duration {
        self.0.max_request_time
    }

    pub(super) fn new(limit: usize, parallel: usize, ttl: Duration) -> Self {
        Self(Arc::new(Capacity {
            limit,
            used: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            parallel,
            max_request_time: (ttl / 2).max(Duration::from_millis(1)),
            active: Mutex::default(),
            wake: Condvar::new(),
            next: AtomicU64::new(crate::broker::process_epoch()),
            sync: Mutex::default(),
            completed_vectors: AtomicUsize::new(0),
        }))
    }

    /// Does not enumerate files. Canonical aliases share the ordinary disk owner.
    pub fn admit(
        &self,
        view: WorktreeProject,
        cache: WorkspaceCacheLayout,
        budget: Option<(u64, u64)>,
    ) -> Result<Option<Ticket>, AdmissionFailure> {
        if matches!(budget, Some((0, _)) | Some((_, 0))) {
            return Err(AdmissionFailure::InvalidContext);
        }
        if view.bindings.is_empty() {
            return Ok(None);
        }
        // Even a canonical no-op retains a connection's directory handles.
        let storage = self.reserve(INITIAL).map_err(|_| AdmissionFailure::Capacity)?;
        let catalog = WorkspaceCatalog::new();
        let opener =
            WorktreeBackend::pin(&catalog, &view).map_err(|_| AdmissionFailure::InvalidContext)?;
        Ok(Some(Ticket {
            catalog,
            opener,
            id: self.0.next.fetch_add(1, Ordering::Relaxed),
            view: Arc::new(view),
            cache,
            budget,
            storage,
        }))
    }

    pub(super) fn reserve(&self, bytes: usize) -> io::Result<Reservation> {
        let mut charge = Reservation { pool: self.clone(), bytes: 0 };
        charge.resize(bytes)?;
        Ok(charge)
    }

    pub(super) fn acquire(&self, cancelled: impl Fn() -> bool) -> io::Result<Permit> {
        let mut guard = self.0.active.lock().unwrap_or_else(|e| e.into_inner());
        guard.waiting += 1;
        while guard.running == self.0.parallel && !cancelled() {
            guard = self
                .0
                .wake
                .wait_timeout(guard, Duration::from_millis(100))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        guard.waiting -= 1;
        if cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "session closed"));
        }
        guard.running += 1;
        Ok(Permit { pool: self.clone(), vector: false })
    }

    /// A slow provider must leave a slot for disk publications.
    pub(super) fn try_vector(&self) -> Option<Permit> {
        let mut guard = self.0.active.lock().unwrap_or_else(|e| e.into_inner());
        if guard.vector || guard.waiting > 0 || guard.running >= self.0.parallel {
            return None;
        }
        guard.running += 1;
        guard.vector = true;
        Some(Permit { pool: self.clone(), vector: true })
    }

    pub(super) fn completed_vectors(&self) -> usize {
        self.0.completed_vectors.load(Ordering::Acquire)
    }

    /// An HTTP buffer is transient. Do not reject a mandatory publication
    /// until it has had a chance to run without the optional reservation.
    pub(super) fn pause_vectors(&self, before: usize, stopped: impl Fn() -> bool) -> Option<Pause> {
        let mut active = self.0.active.lock().unwrap_or_else(|e| e.into_inner());
        if !active.vector && self.completed_vectors() == before {
            return None;
        }
        active.waiting += 1;
        while active.vector && !stopped() {
            active = self
                .0
                .wake
                .wait_timeout(active, Duration::from_millis(100))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        Some(Pause(self.clone()))
    }

    /// Only the disk owner may wait for its own resident. A private worker
    /// asks for a drift check without holding its ticket behind another client.
    /// One shared drain lives until shutdown, including across reconnects.
    pub(super) fn owner_drain(&self, owner: &crate::SharedState) -> io::Result<SyncSender<()>> {
        let mut channel = self.0.sync.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sender) = channel.as_ref() {
            return Ok(sender.clone());
        }
        let (sender, rx) = sync_channel(1);
        let wake = sender.clone();
        let diagnostics = owner.diagnostics().clone();
        let stop = owner.worktree_owners();
        let live = stop.enter();
        stop.wakes(move || {
            let _ = wake.try_send(());
        });
        std::thread::Builder::new().name("bsl-worktree-drain".into()).spawn(move || {
            let _live = live;
            let mut last: Option<Instant> = None;
            while rx.recv().is_ok() && !stop.is_stopped() {
                if last.is_none_or(|t| t.elapsed() >= Duration::from_millis(400)) {
                    diagnostics.sync_worktree_owner();
                    last = Some(Instant::now());
                }
            }
        })?;
        *channel = Some(sender.clone());
        Ok(sender)
    }

    #[cfg(test)]
    pub(super) fn vector_is_yielding(&self) -> bool {
        let workers = self.0.active.lock().unwrap();
        workers.vector && workers.waiting > 0
    }

    pub(super) fn used(&self) -> usize {
        self.0.used.load(Ordering::Acquire)
    }
}

pub(super) struct Pause(Pool);

impl Drop for Pause {
    fn drop(&mut self) {
        let capacity = &self.0 .0;
        let mut workers = capacity.active.lock().unwrap_or_else(|e| e.into_inner());
        workers.waiting -= 1;
    }
}

pub(super) struct Permit {
    pool: Pool,
    vector: bool,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut workers = self.pool.0.active.lock().unwrap_or_else(|e| e.into_inner());
        workers.running -= 1;
        if self.vector {
            workers.vector = false;
            self.pool.0.completed_vectors.fetch_add(1, Ordering::Release);
        }
        self.pool.0.wake.notify_all();
    }
}

pub(super) struct Reservation {
    pub(super) pool: Pool,
    pub(super) bytes: usize,
}

impl Reservation {
    pub(super) fn resize(&mut self, bytes: usize) -> io::Result<()> {
        let cap = &self.pool.0;
        if bytes > self.bytes {
            let more = bytes - self.bytes;
            #[allow(deprecated, reason = "Atomic::try_update is newer than the 1.95 MSRV")]
            let previous = cap
                .used
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                    used.checked_add(more).filter(|sum| *sum <= cap.limit)
                })
                .map_err(|_| io::Error::new(io::ErrorKind::OutOfMemory, EXHAUSTED))?;
            cap.peak.fetch_max(previous + more, Ordering::Relaxed);
        } else {
            cap.used.fetch_sub(self.bytes - bytes, Ordering::AcqRel);
        }
        self.bytes = bytes;
        Ok(())
    }

    pub(super) fn grow(&mut self, bytes: usize) -> io::Result<()> {
        if bytes > self.bytes {
            self.resize(bytes)?;
        }
        Ok(())
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let cap = &self.pool.0;
        if cap.used.fetch_sub(self.bytes, Ordering::AcqRel) == self.bytes && self.bytes != 0 {
            tracing::debug!(
                peak_reserved_bytes = cap.peak.load(Ordering::Relaxed),
                "released all worktree reservations"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::Barrier, thread};

    #[test]
    fn concurrent_growth_is_exclusive_and_released_after_the_last_reader() {
        let pool = Pool::new(30, 2, Duration::MAX);
        let gate = Barrier::new(2);
        let callers = [pool.reserve(10).unwrap(), pool.reserve(10).unwrap()];
        thread::scope(|s| {
            let readers = callers
                .map(|mut reserved| {
                    let gate = &gate;
                    s.spawn(move || {
                        gate.wait();
                        let ok = reserved.grow(20).is_ok();
                        gate.wait();
                        (ok, reserved)
                    })
                })
                .map(|j| j.join().unwrap());
            assert_ne!(readers[0].0, readers[1].0);
            assert_eq!(pool.used(), 30);
            assert!(pool.reserve(usize::MAX).is_err());
            let retained = Arc::new(readers);
            let last = Arc::clone(&retained);
            drop(retained);
            assert_eq!(pool.used(), 30);
            drop(last);
        });
        assert_eq!(pool.used(), 0);
        let _reuse = pool.reserve(30).unwrap();
    }

    #[test]
    fn cancelled_build_and_optional_embeddings_leave_room_for_progress() {
        let pool = Pool::new(100, 2, Duration::from_secs(3));
        assert_eq!(pool.max_request_time(), Duration::from_millis(1500));
        let vector = pool.try_vector().unwrap();
        assert!(pool.try_vector().is_none());
        let build = pool.acquire(|| false).unwrap();
        assert!(pool.acquire(|| true).is_err());
        let discovery = pool.reserve(99).unwrap();
        assert!(pool.reserve(2).is_err());
        assert_eq!(discovery.bytes, 99);
        drop(build);
        let _next = pool.acquire(|| false).unwrap();
        drop(vector);
        assert!(pool.try_vector().is_some());
    }
}
