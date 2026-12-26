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
//!
//! # What is gated, and what deliberately is not
//!
//! One question decides it per read: does the read touch a file the writer may hold, that is a
//! file under a registered source root which a configuration dump rewrites (`Configuration.xml`,
//! object descriptors, `Ext/*.bsl`, forms, templates, `ConfigDumpInfo.xml`, `ParentConfigurations.bin`)
//! or sits in the project tree next to them (`bsl-analyzer.toml`, `.env`)? Yes: it goes through
//! this module. No (our own caches, leases and baseline store, git metadata, the platform install and
//! its help corpus, files named in a user-level configuration): it is left alone with a
//! `gate-exempt:` reason, because a gate on such a path can only add a way to hang. The registry
//! answers by path prefix, so gating a read whose path is outside every root costs nothing, but
//! the rule keeps the two groups apart on purpose.
//!
//! Verdicts, crate by crate. Gated, each with a rule test (`tests/read_gate_rule.rs`) that
//! fails on a new raw read and on an exemption without a read or a reason: `mcp-server`,
//! `bsl-metadata`, `bsl-search`, `base-db`, `project-model` (configuration header, external object
//! descriptor, `bsl-analyzer.toml` and its `extends` chain, `.env`, search baseline file),
//! `bsl-debug` (module descriptors, the source around a stop), `bsl-analyzer` (the daemon part:
//! the disk text of a closed file, the metadata rename input and its reloaded payloads),
//! `ide-host-core` (rule only: its single read is the diagnostics baseline store, ours alone).
//! `vfs-notify` is gated by construction and by its own test. Not gated, and why: `platform-help`
//! (the platform install, our cache directory and corpus files named by the operator),
//! `bsl-platform` (the install's help archives), `bsl-check-executor` (its own process; it reads
//! its profile registry, an infobase copy and its logs, none under a dump tree).
//!
//! Only code that runs in the process which registered the root can be reached: the registry is
//! process-wide, not machine-wide. Separate processes (`bsl-native-check`, the one-shot CLI
//! commands under `bsl-analyzer/src/bin`) never register a root, so for them the gate is
//! simply open. That is not a gap for `bsl-native-check` (it reads an infobase copy and its own
//! logs, never the dump tree); for the CLI it is a decision, argued where the rule skips it.
//!
//! # Reads already in flight
//!
//! A blocking `std::fs::read` cannot be cancelled, so a pause cannot stop a read that holds
//! its handle. The gate makes that window as small as it can be, and no smaller:
//!
//! * the pause is re-checked FRESH (no cached answer) right after the file is opened, and the
//!   handle is given back at once when a pause began meanwhile. A read that starts after the
//!   signal was written therefore never holds a file for longer than an `open` plus one
//!   `metadata` call, instead of for the whole read plus up to [`DEFAULT_TTL`] of stale answer;
//! * what remains is a read that had passed that fresh check BEFORE the signal appeared: it
//!   holds its file for the duration of one read. A writer that signals and starts at once can
//!   still lose that race; the signal's writer must let such reads drain. [`SETTLE`] is that wait:
//!   the `source_pause` tool holds its `pause` answer for it, and a build step that writes the
//!   file by hand sleeps it before the dump.
//!
//! Measured (debug build, Windows, 12.2026): the longest real source file on the build machine,
//! a 35.8 MB classifier template, holds its handle for 15 ms (median of 7 gated reads), 27 ms on
//! the first read in a process, 215 ms at worst; 10 MB takes 4 ms, 1 MB 0.3 ms, a typical 2 KB
//! module 0.04 ms. The fresh re-check costs about 13 microseconds a read on a gated path (20000
//! reads of 2 KB: 38.6 us gated against 25.6 us raw), so a 40 000-file load pays half a second
//! for a window that no longer includes the cached answer's age. Residual window: one read's
//! hold time, at most [`SETTLE`] (1.5 s) after the signal, a factor of seven above the worst
//! outlier seen.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Directory of the signal file inside the source directory.
pub const SIGNAL_DIR: &str = ".bsl-analyzer";
/// Name of the signal file.
pub const SIGNAL_FILE: &str = "watch-paused";
/// What an empty (or unreadable-as-a-number) signal file means: a lease from its mtime.
pub const EMPTY_FILE_LEASE: Duration = Duration::from_secs(120);
/// The longest a pause lasts past the signal file's mtime, whatever deadline it states.
/// Includes the margin a tool adds for its settle wait around a requested 30-minute pause.
pub const MAX_PAUSE: Duration = Duration::from_secs(30 * 60 + 3);
/// How long a gate trusts what it read before it looks at the file again.
pub const DEFAULT_TTL: Duration = Duration::from_millis(50);
/// Longest single sleep of [`wait_until_open`]: the bound on how late a resume is noticed.
const WAIT_SLICE: Duration = Duration::from_millis(100);
/// How long the writer of a pause lets reads that began before the signal finish before it
/// touches the sources. Every read that passed its fresh check earlier holds its file for one
/// read; the longest real source file measured (a 35.8 MB classifier template) took 15 ms
/// (median) and 215 ms at worst, so this is a factor of seven above the worst outlier.
pub const SETTLE: Duration = Duration::from_millis(1500);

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
    // A timestamp ahead of this clock (restored archive mtime, skewed writer) cannot anchor
    // a lease: counting from it would keep the pause alive far past its bounded life.
    if mtime > now {
        return None;
    }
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
    resolved_root: RwLock<Option<PathBuf>>,
    signal: PathBuf,
    ttl: Duration,
    seen: Mutex<Option<(Instant, Option<SystemTime>)>>,
    waiters: Mutex<HashMap<std::thread::ThreadId, usize>>,
}

impl PauseGate {
    pub fn new(root: &Path) -> Self {
        Self::with_ttl(root, DEFAULT_TTL)
    }

    /// `ttl` of zero re-reads the file on every question.
    pub fn with_ttl(root: &Path, ttl: Duration) -> Self {
        // Readers that canonicalize their path before reading it must meet the same gate as
        // readers that keep the declared spelling (a symlinked or junctioned source root).
        let resolved_root = std::fs::canonicalize(root).ok().filter(|resolved| resolved != root);
        Self {
            root: root.to_path_buf(),
            resolved_root: RwLock::new(resolved_root),
            signal: signal_path(root),
            ttl,
            seen: Mutex::new(None),
            waiters: Mutex::new(HashMap::new()),
        }
    }

    fn resolved(&self) -> Option<PathBuf> {
        self.resolved_root.read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    fn refresh_resolved(&self) {
        let resolved =
            std::fs::canonicalize(&self.root).ok().filter(|resolved| resolved != &self.root);
        *self.resolved_root.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = resolved;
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

    /// The end of the pause in force now, read from the signal file on this very call and never
    /// from the cached answer. One `metadata` call when there is no signal.
    pub fn deadline_fresh(&self) -> Option<SystemTime> {
        self.forget();
        self.deadline()
    }

    /// Forget what was seen, so the next question reads the file. For the process that has just
    /// written or removed the signal itself and cannot wait out the ttl.
    fn forget(&self) {
        *self.seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    fn begin_wait(&self) {
        let mut waiters = self.waiters.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *waiters.entry(std::thread::current().id()).or_insert(0) += 1;
    }

    fn end_wait(&self) {
        let mut waiters = self.waiters.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let thread = std::thread::current().id();
        if let Some(count) = waiters.get_mut(&thread) {
            if *count <= 1 {
                waiters.remove(&thread);
            } else {
                *count -= 1;
            }
        }
    }

    fn is_awaited_by(&self, thread: std::thread::ThreadId) -> bool {
        self.waiters.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).contains_key(&thread)
    }

    fn read_deadline(&self, now: SystemTime) -> Option<SystemTime> {
        use std::io::Read as _;
        // The signal file lives outside anything a reader is gated on, so reading it here is
        // not itself a read the gate has to cover. Both the mtime and the content come from one
        // open handle: a remove landing between two path lookups would otherwise read as an
        // empty file and extend the lease for another EMPTY_FILE_LEASE past the resume.
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK);
        }
        let file = options.open(&self.signal).ok()?;
        let metadata = file.metadata().ok()?;
        // A FIFO or device planted at the signal path is not a pause signal and must not
        // block the first deadline check forever.
        if !metadata.is_file() {
            return None;
        }
        let mtime = metadata.modified().ok();
        let mut content = Vec::new();
        if metadata.len() > 64 {
            // Truncating a long signal could turn a non-number into a valid number (for
            // example, "0" followed by spaces and junk); classify the whole file as
            // non-numeric instead so the lease rule applies.
            content.extend_from_slice(b"not-a-number");
        } else {
            file.take(64).read_to_end(&mut content).ok()?;
        }
        evaluate(&content, mtime, now)
    }
}

static GATES: RwLock<Vec<Arc<PauseGate>>> = RwLock::new(Vec::new());
/// Lets a process that never registered a gate skip the lock on every question.
static GATE_COUNT: AtomicUsize = AtomicUsize::new(0);
/// Roots explicitly registered through [`register`] / [`register_gate`].
static EXPLICIT_ROOTS: LazyLock<RwLock<HashSet<PathBuf>>> =
    LazyLock::new(|| RwLock::new(HashSet::new()));
/// Owners that registered a root without taking over its lifetime, e.g. a watcher whose
/// configuration can later stop covering it.
static OWNED_ROOTS: LazyLock<RwLock<HashMap<(String, PathBuf), usize>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));
type ThreadCancelHook = std::rc::Rc<dyn Fn() -> bool>;

thread_local! {
    static THREAD_CANCEL: std::cell::RefCell<Vec<(u64, ThreadCancelHook)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static ACTIVE_CANCEL_IDS: std::cell::RefCell<Vec<u64>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static NEXT_THREAD_CANCEL_ID: std::cell::Cell<u64> = const { std::cell::Cell::new(1) };
}

