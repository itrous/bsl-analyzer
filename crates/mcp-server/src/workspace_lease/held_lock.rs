//! Locks a process keeps for as long as it owns something, unlike the claim lock, which covers one
//! read-modify-write of the lease record.

use std::io;
use std::path::Path;
use std::sync::Mutex;

use super::{is_lock_contention, lock_recover, LockGuard};
use crate::cache::LEASE_OWNER_LOCK_FILE;

/// An exclusive cross-process lock on a file, held until dropped — and released by the OS when
/// a crashed holder's handle closes, so no file or recorded pid has to be cleaned up after it.
pub(crate) struct ExclusiveFileLock {
    _guard: LockGuard,
}

impl ExclusiveFileLock {
    /// The lock, or `None` while another holder has it.
    pub(crate) fn try_acquire(path: &Path) -> io::Result<Option<Self>> {
        match LockGuard::try_acquire(path) {
            Ok(guard) => Ok(Some(Self { _guard: guard })),
            Err(error) if is_lock_contention(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

/// The lock an owner of the workspace keeps next to its record. The operating system lets it go
/// when the process dies, however it dies, so a successor does not wait the heartbeat out.
#[derive(Default)]
pub(super) struct OwnerLock(Mutex<Option<ExclusiveFileLock>>);

impl OwnerLock {
    /// Hold the lock next to the record at `record`, unless another process does. Asked under the
    /// claim lock only, so no claimer probes it while its owner is about to take it. An owner that
    /// took the workspace from a live one gets it at a later stamp, once that one has let go.
    pub(super) fn hold(&self, record: &Path) -> bool {
        let mut held = lock_recover(&self.0);
        if held.is_none() {
            let path = record.with_file_name(LEASE_OWNER_LOCK_FILE);
            *held = ExclusiveFileLock::try_acquire(&path).unwrap_or_else(|error| {
                tracing::debug!(%error, path = %path.display(), "no lease owner lock");
                None
            });
        }
        held.is_some()
    }

    /// [`Self::hold`] for a new claim. Taken anew rather than kept: the directory may have been
    /// wiped under a live owner, and a lock on the deleted file leaves the new one free for
    /// anybody to take.
    pub(super) fn retake(&self, record: &Path) -> bool {
        self.let_go();
        self.hold(record)
    }

    pub(super) fn let_go(&self) {
        *lock_recover(&self.0) = None;
    }
}
