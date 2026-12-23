use std::io::{self, ErrorKind};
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
        let temp = absolute_system_temp().expect("resolve system test temp directory");
        let root = create_root(&temp, std::process::id());
        sweep_stale(&temp, &root, PREFIX, SystemTime::now(), STALE_AFTER);
        root
    })
}

fn absolute_system_temp() -> io::Result<PathBuf> {
    #[allow(
        clippy::disallowed_methods,
        reason = "the normal test root belongs in the configured system temp dir"
    )]
    let temp = std::env::temp_dir();
    // Capture a relative TMPDIR against the initial working directory, not each caller's cwd.
    if temp.is_absolute() {
        Ok(temp)
    } else if temp.as_os_str().is_empty() {
        std::env::current_dir()
    } else {
        std::path::absolute(temp)
    }
}

/// Fresh empty directory inside [`root`]; `name` stays in the path to show which test made it.
pub fn unique_dir(name: &str) -> PathBuf {
    claim_dir(root(), name, &COUNTER)
}

/// Fresh temporary directory for a test, created inside [`root`].
pub fn tempdir() -> std::io::Result<tempfile::TempDir> {
    tempfile::Builder::new().prefix(PREFIX).tempdir_in(root())
}

/// [`tempdir`]'s counterpart for a single file: `tempfile::NamedTempFile::new()` rooted in
/// [`root`].
pub fn named_tempfile() -> std::io::Result<tempfile::NamedTempFile> {
    tempfile::Builder::new().prefix(PREFIX).tempfile_in(root())
}

/// Test scratch for pathname sockets that must fit in `sockaddr_un::sun_path`.
/// On Unix, use the configured temp directory if it is short enough, otherwise `/tmp`.
/// Socket runs are swept only inside their own private namespace. Other platforms use [`tempdir`].
pub fn socket_tempdir() -> io::Result<tempfile::TempDir> {
    #[cfg(unix)]
    {
        static SOCKET_ROOT: OnceLock<tempfile::TempDir> = OnceLock::new();
        socket_tempdir_with(&SOCKET_ROOT, SOCKET_BROKER_RESERVE)
    }
    #[cfg(not(unix))]
    tempdir()
}

/// Test scratch for pathname sockets with a short leaf under the returned directory, such as
/// `.X11-unix/X<display>`. On Unix, use the configured temp directory if the resulting socket
/// path fits `sockaddr_un::sun_path`, otherwise `/tmp`. Other platforms use [`tempdir`].
pub fn short_socket_tempdir() -> io::Result<tempfile::TempDir> {
    #[cfg(unix)]
    {
        static SHORT_SOCKET_ROOT: OnceLock<tempfile::TempDir> = OnceLock::new();
        socket_tempdir_with(&SHORT_SOCKET_ROOT, SOCKET_SHORT_RESERVE)
    }
    #[cfg(not(unix))]
    tempdir()
}

#[cfg(unix)]
fn socket_tempdir_with(
    cache: &'static OnceLock<tempfile::TempDir>,
    reserve: usize,
) -> io::Result<tempfile::TempDir> {
    // Static storage keeps the run root until the age-based sweep even if a test is killed.
    let root = match cache.get() {
        Some(root) => root,
        None => {
            let uid = unsafe { libc::geteuid() };
            let namespace = socket_namespace_reserving(&absolute_system_temp()?, uid, reserve);
            let candidate = socket_run_root(&namespace, uid)?;
            // A failed attempt leaves the cell empty; a concurrent loser drops its guard.
            cache.get_or_init(|| candidate)
        }
    };
    private_socket_dir(root.path(), SOCKET_DIR_PREFIX)
}

#[cfg(unix)]
const SOCKET_RUN_PREFIX: &str = "r";
#[cfg(unix)]
const SOCKET_DIR_PREFIX: &str = "s";
#[cfg(unix)]
const SOCKET_RANDOM_BYTES: usize = 6;
// `sockaddr_un::sun_path` holds 108 bytes on Linux, 104 elsewhere, including the NUL.
#[cfg(unix)]
const SOCKET_SUN_PATH_MAX: usize = if cfg!(target_os = "linux") { 108 } else { 104 };
// Leave 60 bytes for `/state/runtime/bsl-mcp/<32 hex digits>.sock` and one for the NUL.
#[cfg(unix)]
const SOCKET_BROKER_RESERVE: usize = 61;
// Leave room for `/x11/.X11-unix/X<display>` and the terminating NUL.
#[cfg(unix)]
const SOCKET_SHORT_RESERVE: usize = 32;
#[cfg(all(test, unix))]
const SOCKET_SCRATCH_MAX: usize = SOCKET_SUN_PATH_MAX - SOCKET_BROKER_RESERVE;