pub struct ThreadCancelGuard {
    id: u64,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Drop for ThreadCancelGuard {
    fn drop(&mut self) {
        let id = self.id;
        // Drop the removed closure outside the TLS borrow so captured values (including
        // nested ThreadCancelGuards) can safely touch THREAD_CANCEL in their own Drop.
        let removed = THREAD_CANCEL.with(|slot| {
            let mut slots = slot.borrow_mut();
            slots
                .iter()
                .position(|(entry_id, _)| *entry_id == id)
                .map(|index| slots.remove(index).1)
        });
        drop(removed);
    }
}

/// Install a cancellation predicate consulted by blocking pause waits on this thread.
/// Nested guards compose with logical OR so an inner Salsa cancellation hook never masks
/// an outer worker or request cancellation hook; each guard removes its own registration on drop.
pub fn with_thread_cancel(hook: impl Fn() -> bool + 'static) -> ThreadCancelGuard {
    let id = NEXT_THREAD_CANCEL_ID.with(|next| {
        let id = next.get();
        next.set(id.wrapping_add(1));
        id
    });
    THREAD_CANCEL.with(|slot| slot.borrow_mut().push((id, std::rc::Rc::new(hook))));
    ThreadCancelGuard { id, _not_send: std::marker::PhantomData }
}

fn cancel_requested() -> bool {
    struct ActiveGuard(u64);
    impl Drop for ActiveGuard {
        fn drop(&mut self) {
            let id = self.0;
            ACTIVE_CANCEL_IDS.with(|active| {
                let mut active = active.borrow_mut();
                if let Some(index) = active.iter().rposition(|entry| *entry == id) {
                    active.remove(index);
                }
            });
        }
    }

    let hooks: Vec<(u64, ThreadCancelHook)> = THREAD_CANCEL.with(|slot| {
        // Snapshot handles under a short shared borrow so hooks can unwind or drop
        // guards reentrantly without losing outer registrations or reviving removed ones.
        slot.borrow().iter().map(|(id, hook)| (*id, std::rc::Rc::clone(hook))).collect()
    });
    for (id, hook) in hooks {
        let already_active = ACTIVE_CANCEL_IDS.with(|active| {
            let mut active = active.borrow_mut();
            if active.contains(&id) {
                true
            } else {
                active.push(id);
                false
            }
        });
        if already_active {
            continue;
        }
        let _active = ActiveGuard(id);
        if hook() {
            return true;
        }
    }
    false
}
thread_local! {
    static THREAD_PATH_ALIASES: std::cell::RefCell<Vec<(std::path::PathBuf, std::path::PathBuf)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Make gate checks for reads under `canonical` also consult gates covering the
/// `walked` spelling. Used on a loader's own threads so a symlinked configured root
/// keeps its pause semantics without traversing the link to read files.
pub fn set_thread_path_alias(canonical: std::path::PathBuf, walked: std::path::PathBuf) {
    if canonical == walked {
        return;
    }
    THREAD_PATH_ALIASES.with(|aliases| aliases.borrow_mut().push((canonical, walked)));
}

pub struct PathAliasGuard {
    previous_len: usize,
}

impl Drop for PathAliasGuard {
    fn drop(&mut self) {
        THREAD_PATH_ALIASES.with(|aliases| aliases.borrow_mut().truncate(self.previous_len));
    }
}

/// Install walked aliases for the duration of a scoped operation on this thread.
pub fn with_thread_path_aliases(
    aliases: impl IntoIterator<Item = (std::path::PathBuf, std::path::PathBuf)>,
) -> PathAliasGuard {
    THREAD_PATH_ALIASES.with(|slot| {
        let mut slot = slot.borrow_mut();
        let previous_len = slot.len();
        for (canonical, walked) in aliases {
            if canonical != walked {
                slot.push((canonical, walked));
            }
        }
        PathAliasGuard { previous_len }
    })
}

thread_local! {
    static REFUSE_PAUSE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static PAUSE_REFUSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub struct RefusePauseGuard {
    previous: bool,
}

impl Drop for RefusePauseGuard {
    fn drop(&mut self) {
        REFUSE_PAUSE.with(|flag| flag.set(self.previous));
    }
}

/// On this thread, turn a blocking pause wait into `Interrupted` and remember that a
/// pause was refused, so a synchronous LSP path can check [`take_pause_refusal`] and
/// defer instead of waiting out the lease.
pub fn refuse_pause_on_this_thread() -> RefusePauseGuard {
    let previous = REFUSE_PAUSE.with(|flag| flag.replace(true));
    PAUSE_REFUSED.with(|flag| flag.set(false));
    RefusePauseGuard { previous }
}

pub fn take_pause_refusal() -> bool {
    PAUSE_REFUSED.with(|flag| flag.replace(false))
}

pub fn pause_refused_on_this_thread() -> bool {
    PAUSE_REFUSED.with(std::cell::Cell::get)
}

fn refuse_pause_requested(path: &Path) -> bool {
    if !REFUSE_PAUSE.with(std::cell::Cell::get) {
        return false;
    }
    if is_paused(path) {
        PAUSE_REFUSED.with(|flag| flag.set(true));
        true
    } else {
        false
    }
}

pub fn note_pause_refusal() {
    if REFUSE_PAUSE.with(std::cell::Cell::get) {
        PAUSE_REFUSED.with(|flag| flag.set(true));
    }
}

pub fn pause_refusal_mode_active() -> bool {
    REFUSE_PAUSE.with(std::cell::Cell::get)
}

/// Distinguishes concurrent staging files written by one process.
static STAGING_SEQ: AtomicU64 = AtomicU64::new(0);

/// Cover `root` (a source directory) with a gate. Registering a root twice returns the first
/// gate.
pub fn register(root: &Path) -> Arc<PauseGate> {
    EXPLICIT_ROOTS
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(root.to_path_buf());
    register_gate(PauseGate::new(root))
}

/// Register `root` on behalf of `owner`; another owner may release it without dropping
/// a gate that was explicitly registered or is still owned elsewhere.
pub fn register_owned(owner: &str, root: &Path) -> Arc<PauseGate> {
    *OWNED_ROOTS
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .entry((owner.to_owned(), root.to_path_buf()))
        .or_insert(0) += 1;
    ensure_gate(PauseGate::new(root))
}

/// Install a gate without marking its root as explicitly registered.
fn ensure_gate(gate: PauseGate) -> Arc<PauseGate> {
    let mut gates = GATES.write().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(existing) = gates.iter().find(|existing| existing.root == gate.root) {
        // A symlink root may have been retargeted since the first registration.
        existing.refresh_resolved();
        return Arc::clone(existing);
    }
    let gate = Arc::new(gate);
    gates.push(Arc::clone(&gate));
    GATE_COUNT.store(gates.len(), Ordering::Release);
    gate
}

/// Release one owner's hold on `root`, removing the gate only when no explicit
/// registration and no other owner remains.
pub fn release_owned(owner: &str, root: &Path) {
    let mut owned = OWNED_ROOTS.write().unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = (owner.to_owned(), root.to_path_buf());
    if let Some(count) = owned.get_mut(&key) {
        if *count > 1 {
            *count -= 1;
        } else {
            owned.remove(&key);
        }
    }
    let still_owned = owned.keys().any(|(_, owned_root)| owned_root == root);
    let explicit =
        EXPLICIT_ROOTS.read().unwrap_or_else(|poisoned| poisoned.into_inner()).contains(root);
    if still_owned || explicit {
        return;
    }
    let mut gates = GATES.write().unwrap_or_else(|poisoned| poisoned.into_inner());
    gates.retain(|gate| gate.root != root);
    GATE_COUNT.store(gates.len(), Ordering::Release);
}

/// [`register`] with a gate the caller built, for a custom `ttl`.
pub fn register_gate(gate: PauseGate) -> Arc<PauseGate> {
    EXPLICIT_ROOTS
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(gate.root.clone());
    ensure_gate(gate)
}

/// Stop covering `root`.
pub fn unregister(root: &Path) {
    EXPLICIT_ROOTS.write().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(root);
    OWNED_ROOTS
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .retain(|(_, owned_root), _| owned_root != root);
    let mut gates = GATES.write().unwrap_or_else(|poisoned| poisoned.into_inner());
    gates.retain(|gate| gate.root != root);
    GATE_COUNT.store(gates.len(), Ordering::Release);
}

/// Every gate whose root contains `path`. A path is covered by all of them: a pause signalled
/// at the workspace root and one signalled at a nested source root both stop the same read.
pub fn gates_for(path: &Path) -> Vec<Arc<PauseGate>> {
    let mut matched = gates_for_inner(path);
    if GATE_COUNT.load(Ordering::Acquire) == 0 {
        return matched;
    }
    let aliases = THREAD_PATH_ALIASES.with(|aliases| aliases.borrow().clone());
    for (canonical, walked) in aliases {
        let Ok(relative) = path.strip_prefix(&canonical) else { continue };
        let mapped =
            if relative.as_os_str().is_empty() { walked.clone() } else { walked.join(relative) };
        for gate in gates_for_inner(&mapped) {
            if !matched.iter().any(|existing| Arc::ptr_eq(existing, &gate)) {
                matched.push(gate);
            }
        }
    }
    matched
}

fn gates_for_inner(path: &Path) -> Vec<Arc<PauseGate>> {
    if GATE_COUNT.load(Ordering::Acquire) == 0 {
        return Vec::new();
    }
    let gates: Vec<Arc<PauseGate>> = {
        let guard = GATES.read().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.clone()
    };
    let matches = |gate: &PauseGate| {
        path_starts_with(path, &gate.root)
            || gate.resolved().is_some_and(|root| path_starts_with(path, &root))
    };
    let mut matched: Vec<Arc<PauseGate>> =
        gates.iter().filter(|gate| matches(gate)).cloned().collect();
    let canonical = std::fs::canonicalize(path).ok();
    let link_target = canonical.as_deref().is_some_and(|canonical| canonical != path);
    // Resolve roots again while a pause is active, when the path is outside every
    // registered root, or when resolving a link: a wrapped root may have been retargeted
    // since registration.
    if matched.is_empty() || link_target || gates.iter().any(|gate| gate.deadline().is_some()) {
        for gate in &gates {
            gate.refresh_resolved();
        }
        matched = gates.iter().filter(|gate| matches(gate)).cloned().collect();
    }
    // A path under one open root may be a link into another paused root; always include
    // the physical spelling's gates, even when the lexical match already found a gate.
    let Some(canonical) = canonical.filter(|canonical| canonical != path) else {
        return matched;
    };
    let mut added_physical = false;
    for gate in &gates {
        let covers = path_starts_with(&canonical, &gate.root)
            || gate.resolved().is_some_and(|root| path_starts_with(&canonical, &root));
        if covers && !matched.iter().any(|existing| Arc::ptr_eq(existing, gate)) {
            matched.push(Arc::clone(gate));
            added_physical = true;
        }
    }
    if added_physical {
        // The cached deadline may have said "open" before the signal was written by hand;
        // the fresh identity must not inherit that stale negative answer.
        for gate in &matched {
            let _ = gate.deadline_fresh();
        }
    }
    matched
}

fn path_starts_with(path: &Path, root: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::Component;
        let mut path_components = path.components();
        for root_component in root.components() {
            let Some(path_component) = path_components.next() else { return false };
            let equal = match (path_component, root_component) {
                (Component::Prefix(a), Component::Prefix(b)) => {
                    fn normal(prefix: &std::ffi::OsStr) -> String {
                        let text = prefix.to_string_lossy().to_lowercase();
                        if let Some(rest) = text.strip_prefix(r#"\\?\unc\"#) {
                            format!(r#"\\{rest}"#)
                        } else if let Some(rest) = text.strip_prefix(r#"\\?\"#) {
                            rest.to_owned()
                        } else {
                            text
                        }
                    }
                    normal(a.as_os_str()) == normal(b.as_os_str())
                }
                (Component::Normal(a), Component::Normal(b)) => {
                    a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
                }
                (Component::RootDir, Component::RootDir)
                | (Component::CurDir, Component::CurDir)
                | (Component::ParentDir, Component::ParentDir) => true,
                _ => false,
            };
            if !equal {
                return false;
            }
        }
        true
    }
    #[cfg(not(windows))]
    {
        path.starts_with(root)
    }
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

/// Like [`is_paused`], but reads each covering signal file now instead of trusting its TTL.
pub fn is_paused_fresh(path: &Path) -> bool {
    gates_for(path).iter().any(|gate| gate.deadline_fresh().is_some())
}

/// Whether any registered source gate currently has a pause in force. Used by
/// progress watchdogs that cannot attribute a stall to a specific source root.
pub fn any_paused() -> bool {
    if GATE_COUNT.load(Ordering::Acquire) == 0 {
        return false;
    }
    let gates = GATES.read().unwrap_or_else(|poisoned| poisoned.into_inner());
    gates.iter().any(|gate| gate.deadline().is_some())
}

/// How a [`wait_until_open`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wait {
    /// The path may be read now (it was never paused, or the pause ended).
    Open,
    /// `cancelled` said stop first.
    Cancelled,
}

/// Counts the current thread as waiting on the gates holding a pause right now, and forgets a
/// gate once its pause is lifted or no longer covers the operation.
struct PauseWaitGuard(Vec<Arc<PauseGate>>);

impl PauseWaitGuard {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn sync(&mut self, gates: &[Arc<PauseGate>]) {
        let active: Vec<Arc<PauseGate>> =
            gates.iter().filter(|gate| gate.deadline().is_some()).cloned().collect();
        let held = std::mem::take(&mut self.0);
        for gate in held {
            if active.iter().any(|current| Arc::ptr_eq(&gate, current)) {
                self.0.push(gate);
            } else {
                gate.end_wait();
            }
        }
        for gate in active {
            if !self.0.iter().any(|held| Arc::ptr_eq(held, &gate)) {
                gate.begin_wait();
                self.0.push(gate);
            }
        }
    }
}

impl Drop for PauseWaitGuard {
    fn drop(&mut self) {
        for gate in &self.0 {
            gate.end_wait();
        }
    }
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
    let mut waiting = PauseWaitGuard::new();
    loop {
        if cancelled() || cancel_requested() {
            return Wait::Cancelled;
        }
        let Some(deadline) = latest_deadline(&gates) else { return Wait::Open };
        waiting.sync(&gates);
        let remaining = deadline.duration_since(SystemTime::now()).unwrap_or_default();
        std::thread::sleep(remaining.min(WAIT_SLICE));
    }
}

/// Whether a gate covers `root` or is itself covered by `root`: a pause below the root
/// also stalls an operation that walks the whole tree, like a workdir diff.
fn gate_covers_tree(gate: &PauseGate, root: &Path) -> bool {
    let covers = |candidate_root: &Path, candidate: &Path| {
        path_starts_with(candidate, candidate_root) || path_starts_with(candidate_root, candidate)
    };
    covers(&gate.root, root) || gate.resolved().is_some_and(|resolved| covers(&resolved, root))
}

/// Whether any gate covering `root` or a nested root under it has a pause in force now.
pub fn is_paused_tree(root: &Path) -> bool {
    if GATE_COUNT.load(Ordering::Acquire) == 0 {
        return false;
    }
    let gates = GATES.read().unwrap_or_else(|poisoned| poisoned.into_inner());
    for gate in gates.iter() {
        gate.refresh_resolved();
    }
    gates.iter().filter(|gate| gate_covers_tree(gate, root)).any(|gate| gate.deadline().is_some())
}

/// Block until no pause covering `root` or any nested registered root is in force.
/// For multi-file operations (a workdir diff) whose reads are not individually gated.
pub fn wait_until_open_tree(root: &Path, cancelled: &dyn Fn() -> bool) -> Wait {
    let mut waiting = PauseWaitGuard::new();
    loop {
        if cancelled() || cancel_requested() {
            return Wait::Cancelled;
        }
        let gates: Vec<Arc<PauseGate>> = {
            if GATE_COUNT.load(Ordering::Acquire) == 0 {
                return Wait::Open;
            }
            let gates = GATES.read().unwrap_or_else(|poisoned| poisoned.into_inner());
            gates.iter().filter(|gate| gate_covers_tree(gate, root)).cloned().collect()
        };
        let Some(deadline) = latest_deadline(&gates) else {
            return Wait::Open;
        };
        waiting.sync(&gates);
        let remaining = deadline.duration_since(SystemTime::now()).unwrap_or_default();
        std::thread::sleep(remaining.min(WAIT_SLICE));
    }
}

fn forget_seen(source_dir: &Path) {
    let source_resolved = std::fs::canonicalize(source_dir).ok();
    let gates = GATES.read().unwrap_or_else(|poisoned| poisoned.into_inner());
    for gate in gates.iter().filter(|gate| {
        let resolved = gate.resolved();
        gate.root == source_dir
            || resolved.as_deref() == Some(source_dir)
            || source_resolved
                .as_deref()
                .is_some_and(|source| gate.root == source || resolved.as_deref() == Some(source))
    }) {
        gate.forget();
    }
}

/// Open `path` for reading unless a pause is in force for it, checked fresh AFTER the open.
///
/// `Ok(None)` means a pause began (or was in force) and the handle has already been given back,
/// so nothing is held. The cached answer of [`wait_until_open`] can be [`DEFAULT_TTL`] old; this
/// check closes that gap, which is what keeps a read that starts after the signal from ever
/// holding the file against the writer.
pub fn open_unless_paused(path: impl AsRef<Path>) -> io::Result<Option<std::fs::File>> {
    let path = path.as_ref();
    open_watched(path, &[path])
}

/// Gates covering any spelling in `watched`; one gate listed twice is kept once.
fn gates_for_paths(watched: &[&Path]) -> Vec<Arc<PauseGate>> {
    if let [only] = watched {
        return gates_for(only);
    }
    let mut out: Vec<Arc<PauseGate>> = Vec::new();
    for path in watched {
        for gate in gates_for(path) {
            if !out.iter().any(|existing| Arc::ptr_eq(existing, &gate)) {
                out.push(gate);
            }
        }
    }
    out
}

/// Open a file through a custom authority unless a pause is in force for any path in `watched`,
/// checked fresh AFTER the open.
///
/// `Ok(None)` means a pause began (or was in force) and the handle has already been given back,
/// so nothing is held.
pub fn open_with_unless_paused(
    watched: &[&Path],
    open: impl FnOnce() -> io::Result<std::fs::File>,
) -> io::Result<Option<std::fs::File>> {
    let gates = gates_for_paths(watched);
    // An already-known pause is refused without opening the file at all: the open handle itself
    // is what collides with the writer's exclusive open, not only the bytes read from it.
    if gates.iter().any(|gate| gate.deadline().is_some()) {
        return Ok(None);
    }
    let opened = open();
    let paused = gates.iter().any(|gate| gate.deadline_fresh().is_some());
    match (opened, paused) {
        // A missing path stays missing even if a pause appeared meanwhile: turning NotFound
        // into "pause" would make callers wait on a file that does not exist.
        (Err(error), _) if error.kind() == std::io::ErrorKind::NotFound => Err(error),
        // A refused open during a pause is the writer's exclusive handle (a sharing violation),
        // not a missing file: the caller waits and tries again. An open one is dropped here.
        (_, true) => Ok(None),
        (Ok(file), false) => Ok(Some(file)),
        (Err(error), false) => Err(error),
    }
}

fn open_watched(primary: &Path, watched: &[&Path]) -> io::Result<Option<std::fs::File>> {
    open_with_unless_paused(watched, || std::fs::File::open(primary))
}

fn read_file(mut file: std::fs::File) -> io::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    if let Ok(metadata) = file.metadata() {
        bytes.reserve(usize::try_from(metadata.len()).unwrap_or(0));
    }
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Whole content of `path`, waiting for pauses covering either `path` or the walked spelling
/// it was reached through (a symlink inside a covered root whose canonical target lies
/// outside that root). For a background reader that can wait.
pub fn read_aliased(path: impl AsRef<Path>, walked: impl AsRef<Path>) -> io::Result<Vec<u8>> {
    let path = path.as_ref();
    let walked = walked.as_ref();
    loop {
        if refuse_pause_requested(path) || refuse_pause_requested(walked) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "source pause deferred"));
        }
        if wait_until_open(path, &|| false) == Wait::Cancelled
            || wait_until_open(walked, &|| false) == Wait::Cancelled
            || cancel_requested()
        {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "source read cancelled"));
        }
        match open_watched(path, &[path, walked]) {
            Ok(Some(file)) => return read_file(file),
            Ok(None) if REFUSE_PAUSE.with(std::cell::Cell::get) => {
                note_pause_refusal();
                return Err(io::Error::new(io::ErrorKind::Interrupted, "source pause deferred"));
            }
            Ok(None) => {}
            Err(error) => return Err(error),
        }
    }
}

