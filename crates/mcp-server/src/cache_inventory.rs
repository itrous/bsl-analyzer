//! Reading the workspace cache family, and removing entries from it on an explicit request.
//!
//! The automatic sweep in [`crate::cache`] judges only what it can prove: a directory whose
//! recorded tree is gone. Two digests of one tree that still exists prove nothing about which is
//! current, so a superseded digest - the scope changes whenever the extension topology or the
//! exclusions do - stays forever and nothing evicts it. That caution is deliberate and is not
//! relaxed here. What is added is a way for a person to see the whole family and remove from it
//! on purpose, where a wrong guess costs a rebuild rather than silence.
//!
//! The reported sweep verdict calls [`crate::cache::is_abandoned`] itself rather than restating
//! its rule, so the two cannot drift. Selection for removal is a separate, broader rule: see
//! [`select`].

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::cache::{
    forget_registration, is_abandoned, tree_is_gone, LEASE_FILE, SCOPE_REGISTRATION_SUFFIX,
    SCOPE_REGISTRATION_TTL, SWEEP_ENTRY_LIMIT, SWEPT_DIR_PREFIX, WORKSPACE_MARKER_FILE,
};
use crate::workspace_lease::{inspect_lease_dir, LeaseSnapshot};

/// A directory written more recently than this is never removed, whatever else it looks like.
///
/// `ensure` creates the directory before a lease exists inside it, so a run that is starting up
/// is indistinguishable from a directory with no identity at all. The lease's own staleness
/// window is 60 s; this leaves an order of magnitude of margin, and a directory that is really
/// dead crosses the threshold by itself within the hour.
pub const MIN_AGE_BEFORE_REMOVAL: Duration = Duration::from_secs(10 * 60);

/// What the lease record in a cache directory says to an outside reader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseState {
    /// The owner restamped inside the staleness window: something is writing here now.
    Live,
    /// The owner stopped reporting. `workspace` is the tree it served, when the record names one
    /// (a record written by an older program does not).
    Stale { workspace: Option<PathBuf> },
    /// No record, or one that will not read or parse.
    Absent,
}

impl LeaseState {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Stale { .. } => "stale",
            Self::Absent => "absent",
        }
    }
}

/// Whether a recorded tree can be shown to exist. An unanswerable check - access denied, or a
/// volume that is not attached - is `Unknown`, never `Gone`: absence has to be proven.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeExistence {
    Present,
    Gone,
    Unknown,
}

impl TreeExistence {
    pub fn label(self) -> &'static str {
        match self {
            Self::Present => "present",
            Self::Gone => "gone",
            Self::Unknown => "unknown",
        }
    }

    fn of(tree: &Path) -> Self {
        // A relative recorded path is resolved against whatever directory the command runs in,
        // which proves nothing about the tree the cache serves.
        if tree.is_relative() {
            return Self::Unknown;
        }
        if tree_is_gone(tree) {
            Self::Gone
        } else if matches!(tree.try_exists(), Ok(true)) {
            Self::Present
        } else {
            Self::Unknown
        }
    }
}

/// Why an entry would be removed. Each variant is the sentence its removal line carries, so a
/// person reading the plan never has to infer the rule that picked the directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PruneReason {
    /// The marker, or the lease, names a tree and that tree is provably gone.
    WorkspaceGone,
    /// Nothing inside records which workspace it serves, and no writer holds it. This is the
    /// case the automatic sweep refuses to judge.
    Unidentified,
    /// A `.swept-` name an interrupted automatic sweep claimed and did not finish.
    SweepLeftover,
    /// The workspace exists and another digest of it is registered by a live backend, while
    /// nobody has registered this one, nothing holds its lease, and nothing has written to it,
    /// for [`SCOPE_REGISTRATION_TTL`]. The cache of a previous digest of a tree still in use.
    Superseded,
    /// Named on the command line, which is the only thing that overrides a tree that still
    /// exists.
    NamedExplicitly,
    /// Named on the command line, but its recorded identity cannot be read or decoded: the
    /// reason says so rather than claiming nothing is recorded.
    NamedIdentityUnreadable,
}

impl PruneReason {
    pub fn explain(self) -> &'static str {
        match self {
            Self::WorkspaceGone => "the workspace it was built for no longer exists",
            Self::Unidentified => "nothing in it records which workspace it serves",
            Self::SweepLeftover => "leftover of an interrupted automatic sweep",
            Self::Superseded => {
                "its workspace is registered under another live digest, and nobody has registered \
                 this one or written to it for 7 days"
            }
            Self::NamedExplicitly => "named on the command line with --dir",
            Self::NamedIdentityUnreadable => {
                "it records a workspace that could not be read or decoded, and was named with \
                 --dir"
            }
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::WorkspaceGone => "workspace-gone",
            Self::Unidentified => "unidentified",
            Self::SweepLeftover => "sweep-leftover",
            Self::Superseded => "superseded",
            Self::NamedExplicitly => "named",
            Self::NamedIdentityUnreadable => "named-identity-unreadable",
        }
    }
}

/// Why an entry is kept. Printed as prominently as a removal: a refusal must never be silence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepReason {
    /// A fresh lease: a process is writing here.
    LiveWriter,
    /// A backend registered this digest as a scope it serves within the last 7 days. Several
    /// builds of one workspace legitimately coexist, each under its own digest, so a live
    /// registration protects its directory even when another digest of the tree is also live.
    RegisteredScope,
    /// The recorded tree still exists. This may be the cache that tree uses now, and nothing in
    /// the directory says whether it is - the very ambiguity the automatic sweep refuses.
    WorkspacePresent,
    /// The existence check could not answer: an unattached volume, or a path we may not read.
    WorkspaceUnknown,
    /// Younger than [`MIN_AGE_BEFORE_REMOVAL`]: a run may be starting up in it.
    WrittenRecently,
    /// No readable timestamp, or one in the future: the age cannot be established, which is
    /// not evidence that nothing is using the directory.
    AgeUnknown,
    /// The directory records an identity that could not be read or decoded. That is not the
    /// same as recording none: the automatic sweep keeps such a directory because it cannot
    /// prove the tree gone, so removal needs a person to name it.
    IdentityUnreadable,
    /// `--dir` was given and this entry was not among the names.
    NotNamed,
}

impl KeepReason {
    pub fn explain(self) -> &'static str {
        match self {
            Self::LiveWriter => "a live writer holds its lease",
            Self::RegisteredScope => {
                "a backend registered this digest as a scope it serves within the last 7 days; \
                 name it with --dir to remove it anyway"
            }
            Self::WorkspacePresent => {
                "the workspace it records still exists, and nothing proves whether this is the \
                 cache that workspace uses now; name it with --dir to remove it anyway"
            }
            Self::WorkspaceUnknown => {
                "the workspace it records could not be checked (unattached volume, or no access); \
                 name it with --dir to remove it anyway"
            }
            Self::WrittenRecently => "written too recently: a run may be starting up in it",
            Self::AgeUnknown => {
                "its last write could not be established (no readable timestamp, or one in \
                 the future); name it with --dir to remove it anyway"
            }
            Self::IdentityUnreadable => {
                "it records a workspace that could not be read or decoded; name it with \
                 --dir to remove it anyway"
            }
            Self::NotNamed => "not among the directories named with --dir",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::LiveWriter => "live-writer",
            Self::RegisteredScope => "registered-scope",
            Self::WorkspacePresent => "workspace-present",
            Self::WorkspaceUnknown => "workspace-unknown",
            Self::WrittenRecently => "written-recently",
            Self::AgeUnknown => "age-unknown",
            Self::IdentityUnreadable => "identity-unreadable",
            Self::NotNamed => "not-named",
        }
    }
}

/// What `cache prune` would do with one entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selection {
    Prune(PruneReason),
    Keep(KeepReason),
}

impl Selection {
    pub fn prune_reason(self) -> Option<PruneReason> {
        match self {
            Self::Prune(reason) => Some(reason),
            Self::Keep(_) => None,
        }
    }