#[cfg(all(test, unix))]
fn socket_namespace(configured: &Path, uid: u32) -> PathBuf {
    socket_namespace_reserving(configured, uid, SOCKET_BROKER_RESERVE)
}

#[cfg(unix)]
fn socket_namespace_reserving(configured: &Path, uid: u32, reserve: usize) -> PathBuf {
    let leaf = format!("bsl{uid:x}");
    let preferred = configured.join(&leaf);
    let run_and_child =
        2 * (1 + SOCKET_RANDOM_BYTES) + SOCKET_RUN_PREFIX.len() + SOCKET_DIR_PREFIX.len();
    if preferred.as_os_str().as_encoded_bytes().len() + run_and_child + reserve
        <= SOCKET_SUN_PATH_MAX
    {
        preferred
    } else {
        Path::new("/tmp").join(leaf)
    }
}

#[cfg(unix)]
fn socket_run_root(namespace: &Path, uid: u32) -> io::Result<tempfile::TempDir> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    match std::fs::DirBuilder::new().mode(0o700).create(namespace) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    // Never follow a pre-existing link or sweep a directory another user could populate.
    let meta = std::fs::symlink_metadata(namespace)?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o777 != 0o700 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!("not a private test socket namespace: {}", namespace.display()),
        ));
    }
    let root = private_socket_dir(namespace, SOCKET_RUN_PREFIX)?;
    sweep_stale(namespace, root.path(), SOCKET_RUN_PREFIX, SystemTime::now(), STALE_AFTER);
    Ok(root)
}

#[cfg(unix)]
fn private_socket_dir(parent: &Path, prefix: &str) -> io::Result<tempfile::TempDir> {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::Builder::new()
        .prefix(prefix)
        .rand_bytes(SOCKET_RANDOM_BYTES)
        .tempdir_in(parent)?;
    // The parent has already been checked; no other user can replace this freshly claimed child.
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
    Ok(dir)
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
fn sweep_stale(temp: &Path, own_root: &Path, prefix: &str, now: SystemTime, max_age: Duration) {
    let Ok(entries) = std::fs::read_dir(temp) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == own_root || !entry.file_name().to_string_lossy().starts_with(prefix) {
            continue;
        }
        let Ok(modified) = entry.metadata().and_then(|meta| meta.modified()) else { continue };
        if now.duration_since(modified).is_ok_and(|age| age > max_age) {
            if let Err(err) = std::fs::remove_dir_all(&path) {
                if err.kind() == ErrorKind::PermissionDenied {
                    make_tree_removable(&path);
                    let _ = std::fs::remove_dir_all(&path);
                }
            }
        }
    }
}

#[cfg(unix)]
fn make_tree_removable(root: &Path) {
    use std::os::unix::fs::PermissionsExt;

    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            if meta.permissions().mode() & 0o700 != 0o700 {
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700));
            }
            if let Ok(entries) = std::fs::read_dir(&path) {
                for entry in entries.flatten() {
                    stack.push(entry.path());
                }
            }
        }
    }
}