/// Whole content of `path`, or `None` when a pause is in force for it (nothing is held then).
/// For a reader that defers instead of waiting.
pub fn read_unless_paused(path: impl AsRef<Path>) -> io::Result<Option<Vec<u8>>> {
    let Some(file) = open_unless_paused(path)? else { return Ok(None) };
    read_file(file).map(Some)
}

/// Whole content of `canonical`, or `None` when a pause covers `canonical` or its walked
/// spelling (nothing is held then).
pub fn read_unless_paused_aliased(
    canonical: impl AsRef<Path>,
    walked: impl AsRef<Path>,
) -> io::Result<Option<Vec<u8>>> {
    let path = canonical.as_ref();
    let walked = walked.as_ref();
    let Some(file) = open_watched(path, &[path, walked])? else { return Ok(None) };
    read_file(file).map(Some)
}

/// UTF-8 content of `canonical`, or `None` when a pause covers `canonical` or its walked
/// spelling (nothing is held then).
pub fn read_to_string_unless_paused_aliased(
    canonical: impl AsRef<Path>,
    walked: impl AsRef<Path>,
) -> io::Result<Option<String>> {
    use std::io::Read as _;
    let path = canonical.as_ref();
    let walked = walked.as_ref();
    let Some(mut file) = open_watched(path, &[path, walked])? else { return Ok(None) };
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(Some(text))
}

/// `std::fs::File::open` that waits for the pause covering `path` to end first and re-checks
/// after the open (see [`open_unless_paused`]). For a reader that cannot defer; bounded like
/// [`wait_until_open`].
fn open_settled(path: &Path) -> io::Result<std::fs::File> {
    loop {
        if refuse_pause_requested(path) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "source pause deferred"));
        }
        if wait_until_open(path, &|| false) == Wait::Cancelled || cancel_requested() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "source read cancelled"));
        }
        match open_unless_paused(path) {
            Ok(Some(file)) => return Ok(file),
            Ok(None) if REFUSE_PAUSE.with(std::cell::Cell::get) => {
                note_pause_refusal();
                return Err(io::Error::new(io::ErrorKind::Interrupted, "source pause deferred"));
            }
            Ok(None) => continue,
            Err(error) => return Err(error),
        }
    }
}

/// `std::fs::read` that waits for the pause covering `path` to end first. For a reader that
/// cannot defer; bounded like [`wait_until_open`]. Reading a source file in a crate that
/// carries the guard test ([`unmarked_raw_reads`]) goes through here or through `vfs-notify`.
pub fn read(path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut file = open_settled(path.as_ref())?;
    let mut bytes = Vec::new();
    if let Ok(metadata) = file.metadata() {
        bytes.reserve(usize::try_from(metadata.len()).unwrap_or(0));
    }
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// UTF-8 text of `canonical`, waiting for pauses covering `canonical` or `walked`, and
/// ending with `Ok(None)` as soon as `cancelled` fires.
pub fn read_to_string_aliased_until(
    canonical: &Path,
    walked: &Path,
    cancelled: &dyn Fn() -> bool,
) -> io::Result<Option<String>> {
    use std::io::Read as _;
    loop {
        if cancelled() {
            return Ok(None);
        }
        if wait_until_open(canonical, cancelled) == Wait::Cancelled {
            return Ok(None);
        }
        if walked != canonical && wait_until_open(walked, cancelled) == Wait::Cancelled {
            return Ok(None);
        }
        match open_watched(canonical, &[canonical, walked]) {
            Ok(Some(mut file)) => {
                if cancelled() {
                    return Ok(None);
                }
                let mut text = String::new();
                file.read_to_string(&mut text)?;
                return Ok(Some(text));
            }
            Ok(None) => continue,
            Err(error) => return Err(error),
        }
    }
}

/// Open a file through a custom authority, waiting for pauses covering any path in `watched`,
/// and ending with `Ok(None)` as soon as `cancelled` or a thread cancel hook fires.
pub fn open_with_until(
    watched: &[&Path],
    cancelled: &dyn Fn() -> bool,
    mut open: impl FnMut() -> io::Result<std::fs::File>,
) -> io::Result<Option<std::fs::File>> {
    loop {
        if cancelled() || cancel_requested() {
            return Ok(None);
        }
        for path in watched {
            if wait_until_open(path, cancelled) == Wait::Cancelled {
                return Ok(None);
            }
        }
        match open_with_unless_paused(watched, &mut open) {
            Ok(Some(file)) => {
                if cancelled() || cancel_requested() {
                    return Ok(None);
                }
                return Ok(Some(file));
            }
            Ok(None) => continue,
            Err(error) => return Err(error),
        }
    }
}

/// Open a file through a custom authority, waiting for pauses covering any path in `watched`.
pub fn open_with_settled(
    watched: &[&Path],
    mut open: impl FnMut() -> io::Result<std::fs::File>,
) -> io::Result<std::fs::File> {
    loop {
        if watched.iter().any(|path| refuse_pause_requested(path)) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "source pause deferred"));
        }
        for path in watched {
            if wait_until_open(path, &|| false) == Wait::Cancelled {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "source read cancelled"));
            }
        }
        if cancel_requested() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "source read cancelled"));
        }
        match open_with_unless_paused(watched, &mut open) {
            Ok(Some(file)) => return Ok(file),
            Ok(None) if REFUSE_PAUSE.with(std::cell::Cell::get) => {
                note_pause_refusal();
                return Err(io::Error::new(io::ErrorKind::Interrupted, "source pause deferred"));
            }
            Ok(None) => continue,
            Err(error) => return Err(error),
        }
    }
}

/// [`open_settled`] for a canonical path with a walked spelling checked too.
pub fn open_aliased_settled(canonical: &Path, walked: &Path) -> io::Result<std::fs::File> {
    open_with_settled(&[canonical, walked], || std::fs::File::open(canonical))
}

/// `std::fs::read_to_string` behind the pause gate; see [`read`].
pub fn read_to_string(path: impl AsRef<Path>) -> io::Result<String> {
    use std::io::Read as _;
    let mut file = open_settled(path.as_ref())?;
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(text)
}

/// `std::fs::File::open` behind the pause gate; see [`read`].
pub fn open(path: impl AsRef<Path>) -> io::Result<std::fs::File> {
    open_settled(path.as_ref())
}

/// Marker that exempts a raw read from [`unmarked_raw_reads`]: put it, with the reason, on the
/// line of the read or on one of the four lines above it.
pub const EXEMPT_MARKER: &str = "gate-exempt:";

/// The raw content reads (`fs::read(`, `fs::read_to_string(`, `File::open(`) in the production
/// code under `src_dir` that neither go through this module nor carry [`EXEMPT_MARKER`].
///
/// This is the rule that makes the gate checkable: a crate that reads configuration sources
/// calls it from a test, and a new raw read fails that test instead of leaking silently.
/// Production code is everything outside `#[cfg(test)] mod … {` blocks (at any nesting), files
/// and directories named for tests, and modules declared `#[cfg(test)] mod name;`; `skip_dirs`
/// names directories (relative to `src_dir`) whose reads are not source reads at all, each of
/// which the caller has to defend.
pub fn unmarked_raw_reads(src_dir: &Path, skip_dirs: &[&str]) -> Vec<String> {
    scan_tree(src_dir, skip_dirs).0
}

/// The exemptions under `src_dir` that do not hold up: a [`EXEMPT_MARKER`] with no reason (fewer
/// than [`MIN_REASON_WORDS`] words) or one that covers no raw read. A marker covers exactly ONE
/// read, the first raw read on its line or within four lines below it, so a reason written for
/// one read cannot silently shelter its neighbour; a marker left behind when the read under it
/// was gated or removed is reported rather than kept as a standing excuse.
pub fn exemption_defects(src_dir: &Path, skip_dirs: &[&str]) -> Vec<String> {
    scan_tree(src_dir, skip_dirs).1
}

/// Fewest words a `gate-exempt:` reason may have.
pub const MIN_REASON_WORDS: usize = 3;

#[derive(Default, Clone)]
struct GlobalImports {
    fs_aliases: HashSet<String>,
    read_aliases: HashSet<String>,
    file_aliases: HashSet<String>,
    module_fs: HashMap<String, HashSet<String>>,
    module_read: HashMap<String, HashSet<String>>,
    module_file: HashMap<String, HashSet<String>>,
}

fn module_name_of(src_dir: &Path, path: &Path) -> Vec<String> {
    let Ok(relative) = path.strip_prefix(src_dir) else { return Vec::new() };
    let components: Vec<String> =
        relative.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    let Some(file) = components.last() else { return Vec::new() };
    let stem = file.strip_suffix(".rs").unwrap_or(file);
    let mut modules: Vec<String> = components[..components.len() - 1].to_vec();
    if !matches!(stem, "lib" | "main" | "mod") {
        modules.push(stem.to_owned());
    }
    let mut keys = Vec::new();
    if !modules.is_empty() {
        keys.push(modules.join("::"));
        if let Some(last) = modules.last() {
            keys.push(last.clone());
        }
    }
    keys
}

fn collect_production_files(
    root: &Path,
    dir: &Path,
    skip_dirs: &[&str],
    test_only: &HashSet<PathBuf>,
    out: &mut Vec<PathBuf>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let relative =
            path.strip_prefix(root).unwrap_or(&path).to_string_lossy().replace('\\', "/");
        if path.is_dir() {
            if skip_dirs.contains(&relative.as_str()) {
                continue;
            }
            collect_production_files(root, &path, skip_dirs, test_only, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") && !test_only.contains(&path) {
            out.push(path);
        }
    }
}

fn file_tokens(text: &str) -> (String, Vec<usize>) {
    let text = text.replace("\r\n", "\n");
    let lines: Vec<&str> = text.lines().collect();
    let mut line_offsets = Vec::with_capacity(lines.len());
    let mut offset = 0usize;
    for line in &lines {
        line_offsets.push(offset);
        offset += line.len() + 1;
    }
    let masked = mask_source(&text, &line_offsets, lines.len()).masked;
    (masked, line_offsets)
}

