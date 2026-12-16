//! When is a backend superseded by a newer build of its own executable.
//!
//! The shared-backend identity includes the executable's fingerprint, so every deploy starts
//! a new backend and leaves the old one running for as long as an editor holds its pipe. The
//! workspace lease does not cover this: it yields only to a strictly higher Cargo version, and
//! a rebuild keeps the version.
//!
//! The rule is by modification time of the executable file: a backend is superseded when the
//! executable its launcher now resolves has a STRICTLY newer mtime than the one this process
//! was started from, and its content differs (a touched, unchanged file supersedes nothing).
//! The order is total and has no ties to break: two builds with equal mtime do not supersede
//! each other, so neither leaves, and of two different builds only the older one ever does.

use std::io;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use super::name::{current_exe_path, hash_file, SharedBackendIdentity};

/// What a backend needs to leave when superseded: how long its clients must be quiet, and
/// the verdict. The verdict is a seam: production reads the executable, a test feeds it.
pub struct SupersedePolicy {
    pub quiet: Duration,
    pub superseded: Box<dyn Fn() -> bool + Send>,
}

/// How long a newer executable must stay unchanged before it is read: a non-atomic deploy
/// (truncating write over the running path) moves the mtime from the first bytes and would
/// otherwise make the backend leave with a half-written file.
const REPLACEMENT_SETTLE: Duration = Duration::from_secs(1);

/// The ordering rule, on its own so that it can be fed both sides.
pub fn exe_supersedes(running: SystemTime, resolved: SystemTime) -> bool {
    resolved > running
}

/// Everything the filesystem reports that can change when the file at the path is replaced
/// or rewritten, so a same-mtime replacement is not mistaken for the cached verdict.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ChangeStamp {
    modified: SystemTime,
    len: u64,
    #[cfg(unix)]
    ctime: (i64, i64),
}

fn change_stamp(metadata: &std::fs::Metadata) -> Option<ChangeStamp> {
    let modified = metadata.modified().ok()?;
    let len = metadata.len();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(ChangeStamp { modified, len, ctime: (metadata.ctime(), metadata.ctime_nsec()) })
    }
    #[cfg(not(unix))]
    {
        Some(ChangeStamp { modified, len })
    }
}

#[cfg(unix)]
fn is_executable(path: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 }
}

#[cfg(not(unix))]
fn is_executable(_path: &std::path::Path) -> bool {
    true
}

/// A replacement is ready only when the file at the path is a complete executable: a
/// script with its first line, or a binary image with at least its header.
#[cfg(unix)]
fn complete_executable(path: &std::path::Path) -> bool {
    use std::io::Read;
    // gate-exempt: the candidate replacement executable header, not a source file
    let Ok(mut file) = std::fs::File::open(path) else { return false };
    let mut header = [0u8; 64];
    let read = file.read(&mut header).unwrap_or(0);
    if read == 0 {
        return false;
    }
    let bytes = &header[..read];
    if bytes.starts_with(b"#!") {
        return bytes.contains(&b'\n');
    }
    if bytes.starts_with(b"\x7fELF") {
        return read == header.len() && std::fs::metadata(path).is_ok_and(|meta| meta.len() >= 64);
    }
    const MACH_O: [&[u8]; 4] = [
        &[0xFE, 0xED, 0xFA, 0xCE],
        &[0xFE, 0xED, 0xFA, 0xCF],
        &[0xCE, 0xFA, 0xED, 0xFE],
        &[0xCF, 0xFA, 0xED, 0xFE],
    ];
    MACH_O.iter().any(|magic| bytes.starts_with(magic))
}

#[cfg(not(unix))]
fn complete_executable(_path: &std::path::Path) -> bool {
    true
}

/// The running process's executable, remembered as it was at start, against what the
/// launcher resolves now.
pub struct ExeWatch {
    path: PathBuf,
    running_mtime: SystemTime,
    running_build: [u8; 32],
    running_executable: bool,
    /// The last change stamp that was hashed and what the hash decided, so a newer file
    /// is read once, not on every tick.
    judged: Mutex<Option<(ChangeStamp, bool)>>,
    /// A recent stamp first seen at this instant: it is judged only after it stayed put.
    observed: Mutex<Option<(ChangeStamp, Instant)>>,
}

impl ExeWatch {
    pub fn for_current_exe() -> io::Result<Self> {
        let path = current_exe_path()?;
        let running_executable = is_executable(&path);
        let running_build = SharedBackendIdentity::current_exe_build_fingerprint()?;
        let running_mtime = SharedBackendIdentity::current_exe_build_mtime()?;
        Ok(Self {
            path,
            running_mtime,
            running_build,
            running_executable,
            judged: Mutex::new(None),
            observed: Mutex::new(None),
        })
    }

    #[cfg(test)]
    fn for_file(path: PathBuf) -> io::Result<Self> {
        let metadata = std::fs::metadata(&path)?;
        let running_mtime = metadata.modified()?;
        let running_executable = is_executable(&path);
        let running_build = hash_file(&path)?;
        Ok(Self {
            path,
            running_mtime,
            running_build,
            running_executable,
            judged: Mutex::new(None),
            observed: Mutex::new(None),
        })
    }

    fn settled(&self, stamp: ChangeStamp) -> bool {
        if SystemTime::now()
            .duration_since(stamp.modified)
            .is_ok_and(|age| age >= REPLACEMENT_SETTLE)
        {
            return true;
        }
        let mut observed = self.observed.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        match *observed {
            Some((seen, since)) if seen == stamp => now.duration_since(since) >= REPLACEMENT_SETTLE,
            _ => {
                *observed = Some((stamp, now));
                false
            }
        }
    }

