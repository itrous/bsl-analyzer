//! A pause gate for reading source files.
//!
//! An external tool that rewrites the configuration sources in bulk (`1cv8 DESIGNER
//! /DumpConfigToFiles` touches tens of thousands of files) fails with a sharing violation on
//! every file this process holds open at that moment: Windows negotiates sharing in BOTH
//! directions, so even a plain `std::fs::read` makes the writer's exclusive open fail. The only
//! cure is not to read while the writer works.
//!
//! The signal is a file, `<source-dir>/.bsl-analyzer/watch-paused`, because the daemon is
//! reached through a broker socket and a build step cannot ask it anything over the wire:
//!
//! * the content is a deadline, epoch seconds, until which readers stay away;
//! * an EMPTY file (or one whose content is not a number) is a lease of [`EMPTY_FILE_LEASE`]
//!   counted from the file's mtime, so a client that dies cannot freeze the daemon;
//! * a deadline further than [`MAX_PAUSE`] past the file's mtime is cut to that, for the same
//!   reason: refreshing a pause means rewriting the file;
//! * a deadline in the past, or no file, is no pause. Nothing has to clean up after a pause.
//!
//! A source tree is covered once [`register`] has named its root; the registry is process-wide
//! and answers by path prefix. Readers use it in one of two ways, chosen by what a refusal costs
//! them:
//!
//! * [`is_paused`] for a reader that can DEFER (a file watcher records the path and re-reads it
//!   on resume);
//! * [`wait_until_open`] for a reader that cannot (a metadata load turns an error into an empty
//!   configuration and caches it, so it must not be refused, only held back). The wait sleeps in
//!   short slices, never spins, and ends by itself when the lease runs out.
//!
//! The state is re-read at most once per gate [`ttl`](PauseGate::with_ttl), so a reader asking
//! once per file costs an atomic load and a clock read, not a file-system call.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Directory of the signal file inside the source directory.
pub const SIGNAL_DIR: &str = ".bsl-analyzer";
/// Name of the signal file.
pub const SIGNAL_FILE: &str = "watch-paused";
/// What an empty (or unreadable-as-a-number) signal file means: a lease from its mtime.
pub const EMPTY_FILE_LEASE: Duration = Duration::from_secs(120);
/// The longest a pause lasts past the signal file's mtime, whatever deadline it states.
pub const MAX_PAUSE: Duration = Duration::from_secs(30 * 60);
/// How long a gate trusts what it read before it looks at the file again.
pub const DEFAULT_TTL: Duration = Duration::from_millis(50);
/// Longest single sleep of [`wait_until_open`]: the bound on how late a resume is noticed.
const WAIT_SLICE: Duration = Duration::from_millis(100);

/// The signal file of a source directory.
pub fn signal_path(source_dir: &Path) -> PathBuf {
    source_dir.join(SIGNAL_DIR).join(SIGNAL_FILE)
}

/// The deadline a signal file states, or `None` when it states no pause at `now`.
///
/// Pure, so the lease rules can be checked without a file system. `mtime` is the file's
/// modification time; without it a lease cannot be counted and the file means no pause.
pub fn evaluate(content: &[u8], mtime: Option<SystemTime>, now: SystemTime) -> Option<SystemTime> {
    let mtime = mtime?;
    let lease_end = mtime.checked_add(EMPTY_FILE_LEASE).unwrap_or(mtime);
    let cap = mtime.checked_add(MAX_PAUSE).unwrap_or(mtime);
    let deadline = std::str::from_utf8(content)
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        .map_or(lease_end, |secs| {
            UNIX_EPOCH.checked_add(Duration::from_secs(secs)).map_or(cap, |stated| stated.min(cap))
        });
    (deadline > now).then_some(deadline)
}

/// One watched source directory and its signal file.
#[derive(Debug)]
pub struct PauseGate {
    root: PathBuf,
    signal: PathBuf,
    ttl: Duration,
    seen: Mutex<Option<(Instant, Option<SystemTime>)>>,
}

impl PauseGate {
    pub fn new(root: &Path) -> Self {
        Self::with_ttl(root, DEFAULT_TTL)
    }