fn inline_module_blocks_from(tokens: &[Token<'_>]) -> Vec<(String, usize, usize)> {
    let mut blocks = Vec::new();
    let mut index = 0usize;
    while index + 2 < tokens.len() {
        if tokens[index].text == "mod"
            && tokens[index + 1].text.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_')
            && tokens[index + 2].text == "{"
        {
            let name = tokens[index + 1].text.to_owned();
            let mut depth = 1usize;
            let mut end = index + 3;
            while end < tokens.len() && depth > 0 {
                match tokens[end].text {
                    "{" => depth += 1,
                    "}" => depth -= 1,
                    _ => {}
                }
                end += 1;
            }
            if depth == 0 {
                let end = end - 1;
                blocks.push((name, index + 3, end));
            }
        }
        index += 1;
    }
    blocks
}

fn collect_type_aliases(
    tokens: &[Token<'_>],
    file_aliases: &mut HashSet<String>,
    global: &GlobalImports,
) {
    let mut index = 0usize;
    while index + 2 < tokens.len() {
        if tokens[index].text != "type" {
            index += 1;
            continue;
        }
        let Some(name) = tokens
            .get(index + 1)
            .map(|token| token.text)
            .filter(|name| name.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_'))
        else {
            index += 1;
            continue;
        };
        let mut cursor = index + 2;
        while cursor < tokens.len() && tokens[cursor].text != "=" && tokens[cursor].text != ";" {
            cursor += 1;
        }
        if tokens.get(cursor).is_none_or(|token| token.text != "=") {
            index += 1;
            continue;
        }
        cursor += 1;
        let mut last_field = None;
        while cursor < tokens.len() && tokens[cursor].text != ";" {
            let text = tokens[cursor].text;
            if text.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_') {
                last_field = Some(text);
            }
            cursor += 1;
        }
        if let Some(field) = last_field {
            if field == "File"
                || file_aliases.contains(field)
                || global.file_aliases.contains(field)
            {
                file_aliases.insert(name.to_owned());
            }
        }
        index = cursor.saturating_add(1);
    }
}

fn qualified_file_open(tokens: &[Token<'_>], at: usize, global: &GlobalImports) -> bool {
    if at < 4 || tokens[at - 1].text != "::" || tokens[at - 2].text != ">" {
        return false;
    }
    let mut depth = 1usize;
    let mut cursor = at - 3;
    let mut last_field = None;
    loop {
        match tokens[cursor].text {
            ">" => depth += 1,
            "<" => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            text if last_field.is_none()
                && text.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_') =>
            {
                last_field = Some(text);
            }
            _ => {}
        }
        if cursor == 0 {
            break;
        }
        cursor -= 1;
    }
    last_field.is_some_and(|field| field == "File" || global.file_aliases.contains(field))
}

fn collect_global_imports(src_dir: &Path, files: &[PathBuf]) -> GlobalImports {
    let mut global = GlobalImports::default();
    let mut parsed = Vec::new();
    for path in files {
        let Ok(text) = std::fs::read_to_string(path) else { continue };
        let (masked, line_offsets) = file_tokens(&text);
        parsed.push((module_name_of(src_dir, path), masked, line_offsets));
    }
    // Re-exports and `use super::*` can move an alias through several files, so grow the
    // crate-wide alias set until a pass finds nothing new.
    let module_map_len = |global: &GlobalImports| {
        global.module_fs.values().map(HashSet::len).sum::<usize>()
            + global.module_read.values().map(HashSet::len).sum::<usize>()
            + global.module_file.values().map(HashSet::len).sum::<usize>()
    };
    for _ in 0..16 {
        let before = (
            global.fs_aliases.len(),
            global.read_aliases.len(),
            global.file_aliases.len(),
            module_map_len(&global),
        );
        for (modules, masked, line_offsets) in &parsed {
            let tokens = tokenize(masked, line_offsets);
            let mut fs_aliases = HashSet::new();
            let mut read_aliases = HashSet::new();
            let mut file_aliases = HashSet::new();
            collect_imports(
                &tokens,
                &mut fs_aliases,
                &mut read_aliases,
                &mut file_aliases,
                &global,
            );
            collect_type_aliases(&tokens, &mut file_aliases, &global);
            for (inline_name, inline_start, inline_end) in inline_module_blocks_from(&tokens) {
                let mut inline_fs = HashSet::new();
                let mut inline_read = HashSet::new();
                let mut inline_file = HashSet::new();
                collect_imports(
                    &tokens[inline_start..inline_end],
                    &mut inline_fs,
                    &mut inline_read,
                    &mut inline_file,
                    &global,
                );
                global.module_fs.entry(inline_name.clone()).or_default().extend(inline_fs);
                global.module_read.entry(inline_name.clone()).or_default().extend(inline_read);
                global.module_file.entry(inline_name).or_default().extend(inline_file);
            }
            for module in modules {
                global
                    .module_fs
                    .entry(module.clone())
                    .or_default()
                    .extend(fs_aliases.iter().cloned());
                global
                    .module_read
                    .entry(module.clone())
                    .or_default()
                    .extend(read_aliases.iter().cloned());
                global
                    .module_file
                    .entry(module.clone())
                    .or_default()
                    .extend(file_aliases.iter().cloned());
            }
            global.fs_aliases.extend(fs_aliases);
            global.read_aliases.extend(read_aliases);
            global.file_aliases.extend(file_aliases);
        }
        let after = (
            global.fs_aliases.len(),
            global.read_aliases.len(),
            global.file_aliases.len(),
            module_map_len(&global),
        );
        if after == before {
            break;
        }
    }
    global
}

fn scan_tree(src_dir: &Path, skip_dirs: &[&str]) -> (Vec<String>, Vec<String>) {
    let mut found = Vec::new();
    let mut defects = Vec::new();
    let test_only = declared_test_files(src_dir);
    let mut files = Vec::new();
    collect_production_files(src_dir, src_dir, skip_dirs, &test_only, &mut files);
    let global = collect_global_imports(src_dir, &files);
    for path in files {
        let relative =
            path.strip_prefix(src_dir).unwrap_or(&path).to_string_lossy().replace('\\', "/");
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        scan_text_full_with_globals(&relative, &text, &global, &mut found, &mut defects);
    }
    found.sort();
    defects.sort();
    (found, defects)
}

/// `#[cfg(test)]`, or `#[cfg(all(test, ...))]` (test code that is also platform-specific).
fn is_test_cfg(line: &str) -> bool {
    line == "#[cfg(test)]" || line.starts_with("#[cfg(all(test,")
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

fn child_module_paths(base: &Path, name: &str) -> Vec<PathBuf> {
    vec![base.join(format!("{name}.rs")), base.join(name).join("mod.rs")]
}

fn module_base(file: &Path) -> Option<PathBuf> {
    let parent = file.parent()?;
    let file_name = file.file_name().and_then(|name| name.to_str())?;
    if matches!(file_name, "lib.rs" | "main.rs" | "mod.rs") {
        Some(parent.to_path_buf())
    } else {
        Some(parent.join(file.file_stem()?))
    }
}

/// Whether the attribute tokens `[ ... ]` (starting at the `#`'s `[`) are a test gate like
/// `#[cfg(test)]` or `#[cfg(all(test, ...))]`.
fn attribute_is_test_cfg(tokens: &[Token<'_>]) -> bool {
    let texts: Vec<&str> = tokens.iter().map(|token| token.text).collect();
    if texts.first() != Some(&"cfg") || texts.get(1) != Some(&"(") {
        return false;
    }
    if texts.get(2) == Some(&"test") {
        return true;
    }
    texts.get(2) == Some(&"all") && texts.get(3) == Some(&"(") && texts.get(4) == Some(&"test")
}

struct ModuleFrame {
    base: PathBuf,
    test: bool,
}

/// Walk one file's `mod` items with the inline-module nesting intact, marking the files behind
/// external test-only declarations. `force_test` applies to files already known to be pulled
/// in only by tests: every module they declare is test code too.
fn mark_test_module_files(
    path: &Path,
    force_test: bool,
    all_set: &HashSet<PathBuf>,
    test_only: &mut HashSet<PathBuf>,
    queue: &mut VecDeque<PathBuf>,
) {
    let Ok(text) = std::fs::read_to_string(path) else { return };
    let text = text.replace("\r\n", "\n");
    let lines: Vec<&str> = text.lines().collect();
    let mut line_offsets = Vec::with_capacity(lines.len());
    let mut offset = 0usize;
    for line in &lines {
        line_offsets.push(offset);
        offset += line.len() + 1;
    }
    let masked = mask_source(&text, &line_offsets, lines.len()).masked;
    let tokens = tokenize(&masked, &line_offsets);
    let Some(root_base) = module_base(path) else { return };
    let root = ModuleFrame { base: root_base, test: force_test };
    let mut stack: Vec<Option<ModuleFrame>> = Vec::new();
    let mut pending_test = false;
    let mut index = 0usize;
    while index < tokens.len() {
        let text = tokens[index].text;
        if text == "#" && tokens.get(index + 1).is_some_and(|token| token.text == "[") {
            let mut depth = 0i32;
            let mut close = index + 1;
            while close < tokens.len() {
                match tokens[close].text {
                    "[" => depth += 1,
                    "]" => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                close += 1;
            }
            if attribute_is_test_cfg(&tokens[(index + 2).min(close)..close.min(tokens.len())]) {
                pending_test = true;
            }
            index = close.saturating_add(1);
            continue;
        }
        if text == "{" {
            stack.push(None);
            pending_test = false;
            index += 1;
            continue;
        }
        if text == "}" {
            stack.pop();
            index += 1;
            continue;
        }
        if text == "mod" {
            let Some(name) = tokens
                .get(index + 1)
                .map(|token| token.text)
                .filter(|name| name.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_'))
            else {
                pending_test = false;
                index += 1;
                continue;
            };
            let current = stack.iter().rev().find_map(|frame| frame.as_ref());
            let base = current.map_or(&root.base, |frame| &frame.base);
            let is_test = pending_test || current.is_some_and(|frame| frame.test) || root.test;
            match tokens.get(index + 2).map(|token| token.text) {
                Some(";") => {
                    if is_test {
                        for candidate in child_module_paths(base, name) {
                            if all_set.contains(&candidate) && test_only.insert(candidate.clone()) {
                                queue.push_back(candidate);
                            }
                        }
                    }
                    index += 3;
                }
                Some("{") => {
                    stack.push(Some(ModuleFrame { base: base.join(name), test: is_test }));
                    index += 3;
                }
                _ => index += 2,
            }
            pending_test = false;
            continue;
        }
        if matches!(
            text,
            "fn" | "struct"
                | "enum"
                | "impl"
                | "trait"
                | "const"
                | "static"
                | "type"
                | "use"
                | "extern"
                | "macro_rules"
        ) {
            pending_test = false;
        }
        index += 1;
    }
}

/// Files the crate declares under `#[cfg(test)] mod name;` (at any module path), plus the
/// files their own non-test `mod` declarations pull in. A name alone is not enough: another
/// module of the same name elsewhere in the crate stays production code.
fn declared_test_files(root: &Path) -> HashSet<PathBuf> {
    let mut all = Vec::new();
    collect_rs_files(root, &mut all);
    let all_set: HashSet<PathBuf> = all.iter().cloned().collect();
    let mut test_only = HashSet::new();
    let mut queue = VecDeque::new();
    for path in &all {
        mark_test_module_files(path, false, &all_set, &mut test_only, &mut queue);
    }
    while let Some(path) = queue.pop_front() {
        mark_test_module_files(&path, true, &all_set, &mut test_only, &mut queue);
    }
    test_only
}

#[cfg(test)]
fn scan_text(file: &str, text: &str, found: &mut Vec<String>) {
    scan_text_full_with_globals(file, text, &GlobalImports::default(), found, &mut Vec::new());
}

/// A `gate-exempt:` comment seen by the scan, and whether a raw read has claimed it.
struct Marker {
    line: usize,
    reason_words: usize,
    claimed: bool,
}

fn next_char_len(text: &str, index: usize) -> usize {
    text[index..].chars().next().map_or(1, char::len_utf8)
}

/// `(quote index, hash count)` when a Rust raw string (`r"..."`, `r#"..."#`, `br#"..."#`)
/// starts at `index`.
fn raw_string_at(text: &str, index: usize) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut at = index;
    if matches!(bytes.get(at), Some(b'b' | b'c')) {
        at += 1;
    }
    if bytes.get(at) != Some(&b'r') {
        return None;
    }
    at += 1;
    let mut hashes = 0;
    while bytes.get(at) == Some(&b'#') {
        hashes += 1;
        at += 1;
    }
    (bytes.get(at) == Some(&b'"')).then_some((at, hashes))
}

fn skip_raw_string(text: &str, quote: usize, hashes: usize) -> usize {
    let bytes = text.as_bytes();
    let mut index = quote + 1;
    while index < text.len() {
        if bytes[index] == b'"' {
            let mut closing = index + 1;
            let mut seen = 0;
            while seen < hashes && bytes.get(closing) == Some(&b'#') {
                seen += 1;
                closing += 1;
            }
            if seen == hashes {
                return closing;
            }
        }
        index += next_char_len(text, index);
    }
    text.len()
}

fn skip_string(text: &str, quote: usize) -> usize {
    let bytes = text.as_bytes();
    let mut index = quote + 1;
    while index < text.len() {
        match bytes[index] {
            b'\\' => {
                index += 1;
                if index < text.len() {
                    index += next_char_len(text, index);
                }
            }
            b'"' => return index + 1,
            _ => index += next_char_len(text, index),
        }
    }
    text.len()
}

fn skip_char_literal(text: &str, quote: usize) -> Option<usize> {
    let mut index = quote + 1;
    let first = text[index..].chars().next()?;
    if first == '\\' {
        index += 1;
        let escape = text[index..].chars().next()?;
        index += escape.len_utf8();
        if escape == 'u' && text[index..].starts_with('{') {
            let close = text[index..].find('}')?;
            index += close + 1;
        } else if escape == 'x' {
            index += 2.min(text.len().saturating_sub(index));
        }
        return text[index..].starts_with('\'').then_some(index + 1);
    }
    index += first.len_utf8();
    text[index..].starts_with('\'').then_some(index + 1)
}

fn skip_block_comment(text: &str, start: usize) -> usize {
    let mut depth = 1usize;
    let mut index = start + 2;
    while index < text.len() {
        if text[index..].starts_with("/*") {
            depth += 1;
            index += 2;
        } else if text[index..].starts_with("*/") {
            depth -= 1;
            index += 2;
            if depth == 0 {
                return index;
            }
        } else {
            index += next_char_len(text, index);
        }
    }
    text.len()
}

fn blank_range(out: &mut [u8], start: usize, end: usize) {
    for byte in &mut out[start..end] {
        if *byte != b'\n' {
            *byte = b' ';
        }
    }
}

struct MaskedSource {
    masked: String,
    line_comments: Vec<Option<usize>>,
}

/// A same-length copy of `text` with comments and string/char literals blanked to spaces
/// (newlines preserved), plus where each line's `//` comment starts. All scanning of actual
/// calls works on this view, so a mention inside a literal or comment is never a call.
fn mask_source(text: &str, line_offsets: &[usize], line_count: usize) -> MaskedSource {
    let bytes = text.as_bytes();
    let mut out = bytes.to_vec();
    let mut line_comments = vec![None; line_count];
    let mut index = 0usize;
    while index < text.len() {
        if text[index..].starts_with("//") {
            let end = text[index..].find('\n').map_or(text.len(), |offset| index + offset);
            let line = line_offsets.partition_point(|&start| start <= index).saturating_sub(1);
            if let Some(slot) = line_comments.get_mut(line) {
                *slot = Some(index - line_offsets[line]);
            }
            blank_range(&mut out, index, end);
            index = end;
            continue;
        }
        if text[index..].starts_with("/*") {
            let end = skip_block_comment(text, index);
            blank_range(&mut out, index, end);
            index = end;
            continue;
        }
        if let Some((quote, hashes)) = raw_string_at(text, index) {
            let end = skip_raw_string(text, quote, hashes);
            blank_range(&mut out, index, end);
            index = end;
            continue;
        }
        match bytes[index] {
            b'"' => {
                let end = skip_string(text, index);
                blank_range(&mut out, index, end);
                index = end;
            }
            b'\'' => match skip_char_literal(text, index) {
                Some(end) => {
                    blank_range(&mut out, index, end);
                    index = end;
                }
                None => index += 1,
            },
            _ => index += next_char_len(text, index),
        }
    }
    let masked = String::from_utf8(out).expect("blanking kept the source UTF-8 valid");
    MaskedSource { masked, line_comments }
}

fn line_of(line_offsets: &[usize], position: usize) -> usize {
    line_offsets.partition_point(|&start| start <= position).saturating_sub(1)
}

fn matching_brace(masked: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (index, byte) in masked.iter().enumerate().skip(open) {
        match byte {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index + 1);
                }
            }
            _ => {}
        }
    }
    None
}

#[derive(Clone, Copy)]
struct Token<'a> {
    text: &'a str,
    position: usize,
    line: usize,
}

fn tokenize<'a>(masked: &'a str, line_offsets: &[usize]) -> Vec<Token<'a>> {
    let mut tokens = Vec::new();
    let mut index = 0usize;
    while index < masked.len() {
        let byte = masked.as_bytes()[index];
        if byte.is_ascii_whitespace() {
            index += 1;
            continue;
        }
        if masked[index..].starts_with("::") {
            tokens.push(Token { text: "::", position: index, line: line_of(line_offsets, index) });
            index += 2;
            continue;
        }
        let ch = masked[index..].chars().next().expect("index is at a character");
        if ch.is_alphabetic() || ch == '_' {
            let start = index;
            index += ch.len_utf8();
            while index < masked.len() {
                let next = masked[index..].chars().next().expect("index is at a character");
                if next.is_alphanumeric() || next == '_' {
                    index += next.len_utf8();
                } else {
                    break;
                }
            }
            tokens.push(Token {
                text: &masked[start..index],
                position: start,
                line: line_of(line_offsets, start),
            });
        } else {
            let start = index;
            index += ch.len_utf8();
            tokens.push(Token {
                text: &masked[start..index],
                position: start,
                line: line_of(line_offsets, start),
            });
        }
    }
    tokens
}

