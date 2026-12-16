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
use std::time::{Duration, SystemTime};

use super::name::{current_exe_path, hash_file, SharedBackendIdentity};

/// What a backend needs to leave when superseded: how long its clients must be quiet, and
/// the verdict. The verdict is a seam: production reads the executable, a test feeds it.
pub struct SupersedePolicy {
    pub quiet: Duration,
    pub superseded: Box<dyn Fn() -> bool + Send>,
}

/// The ordering rule, on its own so that it can be fed both sides.
pub fn exe_supersedes(running: SystemTime, resolved: SystemTime) -> bool {
    resolved > running
}

/// The running process's executable, remembered as it was at start, against what the
/// launcher resolves now.
pub struct ExeWatch {
    path: PathBuf,
    running_mtime: SystemTime,
    running_build: [u8; 32],
    /// The last resolved mtime that was hashed and what the hash decided, so a newer file
    /// is read once, not on every tick.
    judged: Mutex<Option<(SystemTime, bool)>>,
}

impl ExeWatch {
    pub fn for_current_exe() -> io::Result<Self> {
        let path = current_exe_path()?;
        let running_mtime = std::fs::metadata(&path)?.modified()?;
        let running_build = SharedBackendIdentity::current_exe_build_fingerprint()?;
        Ok(Self { path, running_mtime, running_build, judged: Mutex::new(None) })
    }

    #[cfg(test)]
    fn for_file(path: PathBuf) -> io::Result<Self> {
        let running_mtime = std::fs::metadata(&path)?.modified()?;
        let running_build = hash_file(&path)?;
        Ok(Self { path, running_mtime, running_build, judged: Mutex::new(None) })
    }

    pub fn superseded(&self) -> bool {
        let Ok(resolved) = std::fs::metadata(&self.path).and_then(|m| m.modified()) else {
            return false;
        };
        if !exe_supersedes(self.running_mtime, resolved) {
            return false;
        }
        let mut judged = self.judged.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((seen, verdict)) = *judged {
            if seen == resolved {
                return verdict;
            }
        }
        // A file still being written hashes differently on the next tick; only a read that
        // succeeds is judged.
        let Ok(build) = hash_file(&self.path) else { return false };
        let verdict = build != self.running_build;
        *judged = Some((resolved, verdict));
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
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs)).unwrap();
    }

    #[test]
    fn a_replaced_file_supersedes_only_when_newer_and_different() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let exe = dir.path().join("app.exe");
        write_at(&exe, b"build one", 1_000);
        let watch = ExeWatch::for_file(exe.clone()).unwrap();
        assert!(!watch.superseded(), "nothing replaced it");
        // Controls: an older file with other content, a newer file with the same content.
        write_at(&exe, b"build zero", 900);
        assert!(!watch.superseded(), "an older build supersedes nothing");
        write_at(&exe, b"build one", 2_000);
        assert!(!watch.superseded(), "a touched, unchanged file supersedes nothing");
        write_at(&exe, b"build two", 3_000);
        assert!(watch.superseded(), "a newer, different build supersedes");
        write_at(&exe, b"build two", 1_000);
        assert!(!watch.superseded(), "the verdict follows the file, not the last answer");
    }
}