    /// The reason either way, for an output that shows every entry on one footing.
    pub fn explain(self) -> &'static str {
        match self {
            Self::Prune(reason) => reason.explain(),
            Self::Keep(reason) => reason.explain(),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Prune(reason) => reason.label(),
            Self::Keep(reason) => reason.label(),
        }
    }
}

/// One directory of the family, with everything knowable about it from the outside.
#[derive(Debug, Clone)]
pub struct CacheEntry {
    pub path: PathBuf,
    /// Directory name: the scope digest, or a `.swept-` claim left by an interrupted sweep.
    pub name: String,
    pub size_bytes: u64,
    pub files: u64,
    /// Newest modification time found anywhere inside, or of the directory itself when empty.
    pub modified: Option<SystemTime>,
    /// Content of the `workspace.path` marker, when it has one that decodes.
    pub marker: Option<PathBuf>,
    /// Existence of the tree named by the marker, or by the lease when there is no marker.
    /// `None` when no source names a tree at all.
    pub tree: Option<TreeExistence>,
    pub lease: LeaseState,
    /// Whether the automatic sweep would remove this directory on its own: its own predicate
    /// for an ordinary directory, and unconditionally for a `.swept-` claim, which the sweep
    /// finishes before it asks anything about the contents.
    pub sweep_would_remove: bool,
    pub selection: Selection,
    /// The moment the inventory judged this entry; removal re-applies the selection rule at
    /// the same moment against fresh registrations.
    plan_now: SystemTime,
    /// Whether the walk that produced `modified` saw every entry and timestamp.
    measure_complete: bool,
}

impl CacheEntry {
    /// The tree this entry is about, from whichever source names one.
    pub fn workspace(&self) -> Option<&Path> {
        match (&self.marker, &self.lease) {
            (Some(marker), _) => Some(marker),
            (None, LeaseState::Stale { workspace: Some(tree) }) => Some(tree),
            _ => None,
        }
    }
}

/// The family as a whole.
#[derive(Debug, Clone)]
pub struct FamilyInventory {
    pub family: PathBuf,
    /// Largest first, then by name: the directories worth acting on come first.
    pub entries: Vec<CacheEntry>,
    /// The family held more than [`SWEEP_ENTRY_LIMIT`] directories and the listing stops there,
    /// as the automatic sweep's does.
    pub truncated: bool,
    /// Names passed with `--dir` that the family does not hold. Reported rather than ignored: a
    /// typo must not read as "nothing to do".
    pub unknown_names: Vec<String>,
}

impl FamilyInventory {
    pub fn total_size(&self) -> u64 {
        self.entries.iter().map(|entry| entry.size_bytes).sum()
    }

    pub fn selected(&self) -> impl Iterator<Item = (&CacheEntry, PruneReason)> {
        self.entries
            .iter()
            .filter_map(|entry| entry.selection.prune_reason().map(|reason| (entry, reason)))
    }

    pub fn reclaimable(&self) -> u64 {
        self.selected().map(|(entry, _)| entry.size_bytes).sum()
    }
}

/// Read every directory of `family`.
///
/// `named` restricts selection to those directory names, and is also the only thing that allows
/// an entry whose tree still exists to be chosen.
///
/// A single unreadable entry never fails the read: it is reported with the size it was measured
/// to and is still classified, because the files that identify a directory may be readable when
/// its contents are not.
pub fn read_family(
    family: &Path,
    named: &[String],
    now: SystemTime,
) -> io::Result<FamilyInventory> {
    let read = std::fs::read_dir(family).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("cannot read the workspace cache family {}: {error}", family.display()),
        )
    })?;
    let registrations = read_registrations(family);
    let mut entries = Vec::new();
    let mut truncated = false;
    for entry in read.flatten() {
        if entries.len() >= SWEEP_ENTRY_LIMIT {
            truncated = true;
            break;
        }
        // `file_type` does not follow symlinks, so a link is skipped rather than descended into.
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        entries.push(describe(&entry.path(), named, now, &registrations));
    }
    entries.sort_by(|a, b| b.size_bytes.cmp(&a.size_bytes).then_with(|| a.name.cmp(&b.name)));
    let unknown_names = named
        .iter()
        .filter(|wanted| !entries.iter().any(|entry| entry.name == **wanted))
        .cloned()
        .collect();
    Ok(FamilyInventory { family: family.to_path_buf(), entries, truncated, unknown_names })
}

/// What the backends that started in this family said about the scopes they serve:
/// digest -> (workspace, epoch seconds of the latest start).
pub(crate) type Registrations = HashMap<String, (PathBuf, u64)>;

pub(crate) fn try_read_registrations(family: &Path) -> io::Result<Registrations> {
    let mut found = Registrations::new();
    let read = std::fs::read_dir(family)?;
    for entry in read {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(digest) = name.strip_suffix(SCOPE_REGISTRATION_SUFFIX) else { continue };
        let digest_is_directory =
            family.join(digest).symlink_metadata().is_ok_and(|metadata| metadata.is_dir());
        let Ok(kind) = entry.file_type() else {
            // A broken registration still protects its own digest from supersession.
            if digest_is_directory {
                found.insert(digest.to_owned(), (PathBuf::new(), u64::MAX));
            }
            continue;
        };
        if !kind.is_file() {
            // A non-regular entry at `<digest>.scope` is still a registration for its
            // own digest; a broken one protects that digest from supersession.
            if digest_is_directory {
                found.insert(digest.to_owned(), (PathBuf::new(), u64::MAX));
            }
            continue;
        }
        // An orphaned file naming a digest whose directory is gone proves nothing about which
        // digest of the tree is current: never let it justify removing a neighbour. A symlink
        // standing where the directory used to be is not a directory either.
        if !digest_is_directory {
            continue;
        }
        // A broken registration protects its own digest but cannot prove another one current:
        // an empty workspace with a far-future timestamp is kept live and never supersedes.
        let broken = (PathBuf::new(), u64::MAX);
        // gate-exempt: cache family bookkeeping, not a configuration source
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            found.insert(digest.to_owned(), broken);
            continue;
        };
        let Some((secs, workspace)) = text.split_once('\n') else {
            found.insert(digest.to_owned(), broken);
            continue;
        };
        let Ok(secs) = secs.trim().parse::<u64>() else {
            found.insert(digest.to_owned(), broken);
            continue;
        };
        if workspace.is_empty() {
            found.insert(digest.to_owned(), broken);
            continue;
        }
        found.insert(digest.to_owned(), (PathBuf::from(workspace), secs));
    }
    Ok(found)
}

/// Best-effort view of the registrations for reports and selection rules where a missing
/// entry only means a directory is kept. Safety checks that remove on an empty map use
/// [`try_read_registrations`] and treat a read error as protecting the directory.
pub(crate) fn read_registrations(family: &Path) -> Registrations {
    try_read_registrations(family).unwrap_or_default()
}

/// Where a directory stands against the registrations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    /// A backend started under this digest within the registration window.
    Registered,
    /// Not registered, the workspace is registered under another live digest, and nothing has
    /// written here for as long as a registration lives.
    Superseded,
    /// Neither: no registration exists for the workspace (a program that never registers wrote
    /// it, or nobody has started since), so nothing says which digest is current.
    Unknown,
}

/// The rule by which a directory of a living tree is provably not the current one, shared by
/// `cache prune` (as `Superseded`) and the automatic sweep so the two cannot drift: the tree is
/// there, nobody holds the lease, its identity reads, and [`standing`] found it superseded.
fn supersedes_by_rule(
    lease: &LeaseState,
    tree: Option<TreeExistence>,
    scope: Standing,
    identity_unreadable: bool,
) -> bool {
    *lease != LeaseState::Live
        && !identity_unreadable
        && tree == Some(TreeExistence::Present)
        && scope == Standing::Superseded
}

