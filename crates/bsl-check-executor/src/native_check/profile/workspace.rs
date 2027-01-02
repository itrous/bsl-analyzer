//! Owned job workspace directory lifecycle and startup orphan cleanup.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use super::process_recovery::{
    cleanup_owned_processes, current_process_start, job_creator_may_be_live,
};
use super::{valid_job_id, NativeProfileError};

pub(super) const OWNER_MARKER: &str = ".native-check-owner";
pub(super) const OWNER_MARKER_PREFIX: &str = "bsl-analyzer-native-check-v1:";
static NEXT_JOB: AtomicU64 = AtomicU64::new(0);

pub(crate) struct JobWorkspace {
    pub(super) path: PathBuf,
}

impl JobWorkspace {
    pub(crate) fn create(work_root: &Path) -> Result<Self, NativeProfileError> {
        let jobs = work_root.join("owned-jobs");
        #[cfg(not(windows))]
        let canonical_jobs = jobs
            .canonicalize()
            .map_err(|_| NativeProfileError::Invalid("worker job root is unavailable"))?;
        #[cfg(windows)]
        let canonical_jobs_path =
            crate::native_check::windows_paths::validate_canonical(&jobs, true).is_ok();
        #[cfg(not(windows))]
        let canonical_jobs_path = canonical_jobs == jobs;
        if !canonical_jobs_path {
            return Err(NativeProfileError::Invalid("worker job root must be canonical"));
        }
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| NativeProfileError::Invalid("system clock is invalid"))?
            .as_nanos();
        let id =
            format!("{}-{time}-{}", std::process::id(), NEXT_JOB.fetch_add(1, Ordering::Relaxed));
        let path = jobs.join(&id);
        #[cfg(windows)]
        crate::native_check::windows_acl::private_directory(&path).map_err(|_| {
            NativeProfileError::Invalid("worker job directory is not privately owned")
        })?;
        #[cfg(not(windows))]
        fs::create_dir(&path)
            .map_err(|_| NativeProfileError::Invalid("worker job directory cannot be created"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).map_err(|_| {
                NativeProfileError::Invalid("worker job directory cannot be secured")
            })?;
        }
        let marker = path.join(OWNER_MARKER);
        let mut file =
            OpenOptions::new().write(true).create_new(true).open(marker).map_err(|_| {
                NativeProfileError::Invalid("worker ownership manifest cannot be written")
            })?;
        let creator_start = current_process_start()
            .ok_or(NativeProfileError::Invalid("worker creator identity cannot be recorded"))?;
        file.write_all(format!("{OWNER_MARKER_PREFIX}{id}:{creator_start}\n").as_bytes())
            .and_then(|_| file.sync_all())
            .map_err(|_| {
                NativeProfileError::Invalid("worker ownership manifest cannot be written")
            })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path.join(OWNER_MARKER), fs::Permissions::from_mode(0o600))
                .map_err(|_| {
                    NativeProfileError::Invalid("worker ownership manifest cannot be secured")
                })?;
        }
        #[cfg(unix)]
        OpenOptions::new()
            .read(true)
            .open(&jobs)
            .and_then(|directory| directory.sync_all())
            .map_err(|_| {
                NativeProfileError::Invalid("worker ownership manifest cannot be synced")
            })?;
        Ok(Self { path })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) async fn cleanup(self, deadline: Instant) -> Result<(), NativeProfileError> {
        let path = self.path;
        let marker = path.join(OWNER_MARKER);
        let marker_content = fs::read(&marker).map_err(|_| NativeProfileError::CleanupFailed)?;
        if marker_content.len() > 256 {
            return Err(NativeProfileError::CleanupFailed);
        }
        let cleanup_path = path.clone();
        bounded_cleanup_thread(deadline, move |cancelled| {
            remove_workspace_payload(&cleanup_path, deadline, cancelled)
                .map_err(|_| NativeProfileError::CleanupFailed)
        })
        .await?;
        if Instant::now() >= deadline {
            return Err(NativeProfileError::CleanupFailed);
        }
        fs::remove_file(&marker).map_err(|_| NativeProfileError::CleanupFailed)?;
        if fs::remove_dir(&path).is_err() {
            if restore_owner_marker(&marker, &marker_content).is_err() {
                return Err(NativeProfileError::CleanupFailed);
            }
            return Err(NativeProfileError::CleanupFailed);
        }
        Ok(())
    }

    pub(crate) fn preserve(self) {}
}