    /// `ttl` of zero re-reads the file on every question.
    pub fn with_ttl(root: &Path, ttl: Duration) -> Self {
        Self { root: root.to_path_buf(), signal: signal_path(root), ttl, seen: Mutex::new(None) }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The end of the pause in force now, or `None`.
    pub fn deadline(&self) -> Option<SystemTime> {
        self.deadline_at(SystemTime::now())
    }

    pub fn deadline_at(&self, now: SystemTime) -> Option<SystemTime> {
        let mut seen = self.seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let fresh = seen.as_ref().is_some_and(|(at, _)| at.elapsed() < self.ttl);
        if !fresh {
            *seen = Some((Instant::now(), self.read_deadline(now)));
        }
        seen.as_ref().and_then(|(_, deadline)| *deadline).filter(|deadline| *deadline > now)
    }

    /// Forget what was seen, so the next question reads the file. For the process that has just
    /// written or removed the signal itself and cannot wait out the ttl.
    fn forget(&self) {
        *self.seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    fn read_deadline(&self, now: SystemTime) -> Option<SystemTime> {
        // The signal file lives outside anything a reader is gated on, so reading it here is
        // not itself a read the gate has to cover.
        let mtime = std::fs::metadata(&self.signal).ok()?.modified().ok();
        let content = std::fs::read(&self.signal).unwrap_or_default();
        evaluate(&content, mtime, now)
    }
}

static GATES: RwLock<Vec<Arc<PauseGate>>> = RwLock::new(Vec::new());
/// Lets a process that never registered a gate skip the lock on every question.
static GATE_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Cover `root` (a source directory) with a gate. Registering a root twice returns the first
/// gate.
pub fn register(root: &Path) -> Arc<PauseGate> {
    register_gate(PauseGate::new(root))
}

/// [`register`] with a gate the caller built, for a custom `ttl`.
pub fn register_gate(gate: PauseGate) -> Arc<PauseGate> {
    let mut gates = GATES.write().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(existing) = gates.iter().find(|existing| existing.root == gate.root) {
        return Arc::clone(existing);
    }
    let gate = Arc::new(gate);
    gates.push(Arc::clone(&gate));
    GATE_COUNT.store(gates.len(), Ordering::Release);
    gate
}

/// Stop covering `root`.
pub fn unregister(root: &Path) {
    let mut gates = GATES.write().unwrap_or_else(|poisoned| poisoned.into_inner());
    gates.retain(|gate| gate.root != root);
    GATE_COUNT.store(gates.len(), Ordering::Release);
}

/// Every gate whose root contains `path`. A path is covered by all of them: a pause signalled
/// at the workspace root and one signalled at a nested source root both stop the same read.
pub fn gates_for(path: &Path) -> Vec<Arc<PauseGate>> {
    if GATE_COUNT.load(Ordering::Acquire) == 0 {
        return Vec::new();
    }
    let gates = GATES.read().unwrap_or_else(|poisoned| poisoned.into_inner());
    gates.iter().filter(|gate| path.starts_with(&gate.root)).map(Arc::clone).collect()
}

/// The end of the latest pause covering `path`, or `None` when it may be read.
pub fn pause_deadline(path: &Path) -> Option<SystemTime> {
    latest_deadline(&gates_for(path))
}

fn latest_deadline(gates: &[Arc<PauseGate>]) -> Option<SystemTime> {
    gates.iter().filter_map(|gate| gate.deadline()).max()
}

/// Whether `path` lies under a root whose pause is in force. For a reader that can defer.
pub fn is_paused(path: &Path) -> bool {
    pause_deadline(path).is_some()
}

/// How a [`wait_until_open`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wait {
    /// The path may be read now (it was never paused, or the pause ended).
    Open,
    /// `cancelled` said stop first.
    Cancelled,
}

/// Block until `path` may be read. For a reader that cannot defer.
///
/// Bounded: the longest a pause lasts is [`MAX_PAUSE`] from its signal file's mtime. Sleeps in
/// slices of at most 100 ms, so a resume is noticed promptly and nothing spins.
pub fn wait_until_open(path: &Path, cancelled: &dyn Fn() -> bool) -> Wait {
    let gates = gates_for(path);
    if gates.is_empty() {
        return Wait::Open;
    }
    loop {
        if cancelled() {
            return Wait::Cancelled;
        }
        let Some(deadline) = latest_deadline(&gates) else { return Wait::Open };
        let remaining = deadline.duration_since(SystemTime::now()).unwrap_or_default();
        std::thread::sleep(remaining.min(WAIT_SLICE));
    }
}

fn forget_seen(source_dir: &Path) {
    let gates = GATES.read().unwrap_or_else(|poisoned| poisoned.into_inner());
    for gate in gates.iter().filter(|gate| gate.root == source_dir) {
        gate.forget();
    }
}

/// Pause reading under `source_dir` for `lasting` (cut to [`MAX_PAUSE`]) by writing the signal
/// file. The same file a build step writes by hand; this is the entry for a client that already
/// has a session. Calling it again refreshes the deadline.
pub fn pause(source_dir: &Path, lasting: Duration) -> io::Result<SystemTime> {
    let deadline = SystemTime::now() + lasting.min(MAX_PAUSE);
    let secs = deadline.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs() + 1);
    let signal = signal_path(source_dir);
    if let Some(parent) = signal.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Renamed into place so a reader never sees a half-written number (which would read as an
    // empty file, a lease from mtime: harmless, but needless).
    let staged = signal.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&staged, secs.to_string())?;
    if let Err(error) = std::fs::rename(&staged, &signal) {
        let _ = std::fs::remove_file(&staged);
        return Err(error);
    }
    forget_seen(source_dir);
    Ok(UNIX_EPOCH + Duration::from_secs(secs))
}