/// Whether the automatic sweep may remove `dir` as a superseded digest of a living tree.
/// Reads only what the rule needs, cheapest first: a family with no registration cannot
/// supersede anything, and nothing is measured for a directory that fails an earlier check.
pub(crate) fn sweep_supersedes(dir: &Path, now: SystemTime, registrations: &Registrations) -> bool {
    if registrations.is_empty() {
        return false;
    }
    let name = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
    if name.starts_with(SWEPT_DIR_PREFIX) {
        return false;
    }
    let lease = lease_state(dir);
    if lease == LeaseState::Live {
        return false;
    }
    let marker = read_marker(dir);
    let named_tree = marker.clone().or_else(|| match &lease {
        LeaseState::Stale { workspace } => workspace.clone(),
        _ => None,
    });
    let identity_unreadable = named_tree.is_none()
        && (dir.join(WORKSPACE_MARKER_FILE).exists()
            || (dir.join(LEASE_FILE).exists() && matches!(&lease, LeaseState::Absent)));
    let tree = named_tree.as_deref().map(TreeExistence::of);
    if tree != Some(TreeExistence::Present) {
        return false;
    }
    let (_, _, modified, complete) = measure(dir);
    let scope = standing(&name, named_tree.as_deref(), modified, now, complete, registrations);
    supersedes_by_rule(&lease, tree, scope, identity_unreadable)
}

fn registration_is_live(registered_secs: u64, now: SystemTime) -> bool {
    let now_secs = now.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs());
    // A registration dated in the future is not evidence of anything: it counts as live, the
    // side on which a directory is kept.
    now_secs.saturating_sub(registered_secs) < SCOPE_REGISTRATION_TTL.as_secs()
}

/// Whether a registration proves a backend started within the window, with a timestamp that is
/// not in the future: only this can justify removing another digest of the same tree.
fn registration_proves_live_start(registered_secs: u64, now: SystemTime) -> bool {
    let now_secs = now.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs());
    registered_secs <= now_secs && now_secs - registered_secs < SCOPE_REGISTRATION_TTL.as_secs()
}

fn standing(
    name: &str,
    workspace: Option<&Path>,
    modified: Option<SystemTime>,
    now: SystemTime,
    measure_complete: bool,
    registrations: &Registrations,
) -> Standing {
    if registrations.get(name).is_some_and(|(_, secs)| registration_is_live(*secs, now)) {
        return Standing::Registered;
    }
    let Some(workspace) = workspace else { return Standing::Unknown };
    let unwritten = measure_complete
        && modified
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= SCOPE_REGISTRATION_TTL);
    let another_is_current = registrations.iter().any(|(digest, (tree, secs))| {
        digest != name && tree == workspace && registration_proves_live_start(*secs, now)
    });
    if unwritten && another_is_current {
        Standing::Superseded
    } else {
        Standing::Unknown
    }
}

fn describe(
    path: &Path,
    named: &[String],
    now: SystemTime,
    registrations: &Registrations,
) -> CacheEntry {
    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let claimed = name.starts_with(SWEPT_DIR_PREFIX);
    let (size_bytes, files, modified, measure_complete) = measure(path);
    let marker = read_marker(path);
    let lease = lease_state(path);
    let named_tree = marker.clone().or_else(|| match &lease {
        LeaseState::Stale { workspace } => workspace.clone(),
        _ => None,
    });
    let tree = named_tree.as_deref().map(TreeExistence::of);
    // An identity the program can name but not read is treated as unknown, not as absent: the
    // automatic sweep keeps such a directory (`marked_tree_is_gone` proves nothing on a read
    // error or a non-UTF-8 marker), and removal therefore needs a person to name it.
    let identity_unreadable = named_tree.is_none()
        && (path.join(WORKSPACE_MARKER_FILE).exists()
            || (path.join(LEASE_FILE).exists() && matches!(&lease, LeaseState::Absent)));
    let age = age_at(modified, now);
    let scope = standing(
        &name,
        marker.as_deref().or(match &lease {
            LeaseState::Stale { workspace } => workspace.as_deref(),
            _ => None,
        }),
        modified,
        now,
        measure_complete,
        registrations,
    );
    let selection = select(claimed, &lease, tree, age, identity_unreadable, scope, &name, named);
    let sweep_would_remove = claimed
        || is_abandoned(path)
        || supersedes_by_rule(&lease, tree, scope, identity_unreadable);
    CacheEntry {
        path: path.to_path_buf(),
        name: name.clone(),
        size_bytes,
        files,
        modified,
        marker,
        tree,
        lease,
        sweep_would_remove,
        selection,
        plan_now: now,
        measure_complete,
    }
}

/// Whether a digest has a live scope registration at `now` among `registrations`.
pub(crate) fn digest_is_live_in(
    registrations: &Registrations,
    name: &str,
    now: SystemTime,
) -> bool {
    registrations.get(name).is_some_and(|(_, secs)| registration_is_live(*secs, now))
}

fn lease_state(path: &Path) -> LeaseState {
    match inspect_lease_dir(path) {
        LeaseSnapshot::Fresh => LeaseState::Live,
        LeaseSnapshot::Stale { workspace } => LeaseState::Stale { workspace },
        LeaseSnapshot::Unreadable => LeaseState::Absent,
    }
}

/// An age that cannot be established is refused like a fresh one: a missing timestamp, or one
/// in the future, says nothing about whether a run is using the directory. `--dir` remains the
/// way through.
fn age_at(modified: Option<SystemTime>, now: SystemTime) -> Age {
    match modified.map(|modified| now.duration_since(modified)) {
        Some(Ok(age)) if age >= MIN_AGE_BEFORE_REMOVAL => Age::Old,
        Some(Ok(_)) => Age::Young,
        _ => Age::Unknown,
    }
}

/// How old a directory is, as far as its timestamps can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Age {
    Old,
    Young,
    Unknown,
}

/// The selection rule, in the order its refusals have to apply.
///
/// A live writer and a too-young directory are refused before anything else is weighed, and
/// `--dir` does not override either: both mean something may be using the directory right now,
/// and neither is a judgement about which digest is current. Past them, a tree that is provably
/// gone and a directory that names no tree at all are both removable - the second is exactly
/// what the automatic sweep cannot decide, and what this command exists for. A tree that still
/// exists, one whose existence cannot be checked, an identity that cannot be read, and a
/// directory whose age cannot be measured are kept unless named by hand: each is an ambiguity a
/// person can resolve and the tool cannot.
// Every fact the selection rule refuses on is an explicit argument: bundling them would hide
// which refusal takes precedence and let a caller pass a stale pair together.
#[allow(clippy::too_many_arguments)]
fn select(
    claimed: bool,
    lease: &LeaseState,
    tree: Option<TreeExistence>,
    age: Age,
    identity_unreadable: bool,
    scope: Standing,
    name: &str,
    named: &[String],
) -> Selection {
    // Not overridable by `--dir`: a fresh lease or a fresh write means a run may be using
    // the directory this minute, and taking it would break that run rather than reclaim
    // anything. Both clear by themselves within minutes.
    if *lease == LeaseState::Live {
        return Selection::Keep(KeepReason::LiveWriter);
    }
    if age == Age::Young {
        return Selection::Keep(KeepReason::WrittenRecently);
    }
    let was_named = named.iter().any(|wanted| wanted == name);
    if !named.is_empty() && !was_named {
        return Selection::Keep(KeepReason::NotNamed);
    }
    // An age that cannot be measured is refused by default but DOES yield to `--dir`:
    // unlike a fresh write it never resolves on its own, and refusing it outright would
    // leave the directory unreclaimable for good.
    if age == Age::Unknown && !was_named {
        return Selection::Keep(KeepReason::AgeUnknown);
    }
    if claimed {
        return Selection::Prune(PruneReason::SweepLeftover);
    }
    if identity_unreadable {
        return if was_named {
            Selection::Prune(PruneReason::NamedIdentityUnreadable)
        } else {
            Selection::Keep(KeepReason::IdentityUnreadable)
        };
    }
    match tree {
        None if was_named && scope == Standing::Registered => {
            Selection::Prune(PruneReason::NamedExplicitly)
        }
        None if scope == Standing::Registered => Selection::Keep(KeepReason::RegisteredScope),
        None => Selection::Prune(PruneReason::Unidentified),
        Some(TreeExistence::Gone) => Selection::Prune(PruneReason::WorkspaceGone),
        _ if was_named => Selection::Prune(PruneReason::NamedExplicitly),
        Some(TreeExistence::Present) => match scope {
            Standing::Registered => Selection::Keep(KeepReason::RegisteredScope),
            // Past the live-lease and unreadable-identity refusals above, this is exactly
            // `supersedes_by_rule`, which the automatic sweep applies to the same directory.
            Standing::Superseded => Selection::Prune(PruneReason::Superseded),
            Standing::Unknown => Selection::Keep(KeepReason::WorkspacePresent),
        },
        Some(TreeExistence::Unknown) if scope == Standing::Registered => {
            Selection::Keep(KeepReason::RegisteredScope)
        }
        Some(TreeExistence::Unknown) => Selection::Keep(KeepReason::WorkspaceUnknown),
    }
}