fn parse_use_tree(
    tokens: &[Token<'_>],
    at: &mut usize,
    prefix: &mut Vec<String>,
    out: &mut Vec<(Vec<String>, Option<String>)>,
) {
    let initial_len = prefix.len();
    loop {
        if *at >= tokens.len() {
            prefix.truncate(initial_len);
            return;
        }
        match tokens[*at].text {
            ";" | "," | "}" => {
                prefix.truncate(initial_len);
                return;
            }
            "{" => {
                *at += 1;
                while *at < tokens.len() && tokens[*at].text != "}" {
                    if tokens[*at].text == "," || tokens[*at].text == ";" {
                        *at += 1;
                        continue;
                    }
                    let before = *at;
                    parse_use_tree(tokens, at, prefix, out);
                    if *at == before {
                        *at += 1;
                    }
                }
                if *at < tokens.len() && tokens[*at].text == "}" {
                    *at += 1;
                }
                prefix.truncate(initial_len);
                return;
            }
            "::" => {
                *at += 1;
                continue;
            }
            "*" => {
                let mut path = prefix.clone();
                path.push("*".to_owned());
                out.push((path, None));
                *at += 1;
                prefix.truncate(initial_len);
                return;
            }
            "as" => {
                let alias = tokens.get(*at + 1).map(|token| token.text.to_owned());
                out.push((prefix.clone(), alias));
                *at += 2;
                prefix.truncate(initial_len);
                return;
            }
            "self" if tokens.get(*at + 1).is_some_and(|token| token.text == "::") => {
                prefix.push("self".to_owned());
                *at += 2;
                continue;
            }
            "self" => {
                *at += 1;
                let alias = if tokens.get(*at).is_some_and(|token| token.text == "as") {
                    let alias = tokens.get(*at + 1).map(|token| token.text.to_owned());
                    *at += 2;
                    alias
                } else {
                    None
                };
                out.push((prefix.clone(), alias));
                prefix.truncate(initial_len);
                return;
            }
            name => {
                if !name.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_') {
                    *at += 1;
                    prefix.truncate(initial_len);
                    return;
                }
                prefix.push(name.to_owned());
                *at += 1;
                if *at < tokens.len() && tokens[*at].text == "::" {
                    *at += 1;
                    continue;
                }
                if *at < tokens.len() && tokens[*at].text == "as" {
                    let alias = tokens.get(*at + 1).map(|token| token.text.to_owned());
                    out.push((prefix.clone(), alias));
                    *at += 2;
                    prefix.truncate(initial_len);
                    return;
                }
                out.push((prefix.clone(), None));
                prefix.truncate(initial_len);
                return;
            }
        }
    }
}

fn collect_imports(
    tokens: &[Token<'_>],
    fs_aliases: &mut HashSet<String>,
    read_aliases: &mut HashSet<String>,
    file_aliases: &mut HashSet<String>,
    global: &GlobalImports,
) -> Vec<bool> {
    fs_aliases.insert("fs".to_owned());
    file_aliases.insert("File".to_owned());
    let mut in_use = vec![false; tokens.len()];
    let mut leaves: Vec<(Vec<String>, Option<String>)> = Vec::new();
    let mut index = 0usize;
    while index < tokens.len() {
        if tokens[index].text != "use"
            || tokens.get(index + 1).is_some_and(|token| token.text == "<")
        {
            index += 1;
            continue;
        }
        let start = index;
        let mut end = index + 1;
        while end < tokens.len() && tokens[end].text != ";" {
            end += 1;
        }
        for flag in &mut in_use[start..=end.min(tokens.len().saturating_sub(1))] {
            *flag = true;
        }
        let mut at = index + 1;
        loop {
            let before = at;
            let mut prefix = Vec::new();
            parse_use_tree(tokens, &mut at, &mut prefix, &mut leaves);
            if tokens.get(at).is_some_and(|token| token.text == ",") && at > before {
                at += 1;
                continue;
            }
            break;
        }
        index = end.saturating_add(1);
    }
    // Aliases can be declared in any order (`use disk::read as load; use std::fs as disk;`),
    // so resolve the collected leaves to a fixed point instead of trusting source order.
    // A local module can re-export an alias (`mod io; pub use std::fs::read as load;`), and
    // the importer may omit `crate::`/`self::`; consult the per-module export maps as well as
    // the crate-wide fallback.
    let module_candidates = |path: &[String]| -> Vec<String> {
        let mut parts = path;
        while parts
            .first()
            .is_some_and(|first| matches!(first.as_str(), "super" | "crate" | "self"))
        {
            parts = &parts[1..];
        }
        if parts.len() < 2 {
            return Vec::new();
        }
        let module = &parts[..parts.len() - 1];
        let mut out = Vec::new();
        if !module.is_empty() {
            out.push(module.join("::"));
            if let Some(last) = module.last() {
                out.push(last.clone());
            }
        }
        out
    };
    let lookup = |map: &HashMap<String, HashSet<String>>,
                  candidates: &[String]|
     -> Option<HashSet<String>> {
        candidates.iter().find_map(|candidate| map.get(candidate).cloned())
    };
    loop {
        let mut changed = false;
        for (path, alias) in &leaves {
            let qualified_module = path
                .first()
                .is_some_and(|first| matches!(first.as_str(), "super" | "crate" | "self"));
            let last = path.last().map(String::as_str).unwrap_or("");
            let candidates = module_candidates(path);
            if last == "*" && path.len() >= 2 {
                let mut matched_module = false;
                if let Some(set) = lookup(&global.module_read, &candidates) {
                    matched_module = true;
                    for name in set {
                        changed |= read_aliases.insert(name);
                    }
                }
                if let Some(set) = lookup(&global.module_file, &candidates) {
                    matched_module = true;
                    for name in set {
                        changed |= file_aliases.insert(name);
                    }
                }
                if let Some(set) = lookup(&global.module_fs, &candidates) {
                    matched_module = true;
                    for name in set {
                        changed |= fs_aliases.insert(name);
                    }
                }
                if !matched_module && qualified_module {
                    for alias in &global.read_aliases {
                        changed |= read_aliases.insert(alias.clone());
                    }
                    for alias in &global.file_aliases {
                        changed |= file_aliases.insert(alias.clone());
                    }
                    for alias in &global.fs_aliases {
                        changed |= fs_aliases.insert(alias.clone());
                    }
                }
                if matched_module || qualified_module {
                    continue;
                }
            }
            if last != "*" && !candidates.is_empty() {
                if lookup(&global.module_read, &candidates).is_some_and(|set| set.contains(last)) {
                    changed |=
                        read_aliases.insert(alias.clone().unwrap_or_else(|| last.to_owned()));
                    continue;
                }
                if lookup(&global.module_file, &candidates).is_some_and(|set| set.contains(last)) {
                    changed |=
                        file_aliases.insert(alias.clone().unwrap_or_else(|| last.to_owned()));
                    continue;
                }
                if lookup(&global.module_fs, &candidates).is_some_and(|set| set.contains(last)) {
                    if let Some(alias) = alias {
                        changed |= fs_aliases.insert(alias.clone());
                    }
                    continue;
                }
            }
            if qualified_module {
                if last == "*" {
                    for alias in &global.read_aliases {
                        changed |= read_aliases.insert(alias.clone());
                    }
                    for alias in &global.file_aliases {
                        changed |= file_aliases.insert(alias.clone());
                    }
                    for alias in &global.fs_aliases {
                        changed |= fs_aliases.insert(alias.clone());
                    }
                    continue;
                }
                if global.read_aliases.contains(last) {
                    changed |=
                        read_aliases.insert(alias.clone().unwrap_or_else(|| last.to_owned()));
                    continue;
                }
                if global.file_aliases.contains(last) {
                    changed |=
                        file_aliases.insert(alias.clone().unwrap_or_else(|| last.to_owned()));
                    continue;
                }
                if global.fs_aliases.contains(last) {
                    if let Some(alias) = alias {
                        changed |= fs_aliases.insert(alias.clone());
                    }
                }
            }
            let rest: &[String] = if path.len() >= 2 && path[0] == "std" && path[1] == "fs" {
                &path[2..]
            } else if path.first().is_some_and(|first| fs_aliases.contains(first.as_str())) {
                &path[1..]
            } else {
                continue;
            };
            if rest.is_empty() {
                if let Some(alias) = alias {
                    changed |= fs_aliases.insert(alias.clone());
                }
                continue;
            }
            if rest.len() == 1 {
                match rest[0].as_str() {
                    "read" | "read_to_string" => {
                        changed |=
                            read_aliases.insert(alias.clone().unwrap_or_else(|| rest[0].clone()));
                    }
                    "File" => {
                        changed |=
                            file_aliases.insert(alias.clone().unwrap_or_else(|| "File".to_owned()));
                    }
                    "*" => {
                        changed |= read_aliases.insert("read".to_owned());
                        changed |= read_aliases.insert("read_to_string".to_owned());
                    }
                    _ => {}
                }
            }
        }
        if !changed {
            break;
        }
    }
    in_use
}

/// Every raw content read call or function reference in masked production code, as
/// `(position, line)`: the path forms, calls and values through names imported from
/// `std::fs`, including grouped/nested `use` trees and turbofish calls.
fn path_has_capture_root(tokens: &[Token<'_>], at: usize) -> bool {
    let mut cursor = at;
    while cursor >= 2 && tokens[cursor - 1].text == "::" {
        let segment = tokens[cursor - 2].text;
        if matches!(segment, "super" | "crate" | "self") {
            return true;
        }
        if !segment.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_') {
            return false;
        }
        cursor -= 2;
    }
    false
}

fn read_calls(masked: &str, line_offsets: &[usize], global: &GlobalImports) -> Vec<(usize, usize)> {
    let tokens = tokenize(masked, line_offsets);
    let mut fs_aliases = HashSet::new();
    let mut read_aliases = HashSet::new();
    let mut file_aliases = HashSet::new();
    let in_use =
        collect_imports(&tokens, &mut fs_aliases, &mut read_aliases, &mut file_aliases, global);
    let mut calls = Vec::new();
    for at in 0..tokens.len() {
        if in_use[at] {
            continue;
        }
        let token = tokens[at];
        let qualified_path = at >= 2 && tokens[at - 1].text == "::";
        let path_match = qualified_path
            && ((matches!(token.text, "read" | "read_to_string")
                && fs_aliases.contains(tokens[at - 2].text))
                || (token.text == "open" && file_aliases.contains(tokens[at - 2].text)));
        let previous_segment = (at >= 2).then(|| tokens[at - 2].text).filter(|_| qualified_path);
        let module_exported_read = previous_segment.is_some_and(|module| {
            global.module_read.get(module).is_some_and(|set| set.contains(token.text))
        });
        let module_exported_open = token.text == "open"
            && previous_segment.is_some_and(|module| {
                global.module_file.get(module).is_some_and(|set| set.contains(token.text))
            });
        let alias_module_fs = matches!(token.text, "read" | "read_to_string")
            && previous_segment.is_some_and(|s| {
                global.fs_aliases.contains(s)
                    || global.module_fs.values().any(|set| set.contains(s))
            });
        let alias_module_file = token.text == "open"
            && (previous_segment.is_some_and(|s| global.file_aliases.contains(s))
                || qualified_file_open(&tokens, at, global));
        let captured_read = qualified_path
            && path_has_capture_root(&tokens, at)
            && (read_aliases.contains(token.text) || global.read_aliases.contains(token.text));
        let cross_module_match = captured_read
            || module_exported_read
            || module_exported_open
            || (qualified_path && (alias_module_fs || alias_module_file));
        let imported_match = !path_match
            && read_aliases.contains(token.text)
            && tokens
                .get(at.wrapping_sub(1))
                .is_none_or(|previous| !matches!(previous.text, "." | "::" | "fn"));
        if path_match || cross_module_match || imported_match {
            calls.push((token.position, token.line));
        }
    }
    calls
}

#[cfg(test)]
fn scan_text_full(file: &str, text: &str, found: &mut Vec<String>, defects: &mut Vec<String>) {
    scan_text_full_with_globals(file, text, &GlobalImports::default(), found, defects);
}

fn scan_text_full_with_globals(
    file: &str,
    text: &str,
    global: &GlobalImports,
    found: &mut Vec<String>,
    defects: &mut Vec<String>,
) {
    let text = text.replace("\r\n", "\n");
    let lines: Vec<&str> = text.lines().collect();
    let mut line_offsets = Vec::with_capacity(lines.len());
    let mut offset = 0usize;
    for line in &lines {
        line_offsets.push(offset);
        offset += line.len() + 1;
    }
    let MaskedSource { masked, line_comments } = mask_source(&text, &line_offsets, lines.len());
    let mut masked_bytes = masked.into_bytes();
    let mut markers: Vec<Marker> = Vec::new();
    let mut index = 0usize;
    while index < lines.len() {
        let raw_line = lines[index];
        let code = raw_line.trim_start();
        // A `#[cfg(test)] mod name {` is skipped to its closing brace (blanked from the code
        // view); production code after it is still scanned.
        if is_test_cfg(code) {
            // Other attributes may sit between the cfg and the module they apply to.
            let mut at = index + 1;
            while lines.get(at).is_some_and(|next| next.trim_start().starts_with("#[")) {
                at += 1;
            }
            let masked_line = lines.get(at).and_then(|raw| {
                let start = line_offsets[at];
                std::str::from_utf8(&masked_bytes[start..start + raw.len()]).ok()
            });
            let opens_module = masked_line.is_some_and(|next| {
                let next = next.trim_start();
                let is_mod = if let Some(after_pub) = next.strip_prefix("pub(") {
                    after_pub.find(')').is_some_and(|close| {
                        after_pub[close + 1..].trim_start().starts_with("mod ")
                    })
                } else if let Some(after_pub) = next.strip_prefix("pub ") {
                    after_pub.trim_start().starts_with("mod ")
                } else {
                    next.starts_with("mod ")
                };
                is_mod && next.trim_end().ends_with('{')
            });
            if opens_module {
                if let Some(brace) = masked_line.and_then(|line| line.rfind('{')) {
                    let brace_pos = line_offsets[at] + brace;
                    if let Some(end) = matching_brace(&masked_bytes, brace_pos) {
                        blank_range(&mut masked_bytes, brace_pos, end);
                        index = line_offsets.partition_point(|&start| start < end);
                        continue;
                    }
                }
                break;
            }
        }
        if let Some(column) = line_comments[index] {
            let comment = &raw_line[column..];
            if let Some(marker) = comment.find(EXEMPT_MARKER) {
                let reason_words =
                    comment[marker + EXEMPT_MARKER.len()..].split_whitespace().count();
                markers.push(Marker { line: index, reason_words, claimed: false });
            }
        }
        index += 1;
    }
    let masked = String::from_utf8(masked_bytes).expect("blanking kept the source UTF-8 valid");
    for (_, line) in read_calls(&masked, &line_offsets, global) {
        let claimed = markers
            .iter_mut()
            .rev()
            .find(|marker| !marker.claimed && marker.line + 4 >= line && marker.line <= line);
        match claimed {
            Some(marker) => marker.claimed = true,
            None => found.push(format!("{file}:{}: {}", line + 1, lines[line].trim_end())),
        }
    }
    for marker in &markers {
        if !marker.claimed {
            defects
                .push(format!("{file}:{}: `{EXEMPT_MARKER}` covers no raw read", marker.line + 1));
        }
        if marker.reason_words < MIN_REASON_WORDS {
            defects.push(format!(
                "{file}:{}: `{EXEMPT_MARKER}` needs a reason of at least {MIN_REASON_WORDS} words",
                marker.line + 1
            ));
        }
    }
}

/// For the tests of a reader that goes through this module: with a pause in force over `root`,
/// `reader` (run on its own thread) must still be waiting after a while, and must complete with
/// its real result once the pause is lifted. Returns that result.
///
/// Removes the helper's pause and gate even when a check panics before the normal cleanup.
struct PauseCleanup {
    root: PathBuf,
    active: bool,
}

impl PauseCleanup {
    fn new(root: &Path) -> Self {
        Self { root: root.to_path_buf(), active: true }
    }

    fn disarm(mut self) {
        self.active = false;
    }
}

impl Drop for PauseCleanup {
    fn drop(&mut self) {
        if self.active {
            let _ = resume(&self.root);
            unregister(&self.root);
        }
    }
}

/// The wait is the proof that a read going through the gate did not pass it: such a read would
/// have finished (or failed on a sharing violation) at once, not blocked. The helper checks both
/// that the reader was still running and that this very thread was counted as waiting on the
/// pause. On Linux an access observer additionally catches a raw read made before the gated
/// operation; outside Linux there is no observer, and only the wait remains.
pub fn assert_waits_for_pause<T: Send + 'static>(
    root: &Path,
    reader: impl FnOnce() -> T + Send + 'static,
) -> T {
    pause(root, Duration::from_secs(300)).expect("write the pause signal");
    let gate = register_gate(PauseGate::with_ttl(root, Duration::ZERO));
    let cleanup = PauseCleanup::new(root);
    let watcher = AccessWatch::watch(root)
        .expect("a file-access observer is required to prove a paused reader touched nothing");
    let worker = std::thread::spawn(reader);
    let worker_id = worker.thread().id();
    std::thread::sleep(Duration::from_millis(400));
    let still_waiting = !worker.is_finished();
    let mut awaited = gate.is_awaited_by(worker_id);
    while !awaited && !worker.is_finished() {
        std::thread::sleep(Duration::from_millis(10));
        awaited = gate.is_awaited_by(worker_id);
    }
    let touched = watcher.touched();
    drop(watcher);
    resume(root).expect("lift the pause");
    let result = worker.join().expect("the reader does not panic");
    unregister(root);
    cleanup.disarm();
    assert!(still_waiting, "the reader finished while a pause covered {}", root.display());
    assert!(awaited, "the reader never waited on the pause covering {}", root.display());
    assert!(!touched, "the reader touched files while a pause covered {}", root.display());
    result
}

