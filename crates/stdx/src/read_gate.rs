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

use std::collections::{HashMap, HashSet};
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

    pub fn is_awaited_by(&self, thread: std::thread::ThreadId) -> bool {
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
/// carries the guard test (`test_utils::read_gate::unmarked_raw_reads`) goes through here or through `vfs-notify`.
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

/// Current staging sequence counter used by [`pause`] for temporary filenames.
#[doc(hidden)]
pub fn staging_seq() -> u64 {
    STAGING_SEQ.load(Ordering::Relaxed)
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