fn read_marker(dir: &Path) -> Option<PathBuf> {
    // gate-exempt: cache family bookkeeping, not a configuration source
    let bytes = std::fs::read(dir.join(WORKSPACE_MARKER_FILE)).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    (!text.is_empty()).then(|| PathBuf::from(text))
}

/// Bytes, file count, the newest modification time inside `dir`, and whether every entry
/// and timestamp could be read. Symlinks are counted as entries and never followed, so a
/// link out of the family is neither measured nor removed through it. An incomplete walk
/// cannot prove that nothing was written.
fn measure(dir: &Path) -> (u64, u64, Option<SystemTime>, bool) {
    let mut bytes = 0;
    let mut files = 0;
    let mut complete = true;
    let mut newest = match std::fs::metadata(dir).and_then(|meta| meta.modified()) {
        Ok(modified) => Some(modified),
        Err(_) => {
            complete = false;
            None
        }
    };
    for entry in walkdir::WalkDir::new(dir).follow_links(false) {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        if !meta.is_dir() {
            bytes += meta.len();
            files += 1;
        }
        match meta.modified() {
            Ok(modified) => {
                if newest.is_none_or(|current| modified > current) {
                    newest = Some(modified);
                }
            }
            Err(_) => complete = false,
        }
    }
    (bytes, files, newest, complete)
}

/// Remove one selected entry, the way the automatic sweep does: claim it by a rename first, then
/// delete the claim. A process that dies mid-removal leaves a `.swept-` name, which the next
/// sweep - or the next run of this command - finishes; a half-emptied directory under its own
/// name would no longer hold the files that identify it and would be kept forever.
///
/// Refuses an entry the read did not select, and anything that is not a direct child of
/// `family`, so neither a crafted name nor a stale plan can reach outside the family.
///
/// A plan comes from one walk of up to [`SWEEP_ENTRY_LIMIT`] directories, and a run may claim a
/// stale-looking directory or begin writing in it while that walk is still going. The two
/// refusals `--dir` never lifts are therefore re-read from the directory itself right before it
/// is claimed: a live lease or a fresh write means a run is using it now, and taking it would
/// break that run rather than reclaim anything.
pub fn remove_entry(family: &Path, entry: &CacheEntry) -> io::Result<()> {
    if entry.selection.prune_reason().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} was not selected for removal: {}", entry.name, entry.selection.explain()),
        ));
    }
    if entry.path.parent() != Some(family) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} is not a direct child of the cache family {}",
                entry.path.display(),
                family.display()
            ),
        ));
    }
    refuse_if_in_use(family, entry)?;
    let digest = entry.name.strip_prefix(crate::cache::SWEPT_DIR_PREFIX).unwrap_or(&entry.name);
    let lock_path = crate::cache::digest_lock_path(family, digest);
    let _lock = match crate::workspace_lease::ExclusiveFileLock::try_acquire(&lock_path) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is being registered or removed concurrently", entry.name),
            ))
        }
        Err(error) => {
            return Err(io::Error::other(format!(
                "cannot lock {} for removal: {error}",
                entry.name
            )))
        }
    };
    // Re-check under the digest lock: a backend that registered after the first check either
    // finished before this lock was taken (and is seen now) or cannot write its registration
    // until this removal is over.
    refuse_if_in_use(family, entry)?;
    let claimed = if entry.name.starts_with(SWEPT_DIR_PREFIX) {
        entry.path.clone()
    } else {
        let claimed = family.join(format!("{SWEPT_DIR_PREFIX}{}", entry.name));
        // A previously interrupted removal of the same name can have left its claim behind;
        // the claim is that same directory by construction, so finishing it is the way through
        // the name collision instead of failing the rename for good.
        if claimed.exists() {
            std::fs::remove_dir_all(&claimed)?;
        }
        std::fs::rename(&entry.path, &claimed)?;
        claimed
    };
    std::fs::remove_dir_all(&claimed)?;
    forget_registration(family, &entry.name);
    Ok(())
}