/// Watches the covered tree for file accesses while a reader is supposed to be waiting, so a
/// pre-gated raw read cannot pass merely because a second gated read keeps the thread alive.
#[cfg(target_os = "linux")]
struct AccessWatch {
    fd: libc::c_int,
}

#[cfg(target_os = "linux")]
impl AccessWatch {
    fn watch(root: &Path) -> Option<Self> {
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        let watch = Self { fd };
        if !watch.add_tree(root, root) {
            return None;
        }
        // Drain events raised while the watches themselves were placed.
        watch.drain();
        Some(watch)
    }

    fn add_tree(&self, root: &Path, dir: &Path) -> bool {
        use std::os::unix::ffi::OsStrExt;
        if dir != root && dir.file_name().is_some_and(|name| name == ".bsl-analyzer") {
            return true;
        }
        let Some(path) = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok() else {
            return false;
        };
        let mask = libc::IN_ACCESS
            | libc::IN_OPEN
            | libc::IN_MODIFY
            | libc::IN_ATTRIB
            | libc::IN_CLOSE_NOWRITE;
        if unsafe { libc::inotify_add_watch(self.fd, path.as_ptr(), mask) } < 0 {
            return false;
        }
        let Ok(entries) = std::fs::read_dir(dir) else { return true };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                let child = entry.path();
                if child.file_name().is_some_and(|name| name == ".bsl-analyzer") {
                    continue;
                }
                if !self.add_tree(root, &child) {
                    return false;
                }
            }
        }
        true
    }

    fn read_events(&self, mut on_event: impl FnMut(u32, &[u8])) {
        let mut buffer = [0u8; 8192];
        loop {
            let count = unsafe { libc::read(self.fd, buffer.as_mut_ptr().cast(), buffer.len()) };
            if count <= 0 {
                break;
            }
            let count = count as usize;
            let mut offset = 0usize;
            while offset + 16 <= count {
                let mask = u32::from_ne_bytes(buffer[offset + 4..offset + 8].try_into().unwrap());
                let len = u32::from_ne_bytes(buffer[offset + 12..offset + 16].try_into().unwrap())
                    as usize;
                if offset + 16 + len > count {
                    break;
                }
                let name = &buffer[offset + 16..offset + 16 + len];
                let name = name.split(|byte| *byte == 0).next().unwrap_or(&[]);
                on_event(mask, name);
                offset += 16 + len;
            }
        }
    }

    fn drain(&self) {
        self.read_events(|_, _| {});
    }

    fn touched(&self) -> bool {
        let mut touched = false;
        self.read_events(|mask, name| {
            let directory = mask & libc::IN_ISDIR != 0;
            let reason = mask
                & (libc::IN_ACCESS
                    | libc::IN_OPEN
                    | libc::IN_MODIFY
                    | libc::IN_ATTRIB
                    | libc::IN_CLOSE_NOWRITE)
                != 0;
            if !directory && name != b".bsl-analyzer" && reason {
                touched = true;
            }
        });
        touched
    }
}

#[cfg(target_os = "linux")]
impl Drop for AccessWatch {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.fd);
        }
    }
}

#[cfg(not(target_os = "linux"))]
struct AccessWatch;

#[cfg(not(target_os = "linux"))]
impl AccessWatch {
    /// No file-access observer exists outside Linux, so this stand-in observes nothing: there
    /// the proof that a paused reader touched no file is the wait itself, checked through the
    /// gates' waiter set by `assert_waits_for_pause`. It still answers `Some`, so the Linux
    /// caller stays strict about a real observer it failed to place.
    fn watch(_root: &Path) -> Option<Self> {
        Some(Self)
    }

    fn touched(&self) -> bool {
        false
    }
}

#[cfg(not(target_os = "linux"))]
impl Drop for AccessWatch {
    fn drop(&mut self) {}
}

