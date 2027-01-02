//! OS-specific owned process liveness checks and orphan process-group recovery.

use std::fs;
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use super::NativeProfileError;

pub(super) fn job_creator_may_be_live(id: &str, start: u64) -> Result<bool, NativeProfileError> {
    let Some(pid) =
        id.split('-').next().and_then(|value| value.parse::<u32>().ok()).filter(|pid| *pid > 1)
    else {
        return Err(NativeProfileError::CleanupFailed);
    };
    #[cfg(target_os = "linux")]
    {
        match fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => Ok(parse_proc_identity(&stat).is_some_and(|(_, actual)| actual == start)),
            Err(error) if crate::native_check::process_gone(&error) => Ok(false),
            Err(_) => Err(NativeProfileError::CleanupFailed),
        }
    }
    #[cfg(windows)]
    {
        windows_process_start(pid).map(|actual| actual == Some(start))
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = (pid, start);
        Err(NativeProfileError::CleanupFailed)
    }
}

#[cfg(target_os = "linux")]
pub(super) fn current_process_start() -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{}/stat", std::process::id())).ok()?;
    parse_proc_identity(&stat).map(|(_, start)| start)
}

#[cfg(windows)]
pub(super) fn current_process_start() -> Option<u64> {
    windows_process_start(std::process::id()).ok().flatten()
}