    pub fn superseded(&self) -> bool {
        let Ok(metadata) = std::fs::metadata(&self.path) else { return false };
        let Some(stamp) = change_stamp(&metadata) else { return false };
        if stamp.len == 0
            || !exe_supersedes(self.running_mtime, stamp.modified)
            || (self.running_executable
                && (!is_executable(&self.path) || !complete_executable(&self.path)))
        {
            return false;
        }
        if !self.settled(stamp) {
            return false;
        }
        let mut judged = self.judged.lock().unwrap_or_else(|p| p.into_inner());
        // Without Unix ctime a same-size rewrite can keep the whole stamp, so only a
        // platform that stamps writes may reuse an earlier verdict.
        let cacheable = cfg!(unix);
        if cacheable {
            if let Some((seen, verdict)) = *judged {
                if seen == stamp {
                    return verdict;
                }
            }
        }
        // A file still being written hashes differently on the next tick; only a read that
        // succeeds is judged.
        let Ok(build) = hash_file(&self.path) else { return false };
        let verdict = build != self.running_build;
        if cacheable {
            *judged = Some((stamp, verdict));
        }
        verdict
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_strictly_newer_executable_supersedes() {
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        assert!(exe_supersedes(base, base + Duration::from_secs(1)));
        // Control: equal mtimes do not supersede each other, in either direction, and an
        // older executable never supersedes a newer one.
        assert!(!exe_supersedes(base, base));
        assert!(!exe_supersedes(base + Duration::from_secs(1), base));
    }

    fn write_at(path: &std::path::Path, content: &[u8], secs: u64) {
        std::fs::write(path, content).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs)).unwrap();
    }

    #[test]
    fn a_replaced_file_supersedes_only_when_newer_and_different() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let exe = dir.path().join("app.exe");
        write_at(&exe, b"#!/bin/sh\n#one\n", 1_000);
        let watch = ExeWatch::for_file(exe.clone()).unwrap();
        assert!(!watch.superseded(), "nothing replaced it");
        // Controls: an older file with other content, a newer file with the same content.
        write_at(&exe, b"#!/bin/sh\n#zero\n", 900);
        assert!(!watch.superseded(), "an older build supersedes nothing");
        write_at(&exe, b"#!/bin/sh\n#one\n", 2_000);
        assert!(!watch.superseded(), "a touched, unchanged file supersedes nothing");
        write_at(&exe, b"#!/bin/sh\n#two\n", 3_000);
        assert!(watch.superseded(), "a newer, different build supersedes");
        write_at(&exe, b"#!/bin/sh\n#two\n", 1_000);
        assert!(!watch.superseded(), "the verdict follows the file, not the last answer");
        write_at(&exe, b"#!/bin/sh\n#one\n", 2_500);
        assert!(!watch.superseded(), "the running build at a newer mtime supersedes nothing");
        write_at(&exe, b"#!/bin/sh\n#two\n", 2_500);
        assert!(
            watch.superseded(),
            "a different build under the same newer mtime still supersedes"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_non_executable_replacement_does_not_supersede() {
        use std::os::unix::fs::PermissionsExt;
        let dir = stdx::test_temp::tempdir().unwrap();
        let exe = dir.path().join("app");
        write_at(&exe, b"old", 1_000);
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let watch = ExeWatch::for_file(exe.clone()).unwrap();
        std::fs::rename(&exe, dir.path().join("old")).unwrap();
        write_at(&exe, b"partial", 2_000);
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!watch.superseded(), "a file the launcher cannot execute supersedes nothing");
    }

    #[cfg(unix)]
    #[test]
    fn execute_permission_is_checked_for_this_user() {
        use std::os::unix::fs::PermissionsExt;
        let dir = stdx::test_temp::tempdir().unwrap();
        let exe = dir.path().join("app");
        write_at(&exe, b"#!/bin/sh\nexit 0\n", 1_000);
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let watch = ExeWatch::for_file(exe.clone()).unwrap();
        write_at(&exe, b"#!/bin/sh\nexit 1\n", 2_000);
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o645)).unwrap();
        assert!(!watch.superseded(), "an executable only for others supersedes nothing");
    }

    #[cfg(unix)]
    #[test]
    fn a_partial_executable_image_does_not_supersede() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let dir = stdx::test_temp::tempdir().unwrap();
        let exe = dir.path().join("app");
        write_at(&exe, b"#!/bin/sh\n#old\n", 1_000);
        let watch = ExeWatch::for_file(exe.clone()).unwrap();
        std::fs::rename(&exe, dir.path().join("old")).unwrap();
        let mut file = std::fs::File::create(&exe).unwrap();
        file.set_permissions(std::fs::Permissions::from_mode(0o755)).unwrap();
        file.write_all(b"\x7fELF").unwrap();
        std::thread::sleep(Duration::from_secs(2));
        assert!(!watch.superseded(), "a partial ELF install supersedes nothing");
    }

    #[test]
    fn an_empty_incomplete_replacement_does_not_supersede() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let exe = dir.path().join("app.exe");
        write_at(&exe, b"#!/bin/sh\n#running\n", 1_000);
        let watch = ExeWatch::for_file(exe.clone()).unwrap();
        write_at(&exe, b"", 2_000);
        assert!(!watch.superseded(), "an empty partial install supersedes nothing");
    }
}