/// Re-read the two conditions the plan cannot be trusted for: a directory that was stale when
/// the family was read can be claimed by a starting run, or written into, before its turn to be
/// removed comes. The newest write is compared with the one the plan recorded, so the check
/// needs no second clock reading and cannot disagree with the age the plan itself used.
fn refuse_if_in_use(family: &Path, entry: &CacheEntry) -> io::Result<()> {
    // Only the selection rules that consulted the registrations at plan time are rechecked
    // against them: a WorkspaceGone/Unidentified plan is not altered by a late registration
    // in the same way, and a named removal overrides a live registration by contract.
    let recheck_registration = matches!(
        entry.selection,
        Selection::Prune(PruneReason::Superseded) | Selection::Prune(PruneReason::Unidentified)
    );
    if recheck_registration {
        let registrations = try_read_registrations(family).map_err(|error| {
            io::Error::other(format!("cannot read scope registrations for {}: {error}", entry.name))
        })?;
        if entry.selection == Selection::Prune(PruneReason::Unidentified)
            && registrations
                .get(&entry.name)
                .is_some_and(|(_, secs)| registration_is_live(*secs, entry.plan_now))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} now has a live scope registration", entry.name),
            ));
        }
        if entry.selection == Selection::Prune(PruneReason::Superseded) {
            if registrations
                .get(&entry.name)
                .is_some_and(|(_, secs)| registration_is_live(*secs, entry.plan_now))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{} now has a live scope registration", entry.name),
                ));
            }
            let workspace = entry.marker.clone().or_else(|| match &entry.lease {
                LeaseState::Stale { workspace } => workspace.clone(),
                _ => None,
            });
            let scope = standing(
                &entry.name,
                workspace.as_deref(),
                entry.modified,
                entry.plan_now,
                entry.measure_complete,
                &registrations,
            );
            if scope != Standing::Superseded {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{} is no longer superseded by the scope registrations", entry.name),
                ));
            }
        }
    }
    if matches!(entry.selection, Selection::Prune(PruneReason::WorkspaceGone)) {
        let workspace = entry.marker.clone().or_else(|| match &entry.lease {
            LeaseState::Stale { workspace } => workspace.clone(),
            _ => None,
        });
        if !workspace.as_deref().is_some_and(crate::cache::tree_is_gone) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} workspace is no longer gone", entry.name),
            ));
        }
    }
    if lease_state(&entry.path) == LeaseState::Live {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} now holds a live writer lease", entry.name),
        ));
    }
    let (_, _, newest, complete) = measure(&entry.path);
    if !complete {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} could not be measured for removal", entry.name),
        ));
    }
    let written_since_plan = match (newest, entry.modified) {
        (Some(now), Some(when_read)) => now > when_read,
        (Some(_), None) => true,
        _ => false,
    };
    if written_since_plan {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} was written to while the plan was being made", entry.name),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    /// A family directory holding whatever the test puts in it.
    struct Family {
        dir: tempfile::TempDir,
    }

    impl Family {
        fn new() -> Self {
            Self { dir: stdx::test_temp::tempdir().unwrap() }
        }

        fn path(&self) -> &Path {
            self.dir.path()
        }

        /// A cache directory with a ten-byte database inside.
        fn entry(&self, name: &str) -> PathBuf {
            let dir = self.dir.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("bsl-graph.db"), b"0123456789").unwrap();
            dir
        }

        fn read(&self) -> FamilyInventory {
            read_family(self.path(), &[], later()).unwrap()
        }

        fn read_at(&self, now: SystemTime) -> FamilyInventory {
            read_family(self.path(), &[], now).unwrap()
        }

        fn read_named(&self, named: &[&str]) -> FamilyInventory {
            let named: Vec<String> = named.iter().map(|name| (*name).to_owned()).collect();
            read_family(self.path(), &named, later()).unwrap()
        }

        /// Every path under the family with its size: a read has to leave this identical, and
        /// a listing of names alone would not notice an emptied file.
        fn snapshot(&self) -> Vec<String> {
            let mut rows: Vec<String> = walkdir::WalkDir::new(self.path())
                .follow_links(false)
                .into_iter()
                .flatten()
                .map(|entry| {
                    let size = entry.metadata().map(|meta| meta.len()).unwrap_or_default();
                    format!("{} {size}", entry.path().display())
                })
                .collect();
            rows.sort();
            rows
        }

        fn names(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(self.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|name| !name.ends_with(crate::cache::DIGEST_LOCK_SUFFIX))
                .collect();
            names.sort();
            names
        }
    }

    /// A reading taken long after the fixture was built, so the young-directory refusal never
    /// stands in for the rule a test is about.
    ///
    /// The clock moves rather than the files: a directory's own mtime cannot be set through
    /// `std` on Windows, and `measure` reports the newest time inside the directory, its own
    /// included - so backdating the files it holds would not age it.
    fn later() -> SystemTime {
        SystemTime::now() + MIN_AGE_BEFORE_REMOVAL * 6
    }

    fn write_lease(dir: &Path, heartbeat_secs: u64, tree: Option<&Path>) {
        let mut record = serde_json::json!({
            "generation": 1, "token": 1, "pid": 1, "heartbeat_secs": heartbeat_secs,
        });
        if let Some(tree) = tree {
            record["workspace"] = tree.to_string_lossy().into_owned().into();
        }
        std::fs::write(dir.join("writer.lease"), record.to_string()).unwrap();
    }

    fn now_secs() -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
    }

    fn only(inventory: &FamilyInventory) -> &CacheEntry {
        assert_eq!(inventory.entries.len(), 1, "{:?}", inventory.entries);
        &inventory.entries[0]
    }

    #[test]
    fn a_directory_with_no_marker_and_no_lease_is_selected_though_the_sweep_keeps_it() {
        let family = Family::new();
        family.entry("a");
        let inventory = family.read();
        let entry = only(&inventory);
        assert_eq!(entry.selection, Selection::Prune(PruneReason::Unidentified));
        assert_eq!(entry.lease, LeaseState::Absent);
        assert_eq!(entry.tree, None);
        assert!(!entry.sweep_would_remove, "the automatic sweep must still refuse this one");
        assert_eq!(entry.size_bytes, 10);
        assert_eq!(entry.files, 1);
    }

    #[test]
    fn a_live_lease_is_refused() {
        let family = Family::new();
        let dir = family.entry("a");
        write_lease(&dir, now_secs(), None);
        let entry = &family.read().entries[0].clone();
        assert_eq!(entry.selection, Selection::Keep(KeepReason::LiveWriter));
        assert_eq!(entry.lease, LeaseState::Live);
    }

    #[test]
    fn a_live_lease_is_refused_even_when_named() {
        let family = Family::new();
        let dir = family.entry("a");
        write_lease(&dir, now_secs(), None);
        let inventory = family.read_named(&["a"]);
        assert_eq!(only(&inventory).selection, Selection::Keep(KeepReason::LiveWriter));
    }

    #[test]
    fn a_marker_whose_tree_still_exists_is_refused() {
        let family = Family::new();
        let tree = stdx::test_temp::tempdir().unwrap();
        let dir = family.entry("a");
        std::fs::write(dir.join("workspace.path"), tree.path().to_string_lossy().as_bytes())
            .unwrap();
        let inventory = family.read();
        let entry = only(&inventory);
        assert_eq!(entry.selection, Selection::Keep(KeepReason::WorkspacePresent));
        assert_eq!(entry.tree, Some(TreeExistence::Present));
        assert_eq!(entry.workspace(), Some(tree.path()));
    }

    #[test]
    fn a_marker_whose_tree_still_exists_is_removable_when_named() {
        let family = Family::new();
        let tree = stdx::test_temp::tempdir().unwrap();
        let dir = family.entry("a");
        std::fs::write(dir.join("workspace.path"), tree.path().to_string_lossy().as_bytes())
            .unwrap();
        let inventory = family.read_named(&["a"]);
        assert_eq!(only(&inventory).selection, Selection::Prune(PruneReason::NamedExplicitly));
    }

    #[test]
    fn a_marker_whose_tree_is_gone_is_selected() {
        let family = Family::new();
        let dir = family.entry("a");
        let gone = family.path().join("no-such-tree");
        std::fs::write(dir.join("workspace.path"), gone.to_string_lossy().as_bytes()).unwrap();
        let inventory = family.read();
        let entry = only(&inventory);
        assert_eq!(entry.selection, Selection::Prune(PruneReason::WorkspaceGone));
        assert_eq!(entry.tree, Some(TreeExistence::Gone));
        assert!(entry.sweep_would_remove, "the automatic sweep removes this one too");
    }

    #[test]
    fn a_stale_lease_naming_a_gone_tree_is_selected_without_a_marker() {
        let family = Family::new();
        let dir = family.entry("a");
        let gone = family.path().join("no-such-tree");
        write_lease(&dir, 1, Some(&gone));
        let inventory = family.read();
        let entry = only(&inventory);
        assert_eq!(entry.selection, Selection::Prune(PruneReason::WorkspaceGone));
        assert_eq!(entry.marker, None);
        assert_eq!(entry.workspace(), Some(gone.as_path()));
    }

    #[test]
    fn a_recently_written_directory_is_refused() {
        let family = Family::new();
        family.entry("a");
        // The real clock, not `later()`: the directory was created a moment ago, which is
        // exactly the state this refusal is for.
        let inventory = read_family(family.path(), &[], SystemTime::now()).unwrap();
        assert_eq!(only(&inventory).selection, Selection::Keep(KeepReason::WrittenRecently));
        // And the same directory read later is selected, so the refusal is the age and
        // nothing else.
        assert_eq!(only(&family.read()).selection, Selection::Prune(PruneReason::Unidentified));
    }

    #[test]
    fn a_directory_whose_age_cannot_be_established_is_refused() {
        let family = Family::new();
        let dir = family.entry("a");
        // A timestamp ahead of the reading: restored from an archive, or a skewed clock.
        // The age is then unknown, which is not evidence that nothing is using it.
        let ahead = later() + MIN_AGE_BEFORE_REMOVAL * 6;
        std::fs::File::options()
            .write(true)
            .open(dir.join("bsl-graph.db"))
            .unwrap()
            .set_modified(ahead)
            .unwrap();
        let inventory = family.read();
        assert_eq!(only(&inventory).selection, Selection::Keep(KeepReason::AgeUnknown));
        // Naming it lifts the age refusal; the reason then reported is the one the directory
        // itself gives - it records no workspace at all.
        let named = family.read_named(&["a"]);
        assert_eq!(only(&named).selection, Selection::Prune(PruneReason::Unidentified));
    }

    #[test]
    fn a_claimed_leftover_is_selected() {
        let family = Family::new();
        family.entry(".swept-a");
        let inventory = family.read();
        assert_eq!(only(&inventory).selection, Selection::Prune(PruneReason::SweepLeftover));
    }

    #[test]
    fn naming_one_directory_refuses_the_others_by_name() {
        let family = Family::new();
        family.entry("a");
        family.entry("b");
        let inventory = family.read_named(&["a"]);
        let selected: Vec<&str> =
            inventory.selected().map(|(entry, _)| entry.name.as_str()).collect();
        assert_eq!(selected, ["a"]);
        let kept = inventory.entries.iter().find(|entry| entry.name == "b").unwrap();
        assert_eq!(kept.selection, Selection::Keep(KeepReason::NotNamed));
    }

    #[test]
    fn a_name_the_family_does_not_hold_is_reported() {
        let family = Family::new();
        family.entry("a");
        let inventory = family.read_named(&["a", "nope"]);
        assert_eq!(inventory.unknown_names, ["nope"]);
    }

    #[test]
    fn reading_the_family_changes_nothing() {
        let family = Family::new();
        let tree = stdx::test_temp::tempdir().unwrap();
        family.entry("gone-marker");
        family.entry("unidentified");
        let live = family.entry("live");
        write_lease(&live, now_secs(), None);
        let kept = family.entry("kept");
        std::fs::write(kept.join("workspace.path"), tree.path().to_string_lossy().as_bytes())
            .unwrap();
        let before = family.snapshot();
        let inventory = family.read();
        assert_eq!(inventory.entries.len(), 4);
        assert_eq!(family.snapshot(), before, "a read must not touch the family");
    }

    #[test]
    fn removal_takes_the_selected_directory_and_leaves_no_claim() {
        let family = Family::new();
        family.entry("a");
        family.entry("b");
        let inventory = family.read_named(&["a"]);
        let (entry, _) = inventory.selected().next().unwrap();
        remove_entry(family.path(), entry).unwrap();
        assert_eq!(family.names(), ["b"]);
    }

    #[test]
    fn removal_refuses_an_entry_the_read_kept() {
        let family = Family::new();
        let dir = family.entry("a");
        write_lease(&dir, now_secs(), None);
        let inventory = family.read();
        let error = remove_entry(family.path(), only(&inventory)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("a live writer holds its lease"), "{error}");
        assert_eq!(family.names(), ["a"], "the refused directory must still be there");
    }

    #[test]
    fn a_directory_claimed_after_the_read_is_not_removed() {
        let family = Family::new();
        let dir = family.entry("a");
        let inventory = family.read();
        assert_eq!(only(&inventory).selection, Selection::Prune(PruneReason::Unidentified));
        // A run starts up in the directory after the plan was made.
        write_lease(&dir, now_secs(), None);
        let (entry, _) = inventory.selected().next().unwrap();
        let error = remove_entry(family.path(), entry).unwrap_err();
        assert!(error.to_string().contains("live writer lease"), "{error}");
        assert_eq!(family.names(), ["a"], "the claimed directory must still be there");
    }

    #[test]
    fn a_directory_written_after_the_read_is_not_removed() {
        let family = Family::new();
        let dir = family.entry("a");
        let inventory = family.read();
        let (entry, _) = inventory.selected().next().unwrap();
        let later_than_plan = entry.modified.unwrap() + std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(dir.join("bsl-graph.db"))
            .unwrap()
            .set_modified(later_than_plan)
            .unwrap();
        let error = remove_entry(family.path(), entry).unwrap_err();
        assert!(error.to_string().contains("while the plan was being made"), "{error}");
        assert_eq!(family.names(), ["a"]);
    }

    #[test]
    fn an_identity_that_cannot_be_decoded_is_kept_unless_named() {
        let family = Family::new();
        let dir = family.entry("a");
        // The marker is written as raw OS bytes, so a non-UTF-8 workspace path lands here.
        std::fs::write(dir.join("workspace.path"), b"\xff\xfe").unwrap();
        let inventory = family.read();
        let entry = only(&inventory);
        assert_eq!(entry.selection, Selection::Keep(KeepReason::IdentityUnreadable));
        assert_eq!(entry.tree, None);
        assert!(!entry.sweep_would_remove, "the automatic sweep keeps this one too");
        assert_eq!(
            only(&family.read_named(&["a"])).selection,
            Selection::Prune(PruneReason::NamedIdentityUnreadable)
        );
    }

    #[test]
    fn a_lease_that_will_not_parse_is_kept_unless_named() {
        let family = Family::new();
        let dir = family.entry("a");
        std::fs::write(dir.join("writer.lease"), b"not a record").unwrap();
        let inventory = family.read();
        assert_eq!(only(&inventory).selection, Selection::Keep(KeepReason::IdentityUnreadable));
        assert_eq!(
            only(&family.read_named(&["a"])).selection,
            Selection::Prune(PruneReason::NamedIdentityUnreadable)
        );
    }

    #[test]
    fn a_relative_marker_is_unknown_not_a_cwd_dependent_tree() {
        let family = Family::new();
        let dir = family.entry("a");
        std::fs::write(dir.join("workspace.path"), b"target").unwrap();
        let inventory = family.read();
        let entry = only(&inventory);
        assert_eq!(entry.tree, Some(TreeExistence::Unknown));
        assert_eq!(entry.selection, Selection::Keep(KeepReason::WorkspaceUnknown));
    }

    #[test]
    fn a_leftover_claim_does_not_block_removal_of_the_recreated_directory() {
        let family = Family::new();
        family.entry("a");
        family.entry(".swept-a");
        let inventory = family.read_named(&["a"]);
        let entry = inventory.entries.iter().find(|entry| entry.name == "a").unwrap();
        remove_entry(family.path(), entry).unwrap();
        assert!(family.names().is_empty(), "both the directory and its staked claim are gone");
    }

    #[test]
    fn removal_refuses_an_entry_from_outside_the_family() {
        let family = Family::new();
        let other = Family::new();
        other.entry("a");
        let inventory = other.read();
        let error = remove_entry(family.path(), only(&inventory)).unwrap_err();
        assert!(error.to_string().contains("not a direct child"), "{error}");
        assert_eq!(other.names(), ["a"]);
    }

    #[test]
    fn a_file_in_the_family_is_not_an_entry() {
        let family = Family::new();
        std::fs::write(family.path().join("stray.txt"), b"x").unwrap();
        assert!(family.read().entries.is_empty());
    }

    #[test]
    fn a_missing_family_names_itself_in_the_error() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let missing = dir.path().join("workspaces/v1");
        let error = read_family(&missing, &[], SystemTime::now()).unwrap_err();
        assert!(error.to_string().contains("workspace cache family"), "{error}");
        assert!(error.to_string().contains(&missing.display().to_string()), "{error}");
    }

    #[test]
    fn totals_add_up_over_what_is_selected() {
        let family = Family::new();
        family.entry("a");
        family.entry("b");
        let live = family.entry("live");
        write_lease(&live, now_secs(), None);
        let inventory = family.read();
        // Two ten-byte databases, and nothing from the directory a writer holds. The total
        // is not pinned: the live directory also holds a lease record, whose length is not
        // this test's subject.
        assert_eq!(inventory.reclaimable(), 20, "the live one is not reclaimable");
        assert_eq!(inventory.selected().count(), 2);
        assert!(
            inventory.total_size() > inventory.reclaimable(),
            "the live directory must still be counted in the total: {} vs {}",
            inventory.total_size(),
            inventory.reclaimable()
        );
    }

    /// A reading taken past the registration window, so a directory written by the fixture
    /// just now is already as old as the rule needs.
    fn after_the_window() -> SystemTime {
        SystemTime::now() + SCOPE_REGISTRATION_TTL + Duration::from_secs(24 * 60 * 60)
    }

    fn secs_of(time: SystemTime) -> u64 {
        time.duration_since(UNIX_EPOCH).unwrap().as_secs()
    }

    /// A directory of a tree that exists, the way the cache writes one: a marker, and a stale
    /// lease naming the tree.
    fn of_tree(family: &Family, name: &str, tree: &Path) -> PathBuf {
        let dir = family.entry(name);
        std::fs::write(dir.join("workspace.path"), tree.to_string_lossy().as_bytes()).unwrap();
        write_lease(&dir, 1, Some(tree));
        dir
    }

    /// What a backend leaves in the family when it starts under `digest`.
    fn register(family: &Family, digest: &str, tree: &Path, at: SystemTime) {
        std::fs::write(
            family.path().join(format!("{digest}.scope")),
            format!("{}\n{}", secs_of(at), tree.display()),
        )
        .unwrap();
    }

    fn selection_of(inventory: &FamilyInventory, name: &str) -> Selection {
        inventory.entries.iter().find(|entry| entry.name == name).unwrap().selection
    }

    #[test]
    fn a_previous_digest_of_a_living_tree_is_swept_once_another_is_registered_live() {
        let family = Family::new();
        let tree = stdx::test_temp::tempdir().unwrap();
        let now = after_the_window();
        of_tree(&family, "old", tree.path());
        of_tree(&family, "current", tree.path());
        register(&family, "current", tree.path(), now - Duration::from_secs(60));
        let inventory = family.read_at(now);
        assert_eq!(selection_of(&inventory, "old"), Selection::Prune(PruneReason::Superseded));
        // Control: the one registered by a backend that started a minute ago stays.
        assert_eq!(
            selection_of(&inventory, "current"),
            Selection::Keep(KeepReason::RegisteredScope)
        );
    }

    #[test]
    fn two_live_digests_of_one_tree_both_stay() {
        let family = Family::new();
        let tree = stdx::test_temp::tempdir().unwrap();
        let now = after_the_window();
        of_tree(&family, "release", tree.path());
        of_tree(&family, "dev", tree.path());
        register(&family, "release", tree.path(), now - Duration::from_secs(3600));
        register(&family, "dev", tree.path(), now - Duration::from_secs(60));
        let inventory = family.read_at(now);
        assert_eq!(
            selection_of(&inventory, "release"),
            Selection::Keep(KeepReason::RegisteredScope)
        );
        assert_eq!(selection_of(&inventory, "dev"), Selection::Keep(KeepReason::RegisteredScope));
    }

    #[test]
    fn a_digest_nobody_registered_stays_while_no_other_digest_of_its_tree_is_live() {
        let family = Family::new();
        let tree = stdx::test_temp::tempdir().unwrap();
        let now = after_the_window();
        of_tree(&family, "only", tree.path());
        // A registration that has run out proves nothing about which digest is current.
        register(&family, "only", tree.path(), now - SCOPE_REGISTRATION_TTL * 2);
        let inventory = family.read_at(now);
        assert_eq!(selection_of(&inventory, "only"), Selection::Keep(KeepReason::WorkspacePresent));
    }

    #[test]
    fn a_live_registration_of_another_tree_does_not_supersede() {
        let family = Family::new();
        let tree = stdx::test_temp::tempdir().unwrap();
        let elsewhere = stdx::test_temp::tempdir().unwrap();
        let now = after_the_window();
        of_tree(&family, "old", tree.path());
        of_tree(&family, "other", elsewhere.path());
        register(&family, "other", elsewhere.path(), now);
        let inventory = family.read_at(now);
        assert_eq!(selection_of(&inventory, "old"), Selection::Keep(KeepReason::WorkspacePresent));
    }

    #[test]
    fn a_digest_written_inside_the_window_is_not_superseded_even_beside_a_live_one() {
        let family = Family::new();
        let tree = stdx::test_temp::tempdir().unwrap();
        // Three days on: older than the young-directory refusal, younger than the window.
        let now = SystemTime::now() + Duration::from_secs(3 * 24 * 60 * 60);
        of_tree(&family, "old", tree.path());
        of_tree(&family, "current", tree.path());
        register(&family, "current", tree.path(), now);
        let inventory = family.read_at(now);
        assert_eq!(selection_of(&inventory, "old"), Selection::Keep(KeepReason::WorkspacePresent));
    }

    #[test]
    fn a_superseded_digest_with_a_live_lease_is_refused() {
        let family = Family::new();
        let tree = stdx::test_temp::tempdir().unwrap();
        let now = after_the_window();
        let old = of_tree(&family, "old", tree.path());
        of_tree(&family, "current", tree.path());
        register(&family, "current", tree.path(), now);
        // The lease is judged against the real clock, as everywhere else.
        write_lease(&old, now_secs(), Some(tree.path()));
        let inventory = family.read_at(now);
        assert_eq!(selection_of(&inventory, "old"), Selection::Keep(KeepReason::LiveWriter));
    }

    #[test]
    fn naming_a_digest_still_overrides_the_registrations() {
        let family = Family::new();
        let tree = stdx::test_temp::tempdir().unwrap();
        let now = after_the_window();
        of_tree(&family, "current", tree.path());
        register(&family, "current", tree.path(), now);
        let named = vec!["current".to_owned()];
        let inventory = read_family(family.path(), &named, now).unwrap();
        assert_eq!(
            selection_of(&inventory, "current"),
            Selection::Prune(PruneReason::NamedExplicitly)
        );
    }

    #[test]
    fn a_dry_read_with_registrations_changes_nothing_and_removal_forgets_the_registration() {
        let family = Family::new();
        let tree = stdx::test_temp::tempdir().unwrap();
        let now = after_the_window();
        of_tree(&family, "old", tree.path());
        of_tree(&family, "current", tree.path());
        register(&family, "old", tree.path(), now - SCOPE_REGISTRATION_TTL * 2);
        register(&family, "current", tree.path(), now);
        let before = family.snapshot();
        let inventory = family.read_at(now);
        assert_eq!(family.snapshot(), before, "a read must leave every file as it was");
        let old = inventory.entries.iter().find(|entry| entry.name == "old").unwrap();
        assert_eq!(old.selection, Selection::Prune(PruneReason::Superseded));
        remove_entry(family.path(), old).unwrap();
        let names = family.names();
        assert!(!names.contains(&"old".to_owned()), "{names:?}");
        assert!(!names.contains(&"old.scope".to_owned()), "its registration goes with it");
        assert!(names.contains(&"current.scope".to_owned()), "the live one is untouched");
    }

    #[test]
    fn what_a_backend_writes_is_what_the_inventory_reads() {
        let family = stdx::test_temp::tempdir().unwrap();
        let tree = stdx::test_temp::tempdir().unwrap();
        let root = family.path().join("abc");
        // `from_root` uses its root as both the family and the digest directory; the digest
        // directory of that name is the one a reader would find beside `<digest>.scope`.
        std::fs::create_dir_all(root.join("abc")).unwrap();
        let layout = crate::cache::WorkspaceCacheLayout::from_root(root.clone())
            .with_workspace(tree.path().to_path_buf());
        layout.register_live_scope();
        let found = read_registrations(&root);
        let (workspace, secs) = found.get("abc").expect("the digest is registered");
        assert_eq!(workspace, tree.path());
        assert!(registration_is_live(*secs, SystemTime::now()));
        assert!(!registration_is_live(*secs, after_the_window()), "and it runs out");
    }

    /// A layout whose family is `family`, so the automatic sweep can be run on a fixture.
    fn sweeper(family: &Family) -> crate::cache::WorkspaceCacheLayout {
        crate::cache::WorkspaceCacheLayout::from_root(family.path().to_path_buf())
    }

    /// The fixture of the coordinator's measurement: `current` registered now, `old` not.
    fn superseded_pair(family: &Family, tree: &Path, now: SystemTime) {
        of_tree(family, "old", tree);
        of_tree(family, "current", tree);
        register(family, "current", tree, now);
    }

    #[test]
    fn the_sweep_removes_a_superseded_digest_and_keeps_the_registered_one() {
        let family = Family::new();
        let tree = stdx::test_temp::tempdir().unwrap();
        let now = after_the_window();
        superseded_pair(&family, tree.path(), now);
        let inventory = family.read_at(now);
        let old = inventory.entries.iter().find(|entry| entry.name == "old").unwrap();
        let current = inventory.entries.iter().find(|entry| entry.name == "current").unwrap();
        assert!(old.sweep_would_remove, "the report says the sweep takes it");
        assert!(!current.sweep_would_remove, "and not the registered sibling");

        sweeper(&family).sweep_family_at(now);
        let names = family.names();
        assert!(!names.contains(&"old".to_owned()), "{names:?}");
        assert!(names.contains(&"current".to_owned()), "the live registration survives: {names:?}");
        assert!(names.contains(&"current.scope".to_owned()));
    }

    #[test]
    fn control_without_the_live_registration_the_sweep_keeps_both() {
        let family = Family::new();
        let tree = stdx::test_temp::tempdir().unwrap();
        let now = after_the_window();
        superseded_pair(&family, tree.path(), now);
        std::fs::remove_file(family.path().join("current.scope")).unwrap();
        let inventory = family.read_at(now);
        assert!(inventory.entries.iter().all(|entry| !entry.sweep_would_remove));
        sweeper(&family).sweep_family_at(now);
        let names = family.names();
        assert!(names.contains(&"old".to_owned()) && names.contains(&"current".to_owned()));
    }

    #[test]
    fn a_live_lease_wins_over_supersession_in_the_sweep() {
        let family = Family::new();
        let tree = stdx::test_temp::tempdir().unwrap();
        let now = after_the_window();
        superseded_pair(&family, tree.path(), now);
        write_lease(&family.path().join("old"), now_secs(), Some(tree.path()));
        assert!(!family.read_at(now).entries.iter().any(|entry| entry.sweep_would_remove));
        sweeper(&family).sweep_family_at(now);
        assert!(family.names().contains(&"old".to_owned()));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_digest_does_not_supersede_a_live_neighbour() {
        let family = Family::new();
        let tree = stdx::test_temp::tempdir().unwrap();
        let elsewhere = stdx::test_temp::tempdir().unwrap();
        let now = after_the_window();
        of_tree(&family, "old", tree.path());
        std::os::unix::fs::symlink(elsewhere.path(), family.path().join("current")).unwrap();
        register(&family, "current", tree.path(), now - Duration::from_secs(60));
        let inventory = family.read_at(now);
        assert_eq!(selection_of(&inventory, "old"), Selection::Keep(KeepReason::WorkspacePresent));
        sweeper(&family).sweep_family_at(now);
        assert!(family.names().contains(&"old".to_owned()));
    }

    #[test]
    fn an_orphaned_registration_does_not_supersede_a_live_tree_digest() {
        let family = Family::new();
        let tree = stdx::test_temp::tempdir().unwrap();
        let now = after_the_window();
        of_tree(&family, "old", tree.path());
        register(&family, "current", tree.path(), now - Duration::from_secs(60));
        let inventory = family.read_at(now);
        assert_eq!(selection_of(&inventory, "old"), Selection::Keep(KeepReason::WorkspacePresent));
        sweeper(&family).sweep_family_at(now);
        assert!(family.names().contains(&"old".to_owned()));
    }

    #[test]
    fn a_live_registration_survives_without_marker_or_lease() {
        let family = Family::new();
        let tree = stdx::test_temp::tempdir().unwrap();
        let now = after_the_window();
        family.entry("current");
        register(&family, "current", tree.path(), now);
        let inventory = family.read_at(now);
        assert_eq!(
            selection_of(&inventory, "current"),
            Selection::Keep(KeepReason::RegisteredScope)
        );
    }

    #[test]
    fn finishing_a_removal_keeps_a_recreated_digest_registration() {
        let family = Family::new();
        let tree = stdx::test_temp::tempdir().unwrap();
        let now = after_the_window();
        let old = of_tree(&family, "old", tree.path());
        register(&family, "old", tree.path(), now - Duration::from_secs(60));
        std::fs::rename(&old, family.path().join(".swept-old")).unwrap();
        of_tree(&family, "old", tree.path());
        register(&family, "old", tree.path(), now);
        crate::cache::forget_registration(family.path(), "old");
        assert!(family.path().join("old.scope").is_file());
    }

    #[test]
    fn a_recreated_gone_workspace_refuses_a_stale_plan() {
        let family = Family::new();
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let now = later();
        of_tree(&family, "a", &workspace);
        let plan = family.read_at(now);
        assert_eq!(only(&plan).selection, Selection::Prune(PruneReason::WorkspaceGone));
        std::fs::create_dir(&workspace).unwrap();
        register(&family, "a", &workspace, now);
        assert_eq!(
            only(&family.read_at(now)).selection,
            Selection::Keep(KeepReason::RegisteredScope)
        );
        assert!(remove_entry(family.path(), only(&plan)).is_err());
        assert!(family.path().join("a").is_dir());
    }

    #[test]
    fn a_gone_workspace_is_removed_even_with_a_live_registration() {
        let family = Family::new();
        let gone = family.path().join("missing");
        let now = later();
        of_tree(&family, "a", &gone);
        register(&family, "a", &gone, now);
        let named = family.read_named(&["a"]);
        let entry = only(&named);
        assert_eq!(entry.selection, Selection::Prune(PruneReason::WorkspaceGone));
        remove_entry(family.path(), entry).unwrap();
    }

    #[test]
    fn the_sweep_removes_a_gone_workspace_even_with_a_live_registration() {
        let family = Family::new();
        let gone = family.path().join("missing");
        let now = later();
        let dir = of_tree(&family, "a", &gone);
        register(&family, "a", &gone, now);
        assert!(only(&family.read_at(now)).sweep_would_remove);
        sweeper(&family).sweep_family_at(now);
        assert!(!dir.exists());
    }

    #[test]
    fn a_named_registered_digest_without_marker_is_pruned_by_name() {
        let family = Family::new();
        let tree = stdx::test_temp::tempdir().unwrap();
        let now = after_the_window();
        family.entry("current");
        register(&family, "current", tree.path(), now);
        let named = vec!["current".to_owned()];
        let inventory = read_family(family.path(), &named, now).unwrap();
        assert_eq!(
            selection_of(&inventory, "current"),
            Selection::Prune(PruneReason::NamedExplicitly)
        );
    }

    #[test]
    fn removal_rechecks_registration_for_an_unidentified_plan() {
        let family = Family::new();
        let tree = stdx::test_temp::tempdir().unwrap();
        let now = after_the_window();
        family.entry("current");
        let plan = family.read_at(now);
        assert_eq!(selection_of(&plan, "current"), Selection::Prune(PruneReason::Unidentified));
        register(&family, "current", tree.path(), now);
        assert_eq!(
            selection_of(&family.read_at(now), "current"),
            Selection::Keep(KeepReason::RegisteredScope)
        );
        assert!(remove_entry(family.path(), only(&plan)).is_err());
    }

    #[test]
    fn a_broken_registration_does_not_hide_other_live_registrations() {
        let family = Family::new();
        let tree = stdx::test_temp::tempdir().unwrap();
        let now = after_the_window();
        family.entry("current");
        register(&family, "current", tree.path(), now);
        family.entry("broken");
        std::fs::write(family.path().join("broken.scope"), "").unwrap();
        let inventory = family.read_at(now);
        assert_eq!(
            selection_of(&inventory, "current"),
            Selection::Keep(KeepReason::RegisteredScope)
        );
    }

    #[test]
    fn a_future_registration_does_not_supersede_its_neighbours() {
        let family = Family::new();
        let tree = stdx::test_temp::tempdir().unwrap();
        let now = after_the_window();
        of_tree(&family, "old", tree.path());
        of_tree(&family, "current", tree.path());
        register(&family, "current", tree.path(), now + Duration::from_secs(365 * 86_400));
        let inventory = family.read_at(now);
        assert_eq!(selection_of(&inventory, "old"), Selection::Keep(KeepReason::WorkspacePresent));
    }

    #[test]
    fn removal_rechecks_a_registration_added_while_the_plan_was_made() {
        let family = Family::new();
        let tree = stdx::test_temp::tempdir().unwrap();
        let now = after_the_window();
        superseded_pair(&family, tree.path(), now);
        let snapshot = family.read_at(now);
        let old = snapshot.entries.iter().find(|entry| entry.name == "old").unwrap();
        assert_eq!(old.selection, Selection::Prune(PruneReason::Superseded));
        register(&family, "old", tree.path(), now);
        assert!(remove_entry(family.path(), old).is_err());
        assert!(family.names().contains(&"old".to_owned()));
    }

    #[test]
    fn clearing_a_swept_leftover_keeps_the_new_digest_registration() {
        let family = Family::new();
        let tree = stdx::test_temp::tempdir().unwrap();
        let now = after_the_window();
        of_tree(&family, "a", tree.path());
        register(&family, "a", tree.path(), now - Duration::from_secs(60));
        std::fs::create_dir(family.path().join(".swept-a")).unwrap();
        sweeper(&family).sweep_family_at(now);
        assert!(family.names().contains(&"a".to_owned()));
        assert!(family.path().join("a.scope").is_file());
    }

    #[test]
    fn the_sweep_keeps_a_digest_written_inside_the_window() {
        let family = Family::new();
        let tree = stdx::test_temp::tempdir().unwrap();
        let now = SystemTime::now() + Duration::from_secs(3 * 24 * 60 * 60);
        superseded_pair(&family, tree.path(), now);
        sweeper(&family).sweep_family_at(now);
        assert!(family.names().contains(&"old".to_owned()));
    }
}
