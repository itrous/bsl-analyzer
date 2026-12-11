use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

const PREFIX: &str = "bsl-tests-";
const STALE_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

static ROOT: OnceLock<PathBuf> = OnceLock::new();
static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Per-process scratch root `<system temp>/bsl-tests-<pid>-<n>`.
///
/// The root is deliberately not removed at process exit: a failing test is easier to debug when
/// its files survive, and the 24-hour sweep of sibling roots bounds the disk use.
pub fn root() -> &'static Path {
    ROOT.get_or_init(|| {
        #[allow(
            clippy::disallowed_methods,
            reason = "the run root is created in the system temp dir, which is the one place this helper is meant to read it"
        )]
        let temp = std::env::temp_dir();
        let root = create_root(&temp, std::process::id());
        sweep_stale(&temp, &root, SystemTime::now(), STALE_AFTER);
        root
    })
}

/// Fresh empty directory inside [`root`]; `name` stays in the path to show which test made it.
pub fn unique_dir(name: &str) -> PathBuf {
    claim_dir(root(), name, &COUNTER)
}

// Only a directory made by this call is handed out. `create_dir_all` would accept one that
// already exists, so any naming scheme that ever repeats a name - a clock read twice inside one
// tick, a counter restarted, a leftover planted by hand - would give two callers the same
// directory, and files they write under equal names would overwrite each other with no error at
// all. Creating exclusively turns that into another turn of the counter.
//
// The counter is a parameter so a test can hand in its own: the process-wide one moves whenever
// any other test asks for a directory, and a test that has to know which name comes next cannot
// share it.
fn claim_dir(root: &Path, name: &str, counter: &AtomicU64) -> PathBuf {
    loop {
        let dir = root.join(format!("{name}-{}", counter.fetch_add(1, Ordering::Relaxed)));
        match std::fs::create_dir(&dir) {
            Ok(()) => return dir,
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => {
                panic!("failed to create the test temp directory {}: {err}", dir.display())
            }
        }
    }
}

// Only a directory made by this call is used. Whatever already holds the name may be the leftover
// of a finished process with the same pid, undeletable, or planted by another user as a symlink,
// and reusing it would break the promise of `unique_dir`, whose counter restarts in every process.
fn create_root(temp: &Path, pid: u32) -> PathBuf {
    let mut attempt = 0u32;
    loop {
        let root = temp.join(format!("{PREFIX}{pid}-{attempt}"));
        match std::fs::create_dir(&root) {
            Ok(()) => return root,
            Err(err) if err.kind() == ErrorKind::AlreadyExists => attempt += 1,
            Err(err) => panic!("failed to create the test temp root {}: {err}", root.display()),
        }
    }
}

// Every error is ignored: a sibling may belong to a live run, be locked, or be owned by another
// user, and cleanup of foreign leftovers must never fail a test.
fn sweep_stale(temp: &Path, own_root: &Path, now: SystemTime, max_age: Duration) {
    let Ok(entries) = std::fs::read_dir(temp) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == own_root || !entry.file_name().to_string_lossy().starts_with(PREFIX) {
            continue;
        }
        let Ok(modified) = entry.metadata().and_then(|meta| meta.modified()) else { continue };
        if now.duration_since(modified).is_ok_and(|age| age > max_age) {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_is_stable_and_pid_named() {
        assert_eq!(root(), root());
        assert!(root().is_dir());
        let name = root().file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with(&format!("{PREFIX}{}-", std::process::id())));
    }

    #[test]
    fn unique_dirs_differ() {
        let a = unique_dir("same");
        let b = unique_dir("same");
        assert_ne!(a, b);
        assert!(a.is_dir() && b.is_dir());
        assert!(a.starts_with(root()));
    }

    // A name already on disk is never handed out a second time. This is what keeps two callers
    // asking under one name - which is how concurrent tests of a single binary ask - from sharing
    // a directory and overwriting each other's files under equal file names.
    #[test]
    fn a_taken_dir_name_is_skipped() {
        let root = unique_dir("claim");
        let counter = AtomicU64::new(0);
        let squatted = root.join("page-0");
        std::fs::create_dir_all(&squatted).unwrap();
        std::fs::write(squatted.join("planted"), "").unwrap();

        let claimed = claim_dir(&root, "page", &counter);

        assert_ne!(claimed, squatted, "a name already taken must not be handed out");
        assert_eq!(claimed, root.join("page-1"), "the counter moves on to the next name");
        assert_eq!(std::fs::read_dir(&claimed).unwrap().count(), 0, "the claim starts empty");
        assert!(squatted.join("planted").exists(), "the squatter keeps its files");
    }

    // The invariant above, exercised the way it is actually leaned on: many callers asking under
    // one name at the same instant. It cannot pin the naming scheme by itself - a clock-based name
    // repeats only sometimes, and a run that happens not to collide proves nothing - so it stands
    // beside the deterministic test, not instead of it.
    #[test]
    fn concurrent_callers_of_one_name_get_their_own_dirs() {
        use std::sync::{Arc, Barrier, Mutex};

        let threads = 8;
        let made: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
        for _ in 0..64 {
            let barrier = Arc::new(Barrier::new(threads));
            let handles: Vec<_> = (0..threads)
                .map(|_| {
                    let barrier = Arc::clone(&barrier);
                    let made = Arc::clone(&made);
                    std::thread::spawn(move || {
                        barrier.wait();
                        made.lock().unwrap().push(unique_dir("shared-name"));
                    })
                })
                .collect();
            for handle in handles {
                handle.join().unwrap();
            }
        }

        let mut dirs = made.lock().unwrap().clone();
        let drawn = dirs.len();
        dirs.sort();
        dirs.dedup();
        assert_eq!(dirs.len(), drawn, "two concurrent callers were handed the same directory");
        assert!(dirs.iter().all(|dir| dir.is_dir()));
    }

    #[test]
    fn sweep_removes_only_stale_prefixed_siblings() {
        let temp = unique_dir("sweep");
        let own = temp.join(format!("{PREFIX}own"));
        let sibling = temp.join(format!("{PREFIX}sibling"));
        let other = temp.join("unrelated");
        for dir in [&own, &sibling, &other] {
            std::fs::create_dir_all(dir).unwrap();
        }

        let now = SystemTime::now();
        sweep_stale(&temp, &own, now, STALE_AFTER);
        assert!(sibling.exists(), "a sibling younger than the limit stays");

        sweep_stale(&temp, &own, now + 2 * STALE_AFTER, STALE_AFTER);
        assert!(!sibling.exists(), "a sibling older than the limit goes");
        assert!(own.exists() && other.exists());
    }

    // Roots outlive their process, so a later process can get the same pid and find the old root.
    #[test]
    fn a_taken_root_name_is_skipped() {
        let temp = unique_dir("taken-root");
        let leftover = create_root(&temp, 7);
        std::fs::write(leftover.join("leftover"), "").unwrap();

        let root = create_root(&temp, 7);

        assert_ne!(root, leftover);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        assert!(leftover.join("leftover").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_planted_symlink_does_not_redirect_the_root() {
        let temp = unique_dir("planted-root");
        let target = temp.join("target");
        std::fs::create_dir_all(&target).unwrap();
        std::os::unix::fs::symlink(&target, temp.join(format!("{PREFIX}7-0"))).unwrap();

        let root = create_root(&temp, 7);

        assert!(root.symlink_metadata().unwrap().is_dir());
        assert_eq!(root.file_name().unwrap().to_str().unwrap(), format!("{PREFIX}7-1"));
    }
}