async fn bounded_cleanup_thread<R: Send + 'static>(
    deadline: Instant,
    operation: impl FnOnce(&AtomicBool) -> Result<R, NativeProfileError> + Send + 'static,
) -> Result<R, NativeProfileError> {
    if Instant::now() >= deadline {
        return Err(NativeProfileError::CleanupFailed);
    }
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_cancelled = Arc::clone(&cancelled);
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("native-check-cleanup".to_owned())
        .spawn(move || {
            let result = operation(&worker_cancelled);
            let _ = sender.send(result);
        })
        .map_err(|_| NativeProfileError::CleanupFailed)?;
    match tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), receiver).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) | Err(_) => {
            cancelled.store(true, Ordering::Release);
            Err(NativeProfileError::CleanupFailed)
        }
    }
}

fn remove_workspace_payload(
    path: &Path,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> std::io::Result<()> {
    for entry in fs::read_dir(path)? {
        if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "cleanup deadline"));
        }
        let entry = entry?;
        if entry.file_name() == OWNER_MARKER {
            continue;
        }
        let file_type = entry.file_type()?;
        if file_type.is_dir() && !file_type.is_symlink() {
            remove_workspace_tree(&entry.path(), deadline, cancelled)?;
            fs::remove_dir(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

fn remove_workspace_tree(
    path: &Path,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> std::io::Result<()> {
    for entry in fs::read_dir(path)? {
        if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "cleanup deadline"));
        }
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_dir() && !file_type.is_symlink() {
            remove_workspace_tree(&entry.path(), deadline, cancelled)?;
            fs::remove_dir(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

fn restore_owner_marker(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(path)?;
    file.write_all(content)?;
    file.sync_all()
}

pub(super) async fn cleanup_owned_jobs(
    jobs: &Path,
    stop_clock: &crate::native_check::compiler::StopClock,
) -> Result<(), NativeProfileError> {
    let recovery_deadline = stop_clock.cleanup_deadline();
    let entries = fs::read_dir(jobs).map_err(|_| NativeProfileError::CleanupFailed)?;
    for entry in entries {
        let entry = entry.map_err(|_| NativeProfileError::CleanupFailed)?;
        let file_type = entry.file_type().map_err(|_| NativeProfileError::CleanupFailed)?;
        if file_type.is_symlink() || !file_type.is_dir() {
            continue;
        }
        let path = entry.path();
        #[cfg(windows)]
        let canonical_job =
            crate::native_check::windows_paths::validate_canonical(&path, true).is_ok();
        #[cfg(not(windows))]
        let canonical_job = path.canonicalize().ok().as_deref() == Some(path.as_path());
        if path.parent() != Some(jobs) || !canonical_job {
            return Err(NativeProfileError::CleanupFailed);
        }
        let marker = path.join(OWNER_MARKER);
        let _marker_meta = match fs::symlink_metadata(&marker) {
            Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            _ => return Err(NativeProfileError::CleanupFailed),
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            if _marker_meta.uid() != unsafe { libc::geteuid() }
                || _marker_meta.permissions().mode() & 0o777 != 0o600
            {
                return Err(NativeProfileError::CleanupFailed);
            }
            let dir_meta = fs::metadata(&path).map_err(|_| NativeProfileError::CleanupFailed)?;
            if dir_meta.uid() != unsafe { libc::geteuid() }
                || dir_meta.permissions().mode() & 0o777 != 0o700
            {
                return Err(NativeProfileError::CleanupFailed);
            }
        }
        let Some(id) = path.file_name().and_then(|name| name.to_str()) else {
            return Err(NativeProfileError::CleanupFailed);
        };
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if _marker_meta.file_attributes()
                & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
                != 0
            {
                continue;
            }
        }
        let Some(creator_start) =
            fs::read_to_string(&marker).ok().and_then(|content| parse_owner_marker(&content, id))
        else {
            return Err(NativeProfileError::CleanupFailed);
        };
        if !valid_job_id(id) {
            return Err(NativeProfileError::CleanupFailed);
        }
        if job_creator_may_be_live(id, creator_start)? {
            continue;
        }
        let deadline = recovery_deadline;
        let recovery_path = path.clone();
        bounded_cleanup_thread(deadline, move |cancelled| {
            cleanup_owned_processes(&recovery_path, deadline, cancelled)
        })
        .await?;
        JobWorkspace { path }.cleanup(deadline).await?;
    }
    Ok(())
}

fn parse_owner_marker(content: &str, id: &str) -> Option<u64> {
    let value = content.strip_prefix(OWNER_MARKER_PREFIX)?.strip_suffix('\n')?;
    let (recorded_id, start) = value.split_once(':')?;
    if recorded_id != id || value.matches(':').count() != 1 {
        return None;
    }
    start.parse::<u64>().ok().filter(|start| *start > 0)
}