#[cfg(windows)]
fn windows_process_start(pid: u32) -> Result<Option<u64>, NativeProfileError> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::{FILETIME, WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::Threading::{
            GetProcessTimes, OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
            PROCESS_SYNCHRONIZE,
        },
    };
    // SAFETY: the returned process handle is checked and immediately given an owning wrapper.
    let handle =
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error()
            == Some(windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER as i32)
        {
            return Ok(None);
        }
        return Err(NativeProfileError::CleanupFailed);
    }
    // SAFETY: OpenProcess returned a valid, uniquely owned handle.
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    let is_live = || {
        // SAFETY: the owning wrapper retains a process handle with SYNCHRONIZE access.
        match unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) } {
            WAIT_OBJECT_0 => Ok(false),
            WAIT_TIMEOUT => Ok(true),
            _ => Err(NativeProfileError::CleanupFailed),
        }
    };
    if !is_live()? {
        return Ok(None);
    }
    let mut creation = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let mut exit = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let mut kernel = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let mut user = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    // SAFETY: the process handle remains owned and all four output pointers are valid.
    let success = unsafe {
        GetProcessTimes(handle.as_raw_handle(), &mut creation, &mut exit, &mut kernel, &mut user)
    };
    if success == 0 {
        return Err(NativeProfileError::CleanupFailed);
    }
    // A retained process object still exposes creation time after exit; it is not a live owner.
    if !is_live()? {
        return Ok(None);
    }
    Ok(Some(((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64))
}

pub(super) fn cleanup_owned_processes(
    job: &Path,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<(), NativeProfileError> {
    let mut directories = vec![job.to_owned()];
    for entry in fs::read_dir(job).map_err(|_| NativeProfileError::CleanupFailed)? {
        let entry = entry.map_err(|_| NativeProfileError::CleanupFailed)?;
        let metadata = entry.file_type().map_err(|_| NativeProfileError::CleanupFailed)?;
        if metadata.is_dir() && !metadata.is_symlink() {
            directories.push(entry.path());
        }
    }
    for directory in directories {
        if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
            return Err(NativeProfileError::CleanupFailed);
        }
        #[cfg(unix)]
        let active = directory.join(".native-check-active-pgid");
        #[cfg(windows)]
        let active = directory.join(".native-check-active-pid");
        let metadata = match fs::symlink_metadata(&active) {
            Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => metadata,
            Ok(_) => return Err(NativeProfileError::CleanupFailed),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                #[cfg(target_os = "linux")]
                crate::native_check::x11::recover_job(&directory, Path::new("/tmp"))
                    .map_err(|_| NativeProfileError::CleanupFailed)?;
                continue;
            }
            Err(_) => return Err(NativeProfileError::CleanupFailed),
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            if metadata.uid() != unsafe { libc::geteuid() }
                || metadata.permissions().mode() & 0o777 != 0o600
                || metadata.len() > 64
            {
                return Err(NativeProfileError::CleanupFailed);
            }
            let data =
                fs::read_to_string(&active).map_err(|_| NativeProfileError::CleanupFailed)?;
            let record = data.strip_suffix('\n').ok_or(NativeProfileError::CleanupFailed)?;
            let (pid, start) = record.split_once(':').ok_or(NativeProfileError::CleanupFailed)?;
            let pid = pid
                .parse::<u32>()
                .ok()
                .filter(|pid| *pid > 1)
                .ok_or(NativeProfileError::CleanupFailed)?;
            let start = start
                .parse::<u64>()
                .ok()
                .filter(|start| *start > 0)
                .ok_or(NativeProfileError::CleanupFailed)?;
            recover_process_group(pid, start, &directory, deadline, cancelled)?;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if metadata.file_attributes()
                & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
                != 0
                || metadata.len() > 64
            {
                return Err(NativeProfileError::CleanupFailed);
            }
            let data =
                fs::read_to_string(&active).map_err(|_| NativeProfileError::CleanupFailed)?;
            let record = data.strip_suffix('\n').ok_or(NativeProfileError::CleanupFailed)?;
            let (pid, start) = record.split_once(':').ok_or(NativeProfileError::CleanupFailed)?;
            let pid = pid
                .parse::<u32>()
                .ok()
                .filter(|pid| *pid > 1)
                .ok_or(NativeProfileError::CleanupFailed)?;
            let start = start
                .parse::<u64>()
                .ok()
                .filter(|start| *start > 0)
                .ok_or(NativeProfileError::CleanupFailed)?;
            if windows_process_start(pid)?.is_some() {
                let _same_creation_time = windows_process_start(pid)? == Some(start);
                return Err(NativeProfileError::CleanupFailed);
            }
            fs::remove_file(&active).map_err(|_| NativeProfileError::CleanupFailed)?;
        }
        #[cfg(unix)]
        fs::remove_file(&active).map_err(|_| NativeProfileError::CleanupFailed)?;
        #[cfg(target_os = "linux")]
        crate::native_check::x11::recover_job(&directory, Path::new("/tmp"))
            .map_err(|_| NativeProfileError::CleanupFailed)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) fn recover_process_group(
    pid: u32,
    start_time: u64,
    owned_directory: &Path,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<(), NativeProfileError> {
    let pgid = libc::pid_t::try_from(pid).map_err(|_| NativeProfileError::CleanupFailed)?;
    let stat_path = format!("/proc/{pid}/stat");
    let leader = match fs::read_to_string(&stat_path) {
        Ok(stat) => proc_scan_identity(&stat)?,
        Err(error) if crate::native_check::process_gone(&error) => None,
        Err(_) => return Err(NativeProfileError::CleanupFailed),
    };
    let Some((_, group, actual_start)) = leader else {
        if unsafe { libc::kill(-pgid, 0) } != 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                return Ok(());
            }
            return Err(NativeProfileError::CleanupFailed);
        }
        return recover_leaderless_owned_group(
            pid,
            start_time,
            owned_directory,
            deadline,
            cancelled,
        );
    };
    if group != pid || actual_start != start_time {
        return Err(NativeProfileError::CleanupFailed);
    }
    if cancelled.load(Ordering::Acquire)
        || Instant::now() >= deadline
        || unsafe { libc::kill(-pgid, libc::SIGTERM) } != 0
    {
        return Err(NativeProfileError::CleanupFailed);
    }
    let started = Instant::now();
    let soft_until = started + deadline.saturating_duration_since(started) / 2;
    while Instant::now() < soft_until {
        if cancelled.load(Ordering::Acquire) {
            return Err(NativeProfileError::CleanupFailed);
        }
        if !process_group_has_live_member(pgid)? {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    if !process_group_has_live_member(pgid)? {
        return Ok(());
    }
    if Instant::now() >= deadline || unsafe { libc::kill(-pgid, libc::SIGKILL) } != 0 {
        return Err(NativeProfileError::CleanupFailed);
    }
    while Instant::now() < deadline {
        if cancelled.load(Ordering::Acquire) {
            return Err(NativeProfileError::CleanupFailed);
        }
        if !process_group_has_live_member(pgid)? {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Err(NativeProfileError::CleanupFailed)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn recover_process_group(
    _pid: u32,
    _start_time: u64,
    _owned_directory: &Path,
    _deadline: Instant,
    _cancelled: &AtomicBool,
) -> Result<(), NativeProfileError> {
    Err(NativeProfileError::CleanupFailed)
}

#[cfg(target_os = "linux")]
fn process_group_has_live_member(pgid: libc::pid_t) -> Result<bool, NativeProfileError> {
    let entries = fs::read_dir("/proc").map_err(|_| NativeProfileError::CleanupFailed)?;
    for entry in entries {
        let entry = entry.map_err(|_| NativeProfileError::CleanupFailed)?;
        if entry.file_name().to_str().and_then(|name| name.parse::<u32>().ok()).is_none() {
            continue;
        }
        let stat = match fs::read_to_string(entry.path().join("stat")) {
            Ok(stat) => stat,
            Err(error) if crate::native_check::process_gone(&error) => continue,
            Err(_) => return Err(NativeProfileError::CleanupFailed),
        };
        let Some((state, group, _)) = proc_scan_identity(&stat)? else {
            continue;
        };
        if group == pgid as u32 && !matches!(state, b'Z' | b'X') {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(target_os = "linux")]
fn recover_leaderless_owned_group(
    pgid: u32,
    leader_start_time: u64,
    owned_directory: &Path,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<(), NativeProfileError> {
    let owned_directory =
        owned_directory.canonicalize().map_err(|_| NativeProfileError::CleanupFailed)?;
    let soft_until = Instant::now() + deadline.saturating_duration_since(Instant::now()) / 2;
    signal_verified_leaderless_members(
        pgid,
        leader_start_time,
        &owned_directory,
        libc::SIGTERM,
        deadline,
        cancelled,
    )?;
    while Instant::now() < soft_until {
        if cancelled.load(Ordering::Acquire) {
            return Err(NativeProfileError::CleanupFailed);
        }
        if !leaderless_group_has_live_member(pgid, leader_start_time, &owned_directory)? {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    if !leaderless_group_has_live_member(pgid, leader_start_time, &owned_directory)? {
        return Ok(());
    }
    if Instant::now() >= deadline {
        return Err(NativeProfileError::CleanupFailed);
    }
    signal_verified_leaderless_members(
        pgid,
        leader_start_time,
        &owned_directory,
        libc::SIGKILL,
        deadline,
        cancelled,
    )?;
    while Instant::now() < deadline {
        if cancelled.load(Ordering::Acquire) {
            return Err(NativeProfileError::CleanupFailed);
        }
        if !leaderless_group_has_live_member(pgid, leader_start_time, &owned_directory)? {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    Err(NativeProfileError::CleanupFailed)
}

#[cfg(target_os = "linux")]
fn leaderless_group_has_live_member(
    pgid: u32,
    leader_start_time: u64,
    owned_directory: &Path,
) -> Result<bool, NativeProfileError> {
    let (members, _) = leaderless_group_members(pgid, leader_start_time, owned_directory)?;
    Ok(!members.is_empty())
}

#[cfg(target_os = "linux")]
fn signal_verified_leaderless_members(
    pgid: u32,
    leader_start_time: u64,
    owned_directory: &Path,
    signal: libc::c_int,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<(), NativeProfileError> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    if Instant::now() >= deadline {
        return Err(NativeProfileError::CleanupFailed);
    }
    let (members, _) = leaderless_group_members(pgid, leader_start_time, owned_directory)?;
    let mut pinned = Vec::with_capacity(members.len());
    for (member_pid, member_start) in members {
        if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
            return Err(NativeProfileError::CleanupFailed);
        }
        let member_pid =
            libc::pid_t::try_from(member_pid).map_err(|_| NativeProfileError::CleanupFailed)?;
        let raw_fd = unsafe { libc::syscall(libc::SYS_pidfd_open, member_pid, 0) };
        if raw_fd < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                continue;
            }
            return Err(NativeProfileError::CleanupFailed);
        }
        let pidfd = unsafe { OwnedFd::from_raw_fd(raw_fd as i32) };
        if leaderless_member_is_owned(
            &RealProcEntry,
            member_pid as u32,
            pgid,
            member_start,
            owned_directory,
        )?
        .is_none()
        {
            continue;
        }
        pinned.push(pidfd);
    }
    for pidfd in pinned {
        if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
            return Err(NativeProfileError::CleanupFailed);
        }
        let result = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                pidfd.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        if result != 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
            return Err(NativeProfileError::CleanupFailed);
        }
    }
    Ok(())
}

/// The parts of a `/proc/<pid>` entry that the scan reads at separate moments: its `stat` line,
/// its owning directory and its working directory. The kernel finishes a dying process between
/// those reads, so they go through this seam and a vanished entry is reported as gone; a test
/// substitutes an entry whose reads fail the way the kernel reports a process that has just
/// exited.
#[cfg(target_os = "linux")]
pub(super) trait ProcEntry {
    fn stat(&self, pid: u32) -> std::io::Result<String>;
    fn directory_uid(&self, pid: u32) -> std::io::Result<u32>;
    fn cwd(&self, pid: u32) -> std::io::Result<PathBuf>;
}

/// `PF_EXITING` from `<linux/sched.h>`: the task is already running `do_exit`.
#[cfg(target_os = "linux")]
const PF_EXITING: u64 = 0x0000_0004;

#[cfg(target_os = "linux")]
pub(super) struct RealProcEntry;

#[cfg(target_os = "linux")]
impl ProcEntry for RealProcEntry {
    fn stat(&self, pid: u32) -> std::io::Result<String> {
        fs::read_to_string(format!("/proc/{pid}/stat"))
    }

    fn directory_uid(&self, pid: u32) -> std::io::Result<u32> {
        use std::os::unix::fs::MetadataExt;

        Ok(fs::metadata(format!("/proc/{pid}"))?.uid())
    }

    fn cwd(&self, pid: u32) -> std::io::Result<PathBuf> {
        fs::canonicalize(format!("/proc/{pid}/cwd"))
    }
}

/// Whether a process whose working directory could not be read has already left the group. The
/// error of that read does not tell: a live process whose working directory (or an ancestor of it)
/// was deleted answers `ENOENT`, and so does a task inside `do_exit`, because the kernel releases
/// its working directory before it becomes a zombie, while `stat` still shows it running; a task
/// reaped during the read answers `EACCES` on kernels that check access before existence. Only a
/// vanished, reaped, zombie, `PF_EXITING` or reused-pid task counts as gone; any other live one
/// still has to be verified, and the caller refuses the recovery rather than passing it over.
#[cfg(target_os = "linux")]
fn departed_after_failed_cwd(
    proc_entry: &impl ProcEntry,
    pid: u32,
    start_time: u64,
) -> Result<bool, NativeProfileError> {
    match proc_entry.stat(pid) {
        Ok(stat) => match proc_scan_identity(&stat)? {
            None => Ok(true),
            // A different start time belongs to another process: the snapshot's member is gone.
            Some((_, _, actual_start)) if actual_start != start_time => Ok(true),
            Some((b'Z', _, _)) => Ok(true),
            Some(_) => proc_stat_flags(&stat)
                .map(|flags| flags & PF_EXITING != 0)
                .ok_or(NativeProfileError::CleanupFailed),
        },
        Err(error) if crate::native_check::process_gone(&error) => Ok(true),
        Err(_) => Err(NativeProfileError::CleanupFailed),
    }
}

#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
pub(super) enum LeaderlessMember {
    /// Still in the group and still signallable.
    Live(u64),
    /// In the group, but caught while exiting: it can no longer be signalled.
    Departed,
    /// Not in the group at all.
    Foreign,
}

/// Decides what a process seen in a `stat` snapshot is to the leaderless group. A process that
/// disappears while its directory and working directory are read is [`LeaderlessMember::Departed`]
/// and not an error: the group is being reaped, so the wait sees it gone. A live process whose
/// working directory was deleted while it runs is refused instead, because its ownership cannot
/// be proven.
#[cfg(target_os = "linux")]
pub(super) fn leaderless_member(
    proc_entry: &impl ProcEntry,
    pid: u32,
    stat: &str,
    pgid: u32,
    leader_start_time: u64,
    owned_directory: &Path,
) -> Result<LeaderlessMember, NativeProfileError> {
    let Some((state, member_group, member_start)) = proc_scan_identity(stat)? else {
        return Ok(LeaderlessMember::Foreign);
    };
    if member_group != pgid {
        return Ok(LeaderlessMember::Foreign);
    }
    if member_start < leader_start_time {
        return Err(NativeProfileError::CleanupFailed);
    }
    if matches!(state, b'Z' | b'X') {
        return Ok(LeaderlessMember::Departed);
    }
    let uid = match proc_entry.directory_uid(pid) {
        Ok(uid) => uid,
        Err(error) if crate::native_check::process_gone(&error) => {
            return Ok(LeaderlessMember::Departed)
        }
        Err(_) => return Err(NativeProfileError::CleanupFailed),
    };
    if uid != unsafe { libc::geteuid() } {
        return Err(NativeProfileError::CleanupFailed);
    }
    let cwd = match proc_entry.cwd(pid) {
        Ok(cwd) => cwd,
        Err(_) => {
            if departed_after_failed_cwd(proc_entry, pid, member_start)? {
                return Ok(LeaderlessMember::Departed);
            }
            return Err(NativeProfileError::CleanupFailed);
        }
    };
    if !cwd.starts_with(owned_directory) {
        return Err(NativeProfileError::CleanupFailed);
    }
    Ok(LeaderlessMember::Live(member_start))
}

#[cfg(target_os = "linux")]
pub(super) fn leaderless_group_members(
    pgid: u32,
    leader_start_time: u64,
    owned_directory: &Path,
) -> Result<(Vec<(u32, u64)>, bool), NativeProfileError> {
    let entries = fs::read_dir("/proc").map_err(|_| NativeProfileError::CleanupFailed)?;
    let mut members = Vec::new();
    let mut group_has_process = false;
    for entry in entries {
        let entry = entry.map_err(|_| NativeProfileError::CleanupFailed)?;
        let Some(member_pid) = entry.file_name().to_str().and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let stat = match RealProcEntry.stat(member_pid) {
            Ok(stat) => stat,
            Err(error) if crate::native_check::process_gone(&error) => continue,
            Err(_) => return Err(NativeProfileError::CleanupFailed),
        };
        match leaderless_member(
            &RealProcEntry,
            member_pid,
            &stat,
            pgid,
            leader_start_time,
            owned_directory,
        )? {
            LeaderlessMember::Foreign => {}
            LeaderlessMember::Departed => group_has_process = true,
            LeaderlessMember::Live(member_start) => {
                group_has_process = true;
                members.push((member_pid, member_start));
            }
        }
    }
    Ok((members, group_has_process))
}

/// Confirms that `pid` is still the same owned member before it is signalled. `None` means it
/// disappeared between the group scan and this confirmation (or that the pid now names another
/// process), so there is nothing left to signal.
#[cfg(target_os = "linux")]
pub(super) fn leaderless_member_is_owned(
    proc_entry: &impl ProcEntry,
    pid: u32,
    pgid: u32,
    start_time: u64,
    owned_directory: &Path,
) -> Result<Option<()>, NativeProfileError> {
    let stat = match proc_entry.stat(pid) {
        Ok(stat) => stat,
        Err(error) if crate::native_check::process_gone(&error) => return Ok(None),
        Err(_) => return Err(NativeProfileError::CleanupFailed),
    };
    let Some((_, group, actual_start)) = proc_scan_identity(&stat)? else {
        return Ok(None);
    };
    if group != pgid || actual_start != start_time {
        return Ok(None);
    }
    let uid = match proc_entry.directory_uid(pid) {
        Ok(uid) => uid,
        Err(error) if crate::native_check::process_gone(&error) => return Ok(None),
        Err(_) => return Err(NativeProfileError::CleanupFailed),
    };
    if uid != unsafe { libc::geteuid() } {
        return Err(NativeProfileError::CleanupFailed);
    }
    let cwd = match proc_entry.cwd(pid) {
        Ok(cwd) => cwd,
        Err(_) => {
            if departed_after_failed_cwd(proc_entry, pid, start_time)? {
                return Ok(None);
            }
            return Err(NativeProfileError::CleanupFailed);
        }
    };
    if !cwd.starts_with(owned_directory) {
        return Err(NativeProfileError::CleanupFailed);
    }
    Ok(Some(()))
}

/// The state, process group and start time of a `/proc/<pid>/stat` entry, or `None` for a task
/// that is already dead: one in state `X`, or one that the kernel detached from its process group
/// and reports with group `-1`. The kernel samples the state before the group, so a task reaped
/// between the two shows group `-1` next to the state it had just left (`Z`, or even `R`). A dead
/// task neither belongs to a group that still runs nor can be signalled.
#[cfg(target_os = "linux")]
pub(super) fn proc_scan_identity(stat: &str) -> Result<Option<(u8, u32, u64)>, NativeProfileError> {
    let mut fields = stat.rfind(')').map_or("", |close| &stat[close + 1..]).split_whitespace();
    let (state, group) = (fields.next(), fields.nth(1));
    if state == Some("X") || group == Some("-1") {
        return Ok(None);
    }
    parse_proc_state_identity(stat).map(Some).ok_or(NativeProfileError::CleanupFailed)
}

/// The kernel flags (`PF_*`) of a `/proc/<pid>/stat` entry. `stat` is the only file of the entry
/// that carries them: `/proc/<pid>/status` has no such line.
#[cfg(target_os = "linux")]
fn proc_stat_flags(stat: &str) -> Option<u64> {
    let close = stat.rfind(')')?;
    stat[close + 1..].split_whitespace().nth(6)?.parse().ok()
}

#[cfg(target_os = "linux")]
pub(super) fn parse_proc_identity(stat: &str) -> Option<(u32, u64)> {
    parse_proc_state_identity(stat).map(|(_, group, start)| (group, start))
}

#[cfg(target_os = "linux")]
pub(super) fn parse_proc_state_identity(stat: &str) -> Option<(u8, u32, u64)> {
    let close = stat.rfind(')')?;
    let fields: Vec<&str> = stat[close + 1..].split_whitespace().collect();
    Some((
        fields.first()?.as_bytes().first().copied()?,
        fields.get(2)?.parse().ok()?,
        fields.get(19)?.parse().ok()?,
    ))
}
