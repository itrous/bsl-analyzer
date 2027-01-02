//! Locks a process keeps for as long as it owns something, unlike the claim lock, which covers one
//! read-modify-write of the lease record.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;

use super::{lock_recover, LockGuard};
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
///
/// The locked file carries the owner's lease token so a successor can tell the lock file that the
/// record's owner actually held from a newly created or replaced file at the same path.
#[derive(Default)]
pub(super) struct OwnerLock(Mutex<Option<File>>);

impl OwnerLock {
    /// Hold the lock next to the record at `record` and keep it stamped with `token`, unless
    /// another process holds it. Asked under the claim lock only, so no claimer probes it while
    /// its owner is about to take it. An owner that took the workspace from a live one gets it at
    /// a later stamp, once that one has let go.
    pub(super) fn hold(&self, record: &Path, token: u64) -> bool {
        let mut held = lock_recover(&self.0);
        let path = record.with_file_name(LEASE_OWNER_LOCK_FILE);
        if held.as_ref().is_some_and(|file| !still_at(file, &path, token)) {
            *held = None;
        }
        if held.is_none() {
            *held = try_acquire_owner_lock(&path, true);
        }
        if let Some(file) = held.as_ref() {
            if read_token_from_file(file) != Some(token)
                && write_token_to_file(file, token).is_err()
            {
                *held = None;
            }
        }
        held.is_some()
    }

    /// Try to acquire the owner lock for a claim and read the token it already carried, if any.
    ///
    /// Taken anew rather than kept: the directory may have been wiped under a live owner, and a
    /// lock on the deleted file leaves the new one free for anybody to take. When `create` is
    /// false, only an existing lock file is probed — a missing file cannot prove the recorded
    /// owner died.
    pub(super) fn retake(&self, record: &Path, create: bool) -> (bool, Option<u64>) {
        let mut held = lock_recover(&self.0);
        *held = None;
        let path = record.with_file_name(LEASE_OWNER_LOCK_FILE);
        match try_acquire_owner_lock(&path, create) {
            Some(file) => {
                let token = read_token_from_file(&file);
                *held = Some(file);
                (true, token)
            }
            None => (false, None),
        }
    }

    /// Record `token` in the currently held owner lock file after `writer.lease` has been written.
    /// Stamping after the lease record ensures a failed `writer.lease` write never overwrites the
    /// previous owner's token.
    pub(super) fn stamp(&self, token: u64) {
        let held = lock_recover(&self.0);
        if let Some(file) = held.as_ref() {
            if let Err(error) = write_token_to_file(file, token) {
                tracing::debug!(%error, "could not stamp lease owner lock");
            }
        }
    }

    pub(super) fn let_go(&self) {
        *lock_recover(&self.0) = None;
    }
}

/// Open and exclusively lock `path` without blocking.
///
/// On Windows, `allow_read_and_delete` selects `FILE_SHARE_READ | FILE_SHARE_DELETE` (for the
/// long-lived owner lock, so a cache directory may be copied or wiped under a live owner), while
/// `false` uses `share_mode(0)` so short-lived critical-section locks cannot be renamed out from
/// under an active holder.
#[cfg(unix)]
pub(super) fn open_exclusive_lock(
    path: &Path,
    create: bool,
    _allow_read_and_delete: bool,
) -> io::Result<File> {
    use std::os::unix::io::AsRawFd;

    let file =
        OpenOptions::new().create(create).read(true).write(true).truncate(false).open(path)?;
    // SAFETY: `flock` takes a live descriptor and a flag word; `file` owns the descriptor
    // for the whole call and the lock is released when it closes.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

#[cfg(windows)]
pub(super) fn open_exclusive_lock(
    path: &Path,
    create: bool,
    allow_read_and_delete: bool,
) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;

    const FILE_SHARE_READ: u32 = 0x1;
    const FILE_SHARE_DELETE: u32 = 0x4;
    let share_mode = if allow_read_and_delete { FILE_SHARE_READ | FILE_SHARE_DELETE } else { 0 };
    OpenOptions::new()
        .create(create)
        .read(true)
        .write(true)
        .truncate(false)
        .share_mode(share_mode)
        .open(path)
}

#[cfg(unix)]
pub(super) fn is_lock_contention(error: &io::Error) -> bool {
    error.raw_os_error().is_some_and(|code| code == libc::EWOULDBLOCK || code == libc::EAGAIN)
}

#[cfg(windows)]
pub(super) fn is_lock_contention(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(32 | 33))
}

#[cfg(not(any(unix, windows)))]
pub(super) fn is_lock_contention(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::WouldBlock
}

fn try_acquire_owner_lock(path: &Path, create: bool) -> Option<File> {
    match open_exclusive_lock(path, create, true) {
        Ok(file) => Some(file),
        Err(error)
            if is_lock_contention(&error)
                || (!create && error.kind() == io::ErrorKind::NotFound) =>
        {
            None
        }
        Err(error) => {
            tracing::debug!(%error, path = %path.display(), "no lease owner lock");
            None
        }
    }
}

fn still_at(file: &File, path: &Path, token: u64) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        let _ = token;
        let (Ok(held_meta), Ok(path_meta)) = (file.metadata(), std::fs::metadata(path)) else {
            return false;
        };
        held_meta.dev() == path_meta.dev() && held_meta.ino() == path_meta.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        File::open(path).ok().and_then(|file| read_token_from_file(&file)) == Some(token)
    }
}

fn read_token_from_file(mut file: &File) -> Option<u64> {
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut buf = String::new();
    // Bound the read so a foreign or corrupted file at the lock path cannot allocate freely.
    file.take(64).read_to_string(&mut buf).ok()?;
    buf.trim().parse().ok()
}

fn write_token_to_file(mut file: &File, token: u64) -> io::Result<()> {
    file.seek(SeekFrom::Start(0))?;
    file.set_len(0)?;
    write!(file, "{token}\n")?;
    file.flush()
}