/// The control of [`assert_waits_for_pause`]: with no pause the same reader returns at once.
pub fn assert_reads_unpaused<T: Send + 'static>(
    root: &Path,
    reader: impl FnOnce() -> T + Send + 'static,
) -> T {
    register_gate(PauseGate::with_ttl(root, Duration::ZERO));
    let started = Instant::now();
    let result = reader();
    unregister(root);
    if cfg!(timing_contract) {
        assert!(started.elapsed() < Duration::from_secs(2), "an unpaused read must not wait");
    }
    result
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
    let stage_id = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    let staged = signal.with_extension(format!("{}.{stage_id}.tmp", std::process::id()));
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
    fn a_future_mtime_cannot_extend_a_lease_or_the_cap_past_now() {
        let now = at(1000);
        let future = at(1000 + 365 * 24 * 3600);
        assert_eq!(evaluate(b"", Some(future), now), None);
        let stated = format!("{}", 1000 + 24 * 3600);
        assert_eq!(evaluate(stated.as_bytes(), Some(future), now), None);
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
        if cfg!(timing_contract) {
            assert!(started.elapsed() < Duration::from_secs(5));
        }
        lifter.join().unwrap();

        // A lease runs out without anybody lifting it: 1 s ahead.
        write_signal(&dir, &epoch_in(1));
        assert_eq!(wait_until_open(&probe, &|| false), Wait::Open);
        unregister(&dir.0);
    }

    #[test]
    fn a_pause_refuses_the_open_without_touching_the_file() {
        let dir = Dir::new("gate-no-open");
        register_gate(PauseGate::with_ttl(&dir.0, Duration::ZERO));
        // A path that does not exist proves the open was not attempted: opening it would
        // return `NotFound`, while the pause is refused before any file-system call.
        let absent = dir.0.join("absent.txt");
        write_signal(&dir, &epoch_in(60));
        assert_eq!(open_unless_paused(&absent).unwrap().map(|_| ()), None);
        assert_eq!(read_unless_paused(&absent).unwrap(), None);
        unregister(&dir.0);
    }

    #[cfg(unix)]
    #[test]
    fn a_pause_covers_the_resolved_spelling_of_a_linked_root() {
        let parent = Dir::new("gate-link-root");
        let real = parent.0.join("real");
        std::fs::create_dir(&real).unwrap();
        let link = parent.0.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let file = real.join("Module.bsl");
        std::fs::write(&file, "x").unwrap();
        register_gate(PauseGate::with_ttl(&link, Duration::ZERO));
        pause(&link, Duration::from_secs(60)).unwrap();
        assert!(is_paused(&file), "a canonical reader path meets the declared linked root");
        resume(&link).unwrap();
        unregister(&link);
    }

    #[test]
    fn production_code_after_a_test_module_is_still_scanned() {
        let mut found = Vec::new();
        scan_text(
            "x.rs",
            "#[cfg(test)]\nmod tests {\n    fn t() { let _ = std::fs::read(p); }\n}\n\
             fn prod(p: &str) { let _ = std::fs::read(p); }\n",
            &mut found,
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("x.rs:5:"), "{found:?}");
    }

    #[test]
    fn every_raw_read_on_a_line_is_judged_separately() {
        let mut found = Vec::new();
        scan_text(
            "x.rs",
            "let a = (stdx::read_gate::read(p), std::fs::read(q));\n\
             // gate-exempt: our cache file\n\
             let b = (std::fs::read(c), std::fs::read(r));\n",
            &mut found,
        );
        assert_eq!(found.len(), 2, "{found:?}");
    }

    #[test]
    fn a_trailing_comment_on_the_test_module_header_does_not_hide_tests() {
        let dir = Dir::new("gate-mod-header-comment");
        std::fs::write(
            dir.0.join("x.rs"),
            "fn prod() {}\n#[cfg(test)]\nmod tests { // tests {\n    fn t() { std::fs::read(p); }\n}\n",
        )
        .unwrap();
        let found = unmarked_raw_reads(&dir.0, &[]);
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_missing_file_stays_missing_when_a_pause_starts_after_a_stale_cache() {
        let dir = Dir::new("gate-absent-stale");
        register_gate(PauseGate::with_ttl(&dir.0, Duration::from_secs(3600)));
        let missing = dir.0.join("absent.txt");
        assert!(open_unless_paused(&missing).is_err());
        write_signal(&dir, &epoch_in(60));
        assert!(open_unless_paused(&missing).is_err());
        unregister(&dir.0);
    }

    #[test]
    fn a_read_after_a_block_comment_or_through_an_import_is_found() {
        let mut found = Vec::new();
        scan_text(
            "x.rs",
            "fn f(p: &str) { let _ = /* payload */ std::fs::read(p); }\n\
             use std::fs::read;\n\
             fn g(p: &str) { let _ = read(p); }\n\
             use std::fs::read_to_string as slurp;\n\
             fn h(p: &str) { let _ = slurp(p); }\n",
            &mut found,
        );
        assert_eq!(found.len(), 3, "{found:?}");
    }

    #[test]
    fn grouped_imports_turbofish_and_function_values_are_found() {
        let mut found = Vec::new();
        scan_text(
            "x.rs",
            "use std::{fs::read, path::Path};\n\
             pub fn load(p: &Path) { let _ = read(p); }\n\
             use std::fs::{read_to_string as slurp, File as F};\n\
             fn other(p: &str) { let _ = std::fs::read::<&str>(p); }\n\
             fn value(p: Option<&str>) { let _ = p.map(std::fs::read); }\n\
             fn alias(p: &str) { let _ = slurp(p); }\n\
             use std::{fs::{read_to_string as load, File as F}, path::Path};\n\
             fn nested(p: &str) { let _ = F::open(p); let _ = load(p); }\n",
            &mut found,
        );
        assert_eq!(found.len(), 6, "{found:?}");
    }

    #[test]
    fn chained_fs_imports_are_found() {
        let mut found = Vec::new();
        scan_text(
            "x.rs",
            "use std::fs;\nuse fs::read_to_string as load;\n\
             pub fn f(p: &str) { let _ = load(p); }\n\
             use std::fs as disk;\nuse disk::read;\n\
             pub fn g(p: &str) { let _ = read(p); }\n",
            &mut found,
        );
        assert_eq!(found.len(), 2, "{found:?}");
    }

    #[test]
    fn chained_fs_imports_are_found_regardless_of_declaration_order() {
        let mut found = Vec::new();
        scan_text(
            "x.rs",
            "use disk::read_to_string as load;\nuse std::fs as disk;\n\
             pub fn f(p: &str) { let _ = load(p); }\n",
            &mut found,
        );
        assert_eq!(found.len(), 1, "{found:?}");
    }

    #[test]
    fn a_gated_call_through_the_gate_module_is_not_shadowed_by_a_local_import() {
        let mut found = Vec::new();
        scan_text(
            "x.rs",
            "fn a(p:&str){ use std::fs::read;\n// gate-exempt: our private cache file\nlet _=read(p); }\nfn b(p:&str){let _=stdx::read_gate::read(p);}\n",
            &mut found,
        );
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn an_imported_read_is_found_through_a_module_path() {
        let mut found = Vec::new();
        scan_text(
            "lib.rs",
            "use std::fs::read as load;\nmod child { pub fn f(p: &str) { let _ = super::load(p); } }\n",
            &mut found,
        );
        assert_eq!(found.len(), 1, "{found:?}");
    }

    #[test]
    fn precise_capture_use_is_not_an_import_and_macro_use_terminates() {
        let mut found = Vec::new();
        scan_text(
            "x.rs",
            "fn reader() -> impl Fn() + use<> { || { let _ = std::fs::read(\"x\"); } }\n",
            &mut found,
        );
        assert_eq!(found.len(), 1, "{found:?}");
        let mut empty = Vec::new();
        scan_text("x.rs", "macro_rules! m { (use { a; b }) => {}; }\n", &mut empty);
        assert!(empty.is_empty(), "{empty:?}");
    }

    #[test]
    fn two_owners_of_one_root_need_two_releases() {
        let dir = Dir::new("gate-owned-count");
        register_owned("vfs-notify", &dir.0);
        register_owned("vfs-notify", &dir.0);
        pause(&dir.0, Duration::from_secs(60)).unwrap();
        release_owned("vfs-notify", &dir.0);
        assert!(is_paused(&dir.0.join("M.bsl")));
        release_owned("vfs-notify", &dir.0);
        assert!(!is_paused(&dir.0.join("M.bsl")));
        resume(&dir.0).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_a_paused_file_is_gated_by_its_physical_path() {
        let real = Dir::new("gate-real-target");
        let other = Dir::new("gate-other-link");
        let file = real.0.join("Module.bsl");
        std::fs::write(&file, "x").unwrap();
        let link = other.0.join("Link.bsl");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        register_gate(PauseGate::with_ttl(&real.0, Duration::ZERO));
        register_gate(PauseGate::with_ttl(&other.0, Duration::ZERO));
        pause(&real.0, Duration::from_secs(60)).unwrap();
        assert!(is_paused(&link));
        assert!(read_unless_paused(&link).unwrap().is_none());
        resume(&real.0).unwrap();
        unregister(&real.0);
    }

    #[test]
    fn an_owned_only_root_is_released_and_stops_covering_paths() {
        let dir = Dir::new("gate-owned-release");
        register_owned("vfs-notify", &dir.0);
        assert!(!is_paused(&dir.0.join("M.bsl")));
        pause(&dir.0, Duration::from_secs(60)).unwrap();
        assert!(is_paused(&dir.0.join("M.bsl")));
        release_owned("vfs-notify", &dir.0);
        assert!(!is_paused(&dir.0.join("M.bsl")));
        resume(&dir.0).unwrap();
    }

    #[test]
    fn a_read_signature_inside_a_string_is_not_a_read() {
        let (mut found, mut defects) = (Vec::new(), Vec::new());
        scan_text_full(
            "x.rs",
            r#"fn f() { println!("std::fs::read(path) failed"); }"#,
            &mut found,
            &mut defects,
        );
        assert!(found.is_empty() && defects.is_empty(), "{found:?} {defects:?}");
        let two = "// gate-exempt: our own cache file\n\
                   fn f() { println!(\"std::fs::read(path) failed\"); }\n";
        let (mut found, mut defects) = (Vec::new(), Vec::new());
        scan_text_full("x.rs", two, &mut found, &mut defects);
        assert!(found.is_empty(), "{found:?}");
        assert_eq!(defects.len(), 1, "{defects:?}");
    }

    fn panic_message(payload: &(dyn std::any::Any + Send)) -> &str {
        payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| payload.downcast_ref::<&str>().copied())
            .unwrap_or("")
    }

    #[test]
    fn assert_waits_for_pause_rejects_a_reader_that_never_waits_on_the_pause() {
        let dir = Dir::new("gate-slow-reader");
        let outcome = std::panic::catch_unwind(|| {
            assert_waits_for_pause(&dir.0, || std::thread::sleep(Duration::from_millis(600)));
        });
        let payload = outcome.expect_err("work that never waits on the pause must fail the helper");
        assert!(
            panic_message(payload.as_ref()).contains("never waited on the pause"),
            "unexpected panic: {}",
            panic_message(payload.as_ref())
        );
        assert!(!is_paused(&dir.0), "the failed helper leaves no pause behind");
    }

    #[test]
    fn assert_waits_for_pause_accepts_a_gated_reader_with_a_slow_start() {
        let dir = Dir::new("gate-late-reader");
        let file = dir.0.join("a.txt");
        std::fs::write(&file, "x").unwrap();
        let outcome = std::panic::catch_unwind(|| {
            assert_waits_for_pause(&dir.0, move || {
                std::thread::sleep(Duration::from_millis(2500));
                read(&file).unwrap()
            });
        });
        assert!(outcome.is_ok(), "a gated reader that starts late must pass the helper");
    }

    #[test]
    fn assert_waits_for_pause_keeps_the_gate_until_the_reader_finishes() {
        let dir = Dir::new("gate-second-pause");
        let root = dir.0.clone();
        std::fs::write(root.join("a"), b"x").unwrap();
        let refused = assert_waits_for_pause(&dir.0, move || {
            wait_until_open_tree(&root, &|| false);
            std::thread::sleep(Duration::from_millis(50));
            pause(&root, Duration::from_secs(30)).unwrap();
            let refused = open_unless_paused(root.join("a")).unwrap().is_none();
            resume(&root).unwrap();
            refused
        });
        assert!(refused, "the gate stays registered while the reader finishes");
    }

    #[test]
    fn assert_waits_for_pause_failure_to_pause_keeps_existing_signal_and_registration() {
        let dir = Dir::new("gate-failed-stage");
        let existing = register_owned("watcher", &dir.0);
        write_signal(&dir, &epoch_in(60));
        let signal = signal_path(&dir.0);
        let first = STAGING_SEQ.load(Ordering::Relaxed);
        let mut staged = Vec::new();
        for offset in 0..64 {
            let path =
                signal.with_extension(format!("{}.{}.tmp", std::process::id(), first + offset));
            std::fs::create_dir(&path).unwrap();
            staged.push(path);
        }
        let outcome = std::panic::catch_unwind(|| assert_waits_for_pause(&dir.0, || ()));
        assert!(outcome.is_err(), "the failed pause must fail the helper");
        assert!(signal.exists(), "a failed pause leaves the previous signal in place");
        assert!(
            gates_for(&dir.0).iter().any(|gate| Arc::ptr_eq(gate, &existing)),
            "a failed pause leaves the existing registration in place"
        );
        for path in staged {
            let _ = std::fs::remove_dir(path);
        }
        resume(&dir.0).unwrap();
        release_owned("watcher", &dir.0);
    }

    #[test]
    fn nested_pause_wait_keeps_the_outer_thread_awaited() {
        let dir = Dir::new("gate-nested-wait");
        let gate = register_gate(PauseGate::with_ttl(&dir.0, Duration::ZERO));
        pause(&dir.0, Duration::from_secs(30)).unwrap();
        let calls = std::cell::Cell::new(0);
        let seen = std::cell::Cell::new(false);
        let outcome = wait_until_open(&dir.0, &|| {
            calls.set(calls.get() + 1);
            match calls.get() {
                1 => false,
                2 => {
                    let once = std::cell::Cell::new(false);
                    assert_eq!(
                        wait_until_open_tree(&dir.0, &|| once.replace(true)),
                        Wait::Cancelled
                    );
                    false
                }
                _ => {
                    seen.set(gate.is_awaited_by(std::thread::current().id()));
                    true
                }
            }
        });
        resume(&dir.0).unwrap();
        unregister(&dir.0);
        assert_eq!(outcome, Wait::Cancelled);
        assert!(seen.get(), "the outer wait stays recorded after the nested wait ends");
    }

    #[test]
    fn assert_waits_for_pause_rejects_a_reader_while_another_thread_waits() {
        let dir = Dir::new("gate-foreign-waiter");
        let root = dir.0.clone();
        let other = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !is_paused(&root) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            if is_paused(&root) {
                wait_until_open(&root, &|| false)
            } else {
                Wait::Open
            }
        });
        let other_id = other.thread().id();
        let helper_root = dir.0.clone();
        let helper = std::thread::spawn(move || {
            std::panic::catch_unwind(|| {
                assert_waits_for_pause(&helper_root, || {
                    std::thread::sleep(Duration::from_millis(600));
                });
            })
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while !gates_for(&dir.0).iter().any(|gate| gate.is_awaited_by(other_id))
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        let outcome = helper.join().expect("helper thread");
        let payload = outcome.expect_err("a foreign waiter must not vouch for the reader");
        assert!(
            panic_message(payload.as_ref()).contains("never waited on the pause"),
            "unexpected panic: {}",
            panic_message(payload.as_ref())
        );
        other.join().unwrap();
    }

    #[test]
    fn wait_until_open_tree_tracks_the_gate_that_holds_the_current_wait() {
        let d = Dir::new("gate-handoff");
        let nested = d.0.join("src");
        std::fs::create_dir(&nested).unwrap();
        let outer = register_gate(PauseGate::with_ttl(&d.0, Duration::ZERO));
        pause(&d.0, Duration::from_secs(30)).unwrap();
        let current = std::thread::current().id();
        let calls = std::cell::Cell::new(0);
        let outcome = wait_until_open_tree(&d.0, &|| {
            calls.set(calls.get() + 1);
            match calls.get() {
                1 => false,
                2 => {
                    assert!(outer.is_awaited_by(current));
                    let inner = register_gate(PauseGate::with_ttl(&nested, Duration::ZERO));
                    pause(&nested, Duration::from_secs(30)).unwrap();
                    resume(&d.0).unwrap();
                    assert!(!inner.is_awaited_by(current));
                    false
                }
                3 => {
                    let inner = register_gate(PauseGate::with_ttl(&nested, Duration::ZERO));
                    assert_eq!(
                        (outer.is_awaited_by(current), inner.is_awaited_by(current)),
                        (false, true)
                    );
                    true
                }
                _ => false,
            }
        });
        assert_eq!(outcome, Wait::Cancelled);
        resume(&nested).unwrap();
        unregister(&nested);
        unregister(&d.0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn assert_waits_for_pause_rejects_a_read_before_the_gated_operation() {
        let dir = Dir::new("gate-raw-read");
        let file = dir.0.join("a.txt");
        std::fs::write(&file, "before").unwrap();
        let outcome = std::panic::catch_unwind(|| {
            assert_waits_for_pause(&dir.0, move || {
                let first = std::fs::read(&file).unwrap();
                let _ = read(&file).unwrap();
                first
            })
        });
        assert!(outcome.is_err(), "a raw read under the pause must fail the helper");
    }

    #[test]
    fn a_test_module_name_elsewhere_does_not_hide_production_files() {
        let dir = Dir::new("gate-module-paths");
        std::fs::create_dir_all(dir.0.join("a")).unwrap();
        std::fs::create_dir_all(dir.0.join("b")).unwrap();
        std::fs::write(
            dir.0.join("latest.rs"),
            "pub fn load(p: &str) { let _ = std::fs::read(p); }\n",
        )
        .unwrap();
        std::fs::write(dir.0.join("a/mod.rs"), "#[cfg(test)]\nmod helper;\n").unwrap();
        std::fs::write(dir.0.join("a/helper.rs"), "").unwrap();
        std::fs::write(
            dir.0.join("b/helper.rs"),
            "pub fn load(p: &str) { let _ = std::fs::read(p); }\n",
        )
        .unwrap();
        let found = unmarked_raw_reads(&dir.0, &[]);
        assert_eq!(found.len(), 2, "{found:?}");
    }

    #[test]
    fn an_imported_read_is_found_through_a_module_boundary() {
        let dir = Dir::new("gate-cross-module-import");
        std::fs::write(dir.0.join("lib.rs"), "use std::fs::read as load;\nmod child;\n").unwrap();
        std::fs::write(dir.0.join("child.rs"), "pub fn f(p: &str) { let _ = super::load(p); }\n")
            .unwrap();
        let found = unmarked_raw_reads(&dir.0, &[]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("child.rs:"), "{found:?}");
    }

    #[test]
    fn a_read_reexported_by_a_plain_module_path_is_detected() {
        let dir = Dir::new("gate-reexport");
        std::fs::write(dir.0.join("io.rs"), "pub use std::fs::read as load;\n").unwrap();
        std::fs::write(dir.0.join("lib.rs"), "mod io; pub fn f(p:&str){let _=io::load(p);}\n")
            .unwrap();
        let found = unmarked_raw_reads(&dir.0, &[]);
        assert_eq!(found.len(), 1, "{found:?}");
    }

    #[test]
    fn a_local_module_reexport_imported_without_prefix_is_detected() {
        let dir = Dir::new("gate-local-use");
        std::fs::write(dir.0.join("io.rs"), "pub use std::fs::read as load;\n").unwrap();
        std::fs::write(
            dir.0.join("lib.rs"),
            "mod io; use io::load; pub fn f(p:&str){let _=load(p);}\n",
        )
        .unwrap();
        assert_eq!(unmarked_raw_reads(&dir.0, &[]).len(), 1);
        let dir2 = Dir::new("gate-local-glob");
        std::fs::write(dir2.0.join("io.rs"), "pub use std::fs::read as load;\n").unwrap();
        std::fs::write(
            dir2.0.join("lib.rs"),
            "mod io; use io::*; pub fn f(p:&str){let _=load(p);}\n",
        )
        .unwrap();
        assert_eq!(unmarked_raw_reads(&dir2.0, &[]).len(), 1);
        let dir3 = Dir::new("gate-self-use");
        std::fs::write(dir3.0.join("io.rs"), "pub use std::fs::read as load;\n").unwrap();
        std::fs::write(
            dir3.0.join("lib.rs"),
            "mod io; use self::io::load as fetch; pub fn f(p:&str){let _=fetch(p);}\n",
        )
        .unwrap();
        assert_eq!(unmarked_raw_reads(&dir3.0, &[]).len(), 1);
        let dir4 = Dir::new("gate-inline-export");
        std::fs::write(
            dir4.0.join("lib.rs"),
            "mod io { pub use std::fs::read as load; }\npub fn f(p:&str){let _=io::load(p);}\n",
        )
        .unwrap();
        assert_eq!(unmarked_raw_reads(&dir4.0, &[]).len(), 1);
        let dir5 = Dir::new("gate-type-alias");
        std::fs::write(
            dir5.0.join("lib.rs"),
            "type Input = std::fs::File;\npub fn load(p: &str) -> std::io::Result<Input> { Input::open(p) }\n",
        )
        .unwrap();
        assert_eq!(unmarked_raw_reads(&dir5.0, &[]).len(), 1);
        let dir6 = Dir::new("gate-read-gate-alias");
        std::fs::write(
            dir6.0.join("lib.rs"),
            "fn a(p:&str){ use std::fs::read;\n// gate-exempt: our private cache file\nlet _=read(p); }\nfn b(p:&str){let _=stdx::read_gate::read(p);}\n",
        )
        .unwrap();
        assert_eq!(unmarked_raw_reads(&dir6.0, &[]), Vec::<String>::new());
    }

    #[test]
    fn a_glob_import_from_the_parent_brings_the_read_alias_into_the_child() {
        let dir = Dir::new("gate-glob-child");
        std::fs::write(dir.0.join("lib.rs"), "use std::fs::read as load; mod child;\n").unwrap();
        std::fs::write(dir.0.join("child.rs"), "use super::*;\npub fn f(p:&str){let _=load(p);}\n")
            .unwrap();
        let found = unmarked_raw_reads(&dir.0, &[]);
        assert_eq!(found.len(), 1, "{found:?}");
    }

    #[test]
    fn cross_file_renamed_file_and_fs_aliases_are_detected() {
        let dir = Dir::new("gate-cross-file-alias");
        std::fs::write(dir.0.join("lib.rs"), "use std::fs::File as Raw; mod child;\n").unwrap();
        std::fs::write(
            dir.0.join("child.rs"),
            "pub fn f(p: &str) { let _ = super::Raw::open(p); }\n",
        )
        .unwrap();
        let found = unmarked_raw_reads(&dir.0, &[]);
        assert_eq!(found.len(), 1, "{found:?}");
        let dir2 = Dir::new("gate-cross-file-fs");
        std::fs::write(dir2.0.join("lib.rs"), "use std::fs as disk; mod child;\n").unwrap();
        std::fs::write(
            dir2.0.join("child.rs"),
            "pub fn f(p: &str) { let _ = super::disk::read(p); }\n",
        )
        .unwrap();
        let found2 = unmarked_raw_reads(&dir2.0, &[]);
        assert_eq!(found2.len(), 1, "{found2:?}");
    }

    #[test]
    fn nested_inline_test_modules_do_not_hide_a_production_module_of_the_same_name() {
        let dir = Dir::new("gate-inline-modules");
        std::fs::create_dir_all(dir.0.join("tests")).unwrap();
        std::fs::write(
            dir.0.join("lib.rs"),
            "mod io;\n#[cfg(test)]\nmod tests {\n    #[cfg(test)]\n    mod io;\n}\n",
        )
        .unwrap();
        std::fs::write(dir.0.join("io.rs"), "pub fn f(p: &str) { let _ = std::fs::read(p); }\n")
            .unwrap();
        std::fs::write(dir.0.join("tests/io.rs"), "").unwrap();
        let found = unmarked_raw_reads(&dir.0, &[]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("io.rs:"), "{found:?}");
    }

    #[test]
    fn the_gated_readers_wait_and_then_read_and_unpaused_they_just_read() {
        let dir = Dir::new("gate-readers");
        register_gate(PauseGate::with_ttl(&dir.0, Duration::ZERO));
        let file = dir.0.join("a.txt");
        std::fs::write(&file, "hello").unwrap();
        // Control: no pause, no wait.
        let started = Instant::now();
        assert_eq!(read_to_string(&file).unwrap(), "hello");
        if cfg!(timing_contract) {
            assert!(started.elapsed() < Duration::from_secs(1));
        }

        write_signal(&dir, &epoch_in(3600));
        let root = dir.0.clone();
        let lifter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            resume(&root).unwrap();
        });
        let started = Instant::now();
        assert_eq!(read(&file).unwrap(), b"hello");
        assert!(started.elapsed() >= Duration::from_millis(200), "the read waited out the pause");
        lifter.join().unwrap();
        assert!(open(&file).is_ok());
        unregister(&dir.0);
    }

    #[test]
    fn the_scan_finds_raw_reads_unless_marked_or_gated_or_in_tests() {
        let mut found = Vec::new();
        let text = "fn a() { std::fs::read_to_string(p); }\n\
                    // gate-exempt: a cache file\nfn b() { std::fs::read(p); }\n\
                    fn c() { stdx::read_gate::read(p); }\n\
                    // fs::read( in a comment\n\
                    fn f1() {}\nfn f2() {}\nfn f3() {}\nfn f4() {}\n\
                    fn d() { let f = File::open(p); }\n\
                    #[cfg(test)]\nmod tests {\n    fn t() { std::fs::read(p); }\n}\n";
        scan_text("x.rs", text, &mut found);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].starts_with("x.rs:1:") && found[1].starts_with("x.rs:10:"), "{found:?}");
    }

    #[test]
    fn an_exemption_covers_one_read_has_a_reason_and_is_not_left_behind() {
        let (mut found, mut defects) = (Vec::new(), Vec::new());
        let text = "// gate-exempt: our own cache file\n\
                    fn a() { std::fs::read(p); }\n\
                    fn a2() { std::fs::read_to_string(q); }\n\
                    fn b() {\n\
                    // gate-exempt: cache\n\
                    std::fs::read(r);\n\
                    // gate-exempt: this one reads nothing at all\n\
                    }\n";
        scan_text_full("x.rs", text, &mut found, &mut defects);
        // The marker shelters the first read below it and only that: the second read is
        // unmarked, though both are within four lines of the comment.
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("x.rs:3:"), "{found:?}");
        defects.sort();
        assert_eq!(defects.len(), 2, "{defects:?}");
        assert!(defects[0].contains("x.rs:5") && defects[0].contains("at least 3 words"));
        assert!(defects[1].contains("x.rs:7") && defects[1].contains("covers no raw read"));
    }

    #[test]
    fn a_platform_specific_test_module_is_test_code_too() {
        let mut found = Vec::new();
        let text = "fn prod() { std::fs::read(p); }\n\
                    #[cfg(all(test, unix))]\nmod tests {\n    fn t() { std::fs::read(p); }\n}\n";
        scan_text("x.rs", text, &mut found);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("x.rs:1:"), "{found:?}");
    }

    #[test]
    fn control_a_marked_read_with_a_real_reason_is_clean() {
        let (mut found, mut defects) = (Vec::new(), Vec::new());
        let text = "fn a() {\n    // gate-exempt: the lease file this tool writes\n    std::fs::read(p);\n}\n\
                    fn b() { std::fs::read(p); // gate-exempt: the lease file this tool writes\n}\n";
        scan_text_full("x.rs", text, &mut found, &mut defects);
        assert!(found.is_empty() && defects.is_empty(), "{found:?} {defects:?}");
    }

    #[test]
    fn a_pause_that_began_inside_the_ttl_is_still_seen_by_the_reader_after_it_opened() {
        let dir = Dir::new("gate-inflight");
        let file = dir.0.join("a.xml");
        std::fs::write(&file, "content").unwrap();
        // A gate that trusts its first answer for an hour: the cached "open" is what the old
        // pre-check would have gone by.
        register_gate(PauseGate::with_ttl(&dir.0, Duration::from_secs(3600)));
        assert!(!is_paused(&file), "primes the cache with `open`");
        // Written behind the cache's back, as a build step does it.
        write_signal(&dir, &epoch_in(3600));
        assert!(!is_paused(&file), "the stale answer still says open");

        assert_eq!(open_unless_paused(&file).unwrap().map(|_| ()), None, "caught after the open");
        assert_eq!(read_unless_paused(&file).unwrap(), None);

        let reader = {
            let file = file.clone();
            std::thread::spawn(move || read_to_string(&file).unwrap())
        };
        std::thread::sleep(Duration::from_millis(400));
        assert!(!reader.is_finished(), "the read waits instead of holding the file");
        resume(&dir.0).unwrap();
        assert_eq!(reader.join().unwrap(), "content");
        assert_eq!(read_unless_paused(&file).unwrap().as_deref(), Some(&b"content"[..]));
        unregister(&dir.0);
    }

    /// The point of giving the handle back: while the reader waits, a writer that opens the file
    /// with no sharing at all (what a dump does) gets it.
    #[cfg(windows)]
    #[test]
    fn a_reader_that_met_a_pause_after_its_open_holds_nothing_against_an_exclusive_writer() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = Dir::new("gate-inflight-writer");
        let file = dir.0.join("Form.xml");
        std::fs::write(&file, "x").unwrap();
        register_gate(PauseGate::with_ttl(&dir.0, Duration::from_secs(3600)));
        assert!(!is_paused(&file));
        write_signal(&dir, &epoch_in(3600));
        let reader = {
            let file = file.clone();
            std::thread::spawn(move || read(&file).unwrap())
        };
        std::thread::sleep(Duration::from_millis(300));
        assert!(!reader.is_finished());
        let writer = std::fs::OpenOptions::new().write(true).share_mode(0).open(&file);
        assert!(writer.is_ok(), "the waiting reader holds no handle: {:?}", writer.err());
        drop(writer);
        resume(&dir.0).unwrap();
        assert_eq!(reader.join().unwrap(), b"x");
        unregister(&dir.0);
    }

    #[test]
    fn the_fresh_deadline_ignores_the_cache_and_without_a_gate_nothing_extra_is_asked() {
        let dir = Dir::new("gate-fresh");
        let gate = PauseGate::with_ttl(&dir.0, Duration::from_secs(3600));
        assert_eq!(gate.deadline(), None);
        write_signal(&dir, &epoch_in(60));
        assert_eq!(gate.deadline(), None, "cached");
        assert!(gate.deadline_fresh().is_some());
        // No registered root over the path: both new entries are plain reads.
        let free = Dir::new("gate-fresh-free");
        let file = free.0.join("a.txt");
        std::fs::write(&file, "z").unwrap();
        assert!(open_unless_paused(&file).unwrap().is_some());
        assert_eq!(read(&file).unwrap(), b"z");
    }

    /// Why only content reads are gated: a listing and a stat do not collide with a writer's
    /// exclusive open, a content read does. Measured here, on the one platform where it matters.
    #[cfg(windows)]
    #[test]
    fn a_listing_and_a_stat_do_not_collide_with_an_exclusive_writer_but_a_read_does() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = Dir::new("gate-sharing");
        let file = dir.0.join("Form.xml");
        std::fs::write(&file, "x").unwrap();
        // The other direction: a directory handle held open by a listing does not stop a
        // writer from taking one of its files exclusively.
        let mut listing = std::fs::read_dir(&dir.0).unwrap();
        let _writer =
            std::fs::OpenOptions::new().write(true).share_mode(0).open(&file).expect("exclusive");
        assert!(listing.next().is_some());
        assert!(std::fs::read_dir(&dir.0).unwrap().count() == 1, "a listing is fine");
        assert!(std::fs::metadata(&file).is_ok(), "a stat is fine");
        let error = std::fs::read(&file).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(32), "a read hits the sharing violation: {error}");
    }

    #[test]
    fn nested_thread_cancel_survives_inner_unwind_and_non_lifo_drop() {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&stop);
        let outer = with_thread_cancel(move || flag.load(Ordering::SeqCst));
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _inner = with_thread_cancel(|| -> bool { panic!("simulated salsa cancel") });
            let _ = cancel_requested();
        }));
        assert!(caught.is_err());
        assert!(!cancel_requested());
        stop.store(true, Ordering::SeqCst);
        assert!(cancel_requested(), "outer hook must survive inner hook unwind");

        // Non-LIFO drop removes only its own registration.
        let inner = with_thread_cancel(|| false);
        drop(outer);
        assert!(!cancel_requested(), "dropping outer must clear its own hook");
        drop(inner);
        assert!(!cancel_requested());

        // Reentrant drop from inside a hook must not revive the removed guard.
        let slot = std::rc::Rc::new(std::cell::Cell::new(None));
        let other = std::rc::Rc::clone(&slot);
        let a = with_thread_cancel(move || {
            drop(other.take());
            false
        });
        slot.set(Some(with_thread_cancel(|| true)));
        let _ = cancel_requested();
        drop(a);
        assert!(!cancel_requested());

        // Dropping a guard whose closure captures another guard must not re-borrow TLS.
        let slot = std::rc::Rc::new(std::cell::Cell::new(None));
        let captured = std::rc::Rc::clone(&slot);
        let outer = with_thread_cancel(move || {
            let _ = &captured;
            false
        });
        slot.set(Some(with_thread_cancel(|| true)));
        drop(slot);
        drop(outer);
        assert!(!cancel_requested());

        // A hook that re-enters read_gate on the same thread must not recurse into itself.
        let _self_reentrant = with_thread_cancel(|| {
            let _ = cancel_requested();
            false
        });
        assert!(!cancel_requested());
    }
}