#[cfg(not(unix))]
fn make_tree_removable(_root: &Path) {}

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
    fn tempdir_and_named_tempfile_live_under_the_per_run_root() {
        let dir = tempdir().unwrap();
        assert!(dir.path().starts_with(root()), "{}", dir.path().display());
        let file = named_tempfile().unwrap();
        assert!(file.path().starts_with(root()), "{}", file.path().display());
        assert!(file.path().is_file());
    }

    #[test]
    fn unique_dirs_differ() {
        let a = unique_dir("same");
        let b = unique_dir("same");
        assert_ne!(a, b);
        assert!(a.is_dir() && b.is_dir());
        assert!(a.starts_with(root()));
    }

    #[test]
    fn tempdir_lands_under_the_run_root() {
        let dir = tempdir().unwrap();
        assert!(dir.path().starts_with(root()));
        assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
        let name = dir.path().file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with(PREFIX), "the name shows where it came from, and is not .tmp*");

        #[allow(
            clippy::disallowed_methods,
            reason = "positive control: the banned call is exactly what this test compares the wrapper against"
        )]
        let plain = tempfile::tempdir().unwrap();
        assert!(!plain.path().starts_with(root()));
    }

    #[cfg(unix)]
    #[test]
    fn socket_tempdirs_share_a_short_private_run_root() {
        use std::os::unix::fs::PermissionsExt;

        let first = socket_tempdir().unwrap();
        let second = socket_tempdir().unwrap();
        let root = first.path().parent().unwrap();
        let namespace =
            socket_namespace(&absolute_system_temp().unwrap(), unsafe { libc::geteuid() });
        assert_eq!(root.parent(), Some(namespace.as_path()));
        assert_eq!(second.path().parent(), Some(root));
        assert_ne!(first.path(), second.path());
        assert!(first.path().as_os_str().as_encoded_bytes().len() <= SOCKET_SCRATCH_MAX);
        for path in [namespace.as_path(), root, first.path(), second.path()] {
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        }
    }

    #[cfg(unix)]
    #[test]
    fn socket_namespace_uses_configured_temp_if_it_fits() {
        assert_eq!(
            socket_namespace(Path::new("/var/tmp"), u32::MAX).parent(),
            Some(Path::new("/var/tmp"))
        );
        let configured = Path::new("/var/tmp/fit913longx");
        assert_eq!(socket_namespace(configured, 1000).parent(), Some(configured));
        let long = Path::new("/tmp").join("x".repeat(48));
        assert_eq!(socket_namespace(&long, u32::MAX).parent(), Some(Path::new("/tmp")));
        let medium = Path::new("/var/tmp/ci-native-check-scratch");
        assert_eq!(socket_namespace(medium, 1000).parent(), Some(Path::new("/tmp")));
        assert_eq!(
            socket_namespace_reserving(medium, 1000, SOCKET_SHORT_RESERVE).parent(),
            Some(medium)
        );
    }

    #[cfg(unix)]
    #[test]
    fn socket_sweep_stays_inside_its_namespace() {
        let base = tempdir().unwrap();
        let namespace = base.path().join("socket-namespace");
        let uid = unsafe { libc::geteuid() };
        let stale = socket_run_root(&namespace, uid).unwrap();
        let unrelated = base.path().join("bsl-tests-unrelated");
        std::fs::create_dir(&unrelated).unwrap();
        let old = SystemTime::now() - 2 * STALE_AFTER;
        for path in [stale.path(), unrelated.as_path()] {
            std::fs::File::open(path).unwrap().set_modified(old).unwrap();
        }
        let own = socket_run_root(&namespace, uid).unwrap();
        assert!(!stale.path().exists());
        assert!(own.path().is_dir() && unrelated.is_dir());

        let link = base.path().join("linked-namespace");
        std::os::unix::fs::symlink(&namespace, &link).unwrap();
        assert_eq!(socket_run_root(&link, uid).unwrap_err().kind(), ErrorKind::PermissionDenied);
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
        sweep_stale(&temp, &own, PREFIX, now, STALE_AFTER);
        assert!(sibling.exists(), "a sibling younger than the limit stays");

        sweep_stale(&temp, &own, PREFIX, now + 2 * STALE_AFTER, STALE_AFTER);
        assert!(!sibling.exists(), "a sibling older than the limit goes");
        assert!(own.exists() && other.exists());
    }

    #[cfg(unix)]
    #[test]
    fn sweep_removes_stale_sibling_with_unreadable_subdir() {
        use std::os::unix::fs::PermissionsExt;

        let temp = unique_dir("sweep-locked");
        let own = temp.join(format!("{PREFIX}own"));
        let sibling = temp.join(format!("{PREFIX}sibling"));
        let locked = sibling.join("locked");
        std::fs::create_dir_all(&own).unwrap();
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("file.bsl"), "").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

        let now = SystemTime::now();
        sweep_stale(&temp, &own, PREFIX, now + 2 * STALE_AFTER, STALE_AFTER);
        assert!(!sibling.exists(), "a stale sibling with chmod 000 subdir must be cleaned");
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
