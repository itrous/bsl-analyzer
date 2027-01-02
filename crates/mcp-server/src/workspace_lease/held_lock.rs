//! Locks a process keeps for as long as it owns something, unlike the claim lock, which covers one
//! read-modify-write of the lease record.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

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

/// Stable OS identity of an open regular lock file (`(dev, ino)` on Unix,
/// `(volume_serial, file_index)` on Windows).
///
/// Stored in `writer.lease` so a contender only treats a free `writer.lease.owner.lock` as proof
/// of a crashed owner when it locks the exact OS file object the record's owner held.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct LockFileId {
    volume: u64,
    file: u64,
}

struct HeldOwnerLock {
    _file: File,
    id: LockFileId,
}

/// The lock an owner of the workspace keeps next to its record. The operating system lets it go
/// when the process dies, however it dies, so a successor does not wait the heartbeat out.
#[derive(Default)]
pub(super) struct OwnerLock(Mutex<Option<HeldOwnerLock>>);

impl OwnerLock {
    /// Hold the lock next to the record at `record` across `write`, keeping any previously held
    /// lock handle until `write` succeeds. Asked under the claim lock only, so no claimer probes
    /// it while its owner is about to take it. An owner that took the workspace from a live one
    /// gets it at a later stamp, once that one has let go.
    pub(super) fn with_held<R>(
        &self,
        record: &Path,
        write: impl FnOnce(Option<LockFileId>) -> io::Result<R>,
    ) -> io::Result<R> {
        let mut held = lock_recover(&self.0);
        let path = record.with_file_name(LEASE_OWNER_LOCK_FILE);
        if held.as_ref().is_some_and(|current| path_identity(&path) == Some(current.id)) {
            return write(held.as_ref().map(|current| current.id));
        }
        let replacement = try_acquire_owner_lock(&path, true);
        let result = write(replacement.as_ref().map(|current| current.id));
        if result.is_ok() {
            *held = replacement;
        }
        result
    }

    /// [`Self::hold`] for a new claim. Taken anew rather than kept: the directory may have been
    /// wiped under a live owner, and a lock on the deleted file leaves the new one free for
    /// anybody to take. When `create` is false, only an existing lock file is probed — a missing
    /// file cannot prove the recorded owner died.
    pub(super) fn retake(&self, record: &Path, create: bool) -> Option<LockFileId> {
        let mut held = lock_recover(&self.0);
        *held = None;
        let path = record.with_file_name(LEASE_OWNER_LOCK_FILE);
        *held = try_acquire_owner_lock(&path, create);
        held.as_ref().map(|current| current.id)
    }

    pub(super) fn let_go(&self) {
        *lock_recover(&self.0) = None;
    }
}

/// Open and exclusively lock `path` without blocking.
///
/// For the long-lived owner lock (`allow_read_and_delete = true`), Unix refuses symlinks via
/// `O_NOFOLLOW`, and Windows uses `FILE_SHARE_READ | FILE_SHARE_DELETE` with
/// `FILE_FLAG_OPEN_REPARSE_POINT` so a cache directory may be copied or wiped under a live owner
/// without following reparse points. Short-lived critical-section locks keep `share_mode(0)` on
/// Windows so they cannot be renamed out from under an active holder.
#[cfg(unix)]
pub(super) fn open_exclusive_lock(
    path: &Path,
    create: bool,
    allow_read_and_delete: bool,
) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;

    let mut options = OpenOptions::new();
    options.create(create).read(true).write(true).truncate(false);
    if allow_read_and_delete {
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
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
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ,
    };

    let mut options = OpenOptions::new();
    options.create(create).read(true).write(true).truncate(false);
    if allow_read_and_delete {
        options
            .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    } else {
        options.share_mode(0);
    }
    options.open(path)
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

fn try_acquire_owner_lock(path: &Path, create: bool) -> Option<HeldOwnerLock> {
    let file = match open_exclusive_lock(path, create, true) {
        Ok(file) => file,
        Err(error)
            if is_lock_contention(&error)
                || (!create && error.kind() == io::ErrorKind::NotFound) =>
        {
            return None;
        }
        Err(error) => {
            tracing::debug!(%error, path = %path.display(), "no lease owner lock");
            return None;
        }
    };
    let id = file_identity(&file)?;
    Some(HeldOwnerLock { _file: file, id })
}

#[cfg(unix)]
fn file_identity(file: &File) -> Option<LockFileId> {
    use std::os::unix::fs::MetadataExt;

    let meta = file.metadata().ok()?;
    meta.file_type().is_file().then(|| LockFileId { volume: meta.dev(), file: meta.ino() })
}

#[cfg(windows)]
fn file_identity(file: &File) -> Option<LockFileId> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_REPARSE_POINT,
    };

    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `file` owns a live handle and `info` is valid writable storage.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return None;
    }
    if (info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)) != 0 {
        return None;
    }
    Some(LockFileId {
        volume: u64::from(info.dwVolumeSerialNumber),
        file: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    })
}

#[cfg(not(any(unix, windows)))]
fn file_identity(_file: &File) -> Option<LockFileId> {
    None
}

#[cfg(unix)]
pub(super) fn path_identity(path: &Path) -> Option<LockFileId> {
    use std::os::unix::fs::MetadataExt;

    let meta = std::fs::symlink_metadata(path).ok()?;
    meta.file_type().is_file().then(|| LockFileId { volume: meta.dev(), file: meta.ino() })
}

#[cfg(windows)]
pub(super) fn path_identity(path: &Path) -> Option<LockFileId> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

    let file =
        OpenOptions::new().read(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(path).ok()?;
    file_identity(&file)
}

#[cfg(not(any(unix, windows)))]
pub(super) fn path_identity(_path: &Path) -> Option<LockFileId> {
    None
}