/// Lift the pause under `source_dir`. `Ok(false)` when there was none.
pub fn resume(source_dir: &Path) -> io::Result<bool> {
    let removed = std::fs::remove_file(signal_path(source_dir));
    forget_seen(source_dir);
    match removed {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn a_stated_future_deadline_pauses_until_it() {
        let deadline = evaluate(b"1060", Some(at(1000)), at(1010));
        assert_eq!(deadline, Some(at(1060)));
    }

    #[test]
    fn control_a_stated_deadline_in_the_past_is_no_pause() {
        assert_eq!(evaluate(b"1005", Some(at(1000)), at(1010)), None);
        assert_eq!(
            evaluate(b"1010", Some(at(1000)), at(1010)),
            None,
            "the deadline itself is open"
        );
    }

    #[test]
    fn an_empty_file_is_a_two_minute_lease_from_its_mtime() {
        assert_eq!(evaluate(b"", Some(at(1000)), at(1119)), Some(at(1120)));
        assert_eq!(evaluate(b"", Some(at(1000)), at(1120)), None, "the lease has run out");
        assert_eq!(evaluate(b"  \r\n", Some(at(1000)), at(1010)), Some(at(1120)));
    }

    #[test]
    fn a_content_that_is_not_a_number_is_a_lease_too_never_an_endless_pause() {
        assert_eq!(evaluate(b"paused", Some(at(1000)), at(1010)), Some(at(1120)));
        assert_eq!(evaluate(&[0xff, 0xfe], Some(at(1000)), at(1010)), Some(at(1120)));
        assert_eq!(evaluate(b"paused", Some(at(1000)), at(1121)), None);
    }

    #[test]
    fn a_deadline_far_in_the_future_is_cut_to_the_cap_from_mtime() {
        let stated = format!("{}", 1000 + 24 * 3600);
        let cap = at(1000 + MAX_PAUSE.as_secs());
        assert_eq!(evaluate(stated.as_bytes(), Some(at(1000)), at(1010)), Some(cap));
        assert_eq!(
            evaluate(stated.as_bytes(), Some(at(1000)), cap),
            None,
            "past the cap it is open"
        );
        assert_eq!(evaluate(u64::MAX.to_string().as_bytes(), Some(at(1000)), at(1010)), Some(cap));
    }

    #[test]
    fn without_an_mtime_a_lease_cannot_be_counted_and_there_is_no_pause() {
        assert_eq!(evaluate(b"", None, at(1010)), None);
        assert_eq!(evaluate(b"99999999999", None, at(1010)), None);
    }

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            Self(crate::test_temp::unique_dir(name))
        }
    }

    fn gate(dir: &Dir) -> PauseGate {
        PauseGate::with_ttl(&dir.0, Duration::ZERO)
    }

    fn write_signal(dir: &Dir, content: &str) {
        let signal = signal_path(&dir.0);
        std::fs::create_dir_all(signal.parent().unwrap()).unwrap();
        std::fs::write(signal, content).unwrap();
    }

    fn epoch_in(secs: i64) -> String {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
        (now + secs).to_string()
    }

    #[test]
    fn no_signal_file_means_open() {
        let dir = Dir::new("gate-absent");
        assert_eq!(gate(&dir).deadline(), None);
    }

    #[test]
    fn a_future_deadline_closes_the_gate_and_removing_the_file_reopens_it() {
        let dir = Dir::new("gate-future");
        let gate = gate(&dir);
        write_signal(&dir, &epoch_in(60));
        assert!(gate.deadline().is_some());
        assert!(resume(&dir.0).unwrap());
        assert_eq!(gate.deadline(), None);
        assert!(!resume(&dir.0).unwrap(), "nothing left to lift");
    }

    #[test]
    fn control_a_past_deadline_leaves_the_gate_open() {
        let dir = Dir::new("gate-past");
        write_signal(&dir, &epoch_in(-5));
        assert_eq!(gate(&dir).deadline(), None);
    }

    #[test]
    fn an_empty_signal_file_pauses_now_and_a_zero_ttl_sees_every_change() {
        let dir = Dir::new("gate-empty");
        let gate = gate(&dir);
        write_signal(&dir, "");
        assert!(gate.deadline().is_some());
        write_signal(&dir, &epoch_in(-1));
        assert_eq!(gate.deadline(), None);
    }

    #[test]
    fn the_ttl_bounds_how_often_the_file_is_read() {
        let dir = Dir::new("gate-ttl");
        let gate = PauseGate::with_ttl(&dir.0, Duration::from_secs(3600));
        assert_eq!(gate.deadline(), None);
        write_signal(&dir, &epoch_in(60));
        assert_eq!(gate.deadline(), None, "inside the ttl the earlier answer stands");
    }

    #[test]
    fn pause_writes_a_deadline_that_the_gate_honours_and_caps_it() {
        let dir = Dir::new("gate-pause");
        let gate = gate(&dir);
        let deadline = pause(&dir.0, Duration::from_secs(30)).unwrap();
        assert_eq!(gate.deadline(), Some(deadline));
        let capped = pause(&dir.0, Duration::from_secs(24 * 3600)).unwrap();
        let ahead = capped.duration_since(SystemTime::now()).unwrap();
        assert!(ahead <= MAX_PAUSE + Duration::from_secs(2), "{ahead:?}");
        assert!(ahead > MAX_PAUSE - Duration::from_secs(10), "{ahead:?}");
        let leftovers: Vec<_> = std::fs::read_dir(signal_path(&dir.0).parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, [std::ffi::OsString::from(SIGNAL_FILE)], "no staging file left");
    }

    #[test]
    fn registry_covers_a_path_by_every_root_that_contains_it_and_unregister_forgets() {
        let outer = Dir::new("gate-reg-outer");
        let inner = outer.0.join("nested");
        std::fs::create_dir_all(&inner).unwrap();
        register_gate(PauseGate::with_ttl(&outer.0, Duration::ZERO));
        let probe = inner.join("a.xml");
        assert!(!is_paused(&probe));
        write_signal(&outer, &epoch_in(60));
        assert!(is_paused(&probe), "a file below a paused root is covered");
        assert!(!is_paused(&outer.0.with_extension("sibling").join("a.xml")), "a sibling is not");
        register_gate(PauseGate::with_ttl(&inner, Duration::ZERO));
        assert!(is_paused(&probe), "a nested root with no signal does not lift the outer pause");
        resume(&outer.0).unwrap();
        assert!(!is_paused(&probe));
        pause(&inner, Duration::from_secs(60)).unwrap();
        assert!(is_paused(&probe), "a pause at the nested root alone stops it too");
        unregister(&inner);
        assert!(!is_paused(&probe), "forgotten roots stop covering");
        unregister(&outer.0);
    }

    #[test]
    fn waiting_ends_when_the_pause_is_lifted_and_when_cancelled_and_by_itself_at_the_deadline() {
        let dir = Dir::new("gate-wait");
        register_gate(PauseGate::with_ttl(&dir.0, Duration::ZERO));
        let probe = dir.0.join("a.xml");

        assert_eq!(wait_until_open(&probe, &|| false), Wait::Open, "no pause: no wait");

        write_signal(&dir, &epoch_in(3600));
        assert_eq!(wait_until_open(&probe, &|| true), Wait::Cancelled);

        let root = dir.0.clone();
        let lifter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            resume(&root).unwrap();
        });
        let started = Instant::now();
        assert_eq!(wait_until_open(&probe, &|| false), Wait::Open);
        assert!(started.elapsed() >= Duration::from_millis(100), "it did wait");
        assert!(started.elapsed() < Duration::from_secs(5));
        lifter.join().unwrap();

        // A lease runs out without anybody lifting it: 1 s ahead.
        write_signal(&dir, &epoch_in(1));
        assert_eq!(wait_until_open(&probe, &|| false), Wait::Open);
        unregister(&dir.0);
    }
}
