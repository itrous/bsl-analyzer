//! Process-wide memory of graph file content hashes, keyed by the file's stat identity.
//!
//! The graph's identity is the content of its files, so a moved or copied tree is recognised
//! by its bytes. Re-reading every byte on every walk to establish that is what made a walk six
//! times dearer than a `stat`; a file whose stat identity has not moved since its bytes were
//! hashed is not re-read. The identity includes the change time, inode and device where the
//! platform exposes them, so a write that restores the size and modification time is still
//! seen; on Windows it is size and modification time only.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A hash is not trusted for a file modified this close to the moment the hash was taken: a
/// second write inside the timestamp resolution leaves every stat field unchanged. Two seconds
/// covers the coarsest filesystem timestamps in use.
pub(crate) const RACY_WINDOW: Duration = Duration::from_secs(2);

/// What a `stat` says about a file's identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StatIdentity {
    pub(crate) len: u64,
    pub(crate) mtime_ns: u128,
    /// `None` where the platform does not expose it (Windows).
    pub(crate) change: Option<ChangeIdentity>,
}

/// The part of a stat identity a write cannot restore: every write moves the change time, and
/// a replacement file has another inode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ChangeIdentity {
    pub(crate) ctime_ns: i128,
    pub(crate) ino: u64,
    pub(crate) dev: u64,
}

impl StatIdentity {
    pub(crate) fn of(metadata: &std::fs::Metadata) -> StatIdentity {
        StatIdentity {
            len: metadata.len(),
            mtime_ns: metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_nanos())
                .unwrap_or(0),
            change: change_identity(metadata),
        }
    }
}

#[cfg(unix)]
fn change_identity(metadata: &std::fs::Metadata) -> Option<ChangeIdentity> {
    use std::os::unix::fs::MetadataExt;
    Some(ChangeIdentity {
        ctime_ns: i128::from(metadata.ctime()) * 1_000_000_000 + i128::from(metadata.ctime_nsec()),
        ino: metadata.ino(),
        dev: metadata.dev(),
    })
}

#[cfg(not(unix))]
fn change_identity(_: &std::fs::Metadata) -> Option<ChangeIdentity> {
    None
}

/// UTF-8 text revision derived from the bytes read during scanning, matching
/// [`base_db::content_revision`] so [`GraphBatchSnapshot`] and resident baseline
/// verification can reuse it without re-reading files from disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextRevision {
    Valid(u64),
    InvalidUtf8,
}

/// A content hash together with the stat identity it was taken under and when it was taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Observation {
    pub(crate) stat: StatIdentity,
    pub(crate) hash: [u8; 32],
    pub(crate) observed_at_ns: u128,
    /// Present when this process read a non-binary file's bytes; `None` for binary
    /// metadata or observations seeded from SQLite.
    pub(crate) text_revision: Option<TextRevision>,
}

impl Observation {
    /// Whether this hash still describes a file whose current stat identity is `stat`.
    pub(crate) fn trusted_for(&self, stat: &StatIdentity) -> bool {
        self.stat == *stat
            && self.stat.mtime_ns.saturating_add(RACY_WINDOW.as_nanos()) < self.observed_at_ns
    }
}

/// The content of one file as a walk observed it.
pub(crate) struct ContentRead {
    /// `None` when the bytes could not be read.
    pub(crate) hash: Option<[u8; 32]>,
    /// When the bytes behind `hash` were read; `None` for an unreadable file.
    pub(crate) observed_at_ns: Option<u128>,
    /// UTF-8 revision computed from the same bytes for non-binary files.
    pub(crate) text_revision: Option<TextRevision>,
    /// Whether this call read the file rather than reusing a remembered hash.
    pub(crate) read: bool,
}

/// Upper bound on distinct paths tracked for direct-read invalidation so transient paths outside
/// scanned roots (such as ephemeral symlink targets) cannot grow process memory without bound.
const MAX_DIRECT_READS: usize = 4096;

#[derive(Default)]
struct Memory {
    next_in_flight_id: u64,
    observations: HashMap<PathBuf, Observation>,
    /// Active `content_of` reads. Kept separate from `observations` so `retain_listed` cannot erase
    /// invalidation of a concurrent read, and scoped per path so unrelated reads never interfere.
    in_flight: Vec<InFlight>,
    /// Latest hash known to this process for paths observed by a direct read (or `None` when a
    /// racing conflict or read error disproved any cached hash). Kept apart from `observations` so
    /// `retain_listed` from an older or narrower walk cannot clear it and let `seed` reinstate a
    /// disproved hash. Capped at `MAX_DIRECT_READS`; on overflow, `seed_blocked` refuses further
    /// SQLite seeding conservatively.
    direct_reads: HashMap<PathBuf, Option<[u8; 32]>>,
    seed_blocked: bool,
}

struct InFlight {
    id: u64,
    path: PathBuf,
    superseded: bool,
}

struct InFlightGuard {
    id: u64,
    active: bool,
}

impl InFlightGuard {
    fn finish(mut self, memory: &mut Memory) -> bool {
        self.active = false;
        memory.take_in_flight(self.id)
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.active {
            super::state::lock_recover(memory()).take_in_flight(self.id);
        }
    }
}

impl Memory {
    fn start_in_flight(&mut self, canonical: &Path) -> InFlightGuard {
        self.next_in_flight_id += 1;
        let id = self.next_in_flight_id;
        self.in_flight.push(InFlight { id, path: canonical.to_path_buf(), superseded: false });
        InFlightGuard { id, active: true }
    }

    fn take_in_flight(&mut self, id: u64) -> bool {
        let Some(pos) = self.in_flight.iter().position(|entry| entry.id == id) else {
            return false;
        };
        self.in_flight.swap_remove(pos).superseded
    }

    fn supersede_in_flight(&mut self, canonical: &Path) {
        for entry in &mut self.in_flight {
            if entry.path == canonical {
                entry.superseded = true;
            }
        }
    }

    fn record_seed_guard(
        &mut self,
        canonical: &Path,
        hash: Option<[u8; 32]>,
        max_direct_reads: usize,
    ) {
        if self.seed_blocked {
            return;
        }
        if let Some(existing) = self.direct_reads.get_mut(canonical) {
            *existing = hash;
        } else if self.direct_reads.len() < max_direct_reads {
            self.direct_reads.insert(canonical.to_path_buf(), hash);
        } else {
            self.direct_reads.clear();
            self.seed_blocked = true;
        }
    }

    fn record_direct_read(&mut self, canonical: &Path, read: [u8; 32], max_direct_reads: usize) {
        self.supersede_in_flight(canonical);
        let same_remembered =
            self.observations.get(canonical).is_some_and(|observation| observation.hash == read);
        if !same_remembered {
            self.observations.remove(canonical);
        }
        self.record_seed_guard(canonical, Some(read), max_direct_reads);
    }

    fn seed(&mut self, observations: impl IntoIterator<Item = (PathBuf, Observation)>) {
        if self.seed_blocked {
            return;
        }
        for (path, observation) in observations {
            if self.in_flight.iter().any(|entry| entry.path == path)
                || self.direct_reads.get(&path).is_some_and(|read| *read != Some(observation.hash))
            {
                continue;
            }
            self.observations.entry(path).or_insert(observation);
        }
    }
}

fn memory() -> &'static Mutex<Memory> {
    static MEMORY: OnceLock<Mutex<Memory>> = OnceLock::new();
    MEMORY.get_or_init(Default::default)
}

fn now_ns() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|duration| duration.as_nanos()).unwrap_or(0)
}

/// The content hash of `canonical`, whose current stat identity is `stat`: remembered when the
/// identity has not moved since the hash was taken, read otherwise.
pub(crate) fn content_of(canonical: &Path, walked: &Path, stat: StatIdentity) -> ContentRead {
    content_of_inner(canonical, walked, stat, || {})
}

fn content_of_inner(
    canonical: &Path,
    walked: &Path,
    stat: StatIdentity,
    before_publish: impl FnOnce(),
) -> ContentRead {
    let guard = {
        let mut memory = super::state::lock_recover(memory());
        if let Some(observation) =
            memory.observations.get(canonical).filter(|observation| observation.trusted_for(&stat))
        {
            return ContentRead {
                hash: Some(observation.hash),
                observed_at_ns: Some(observation.observed_at_ns),
                text_revision: observation.text_revision,
                read: false,
            };
        }
        memory.start_in_flight(canonical)
    };
    // Taken before the read: a write landing during the read then falls inside the racy window
    // of this observation instead of after it.
    let observed_at_ns = now_ns();
    match stdx::read_gate::read_aliased(canonical, walked) {
        Ok(bytes) => {
            let hash = *blake3::hash(&bytes).as_bytes();
            let text_revision = (!bsl_metadata::source_layout::is_binary_metadata_path(canonical))
                .then(|| match std::str::from_utf8(&bytes) {
                    Ok(text) => TextRevision::Valid(base_db::content_revision(text)),
                    Err(_) => TextRevision::InvalidUtf8,
                });
            before_publish();
            let mut memory = super::state::lock_recover(memory());
            let superseded = guard.finish(&mut memory);
            if !superseded {
                memory.supersede_in_flight(canonical);
                memory.observations.insert(
                    canonical.to_path_buf(),
                    Observation { stat, hash, observed_at_ns, text_revision },
                );
                if let Some(slot) = memory.direct_reads.get_mut(canonical) {
                    *slot = Some(hash);
                }
            } else {
                let contradicted = memory
                    .observations
                    .get(canonical)
                    .is_some_and(|observation| observation.hash != hash);
                if contradicted {
                    memory.observations.remove(canonical);
                    memory.record_seed_guard(canonical, None, MAX_DIRECT_READS);
                } else if !memory.observations.contains_key(canonical)
                    && !memory.direct_reads.contains_key(canonical)
                {
                    memory.record_seed_guard(canonical, None, MAX_DIRECT_READS);
                }
            }
            ContentRead {
                hash: Some(hash),
                observed_at_ns: Some(observed_at_ns),
                text_revision,
                read: true,
            }
        }
        Err(_) => {
            before_publish();
            let mut memory = super::state::lock_recover(memory());
            let _ = guard.finish(&mut memory);
            memory.supersede_in_flight(canonical);
            memory.observations.remove(canonical);
            if let Some(slot) = memory.direct_reads.get_mut(canonical) {
                *slot = None;
            }
            ContentRead { hash: None, observed_at_ns: None, text_revision: None, read: true }
        }
    }
}

/// Drop the remembered hash of `canonical` when a direct read of the file just found other
/// bytes. Where a stat has no change time (Windows), a write that restores the size and the
/// modification time leaves the remembered hash trusted, so every later walk would answer
/// with the old bytes and disagree with that read for good.
///
/// The read also supersedes any in-flight [`content_of`] for `canonical` and records the observed
/// hash separately from `observations`, so neither a later [`seed`] from SQLite nor a racing walk
/// can reinstate an older hash even if [`retain_listed`] runs in between.
pub(crate) fn forget_if_outdated(canonical: &Path, read: &[u8; 32]) {
    super::state::lock_recover(memory()).record_direct_read(canonical, *read, MAX_DIRECT_READS);
}

/// Attach `revision` to a cached observation whose hash matches `hash`, so warm builds
/// seeded from SQLite without `text_revision` do not re-read the file on later builds.
pub(crate) fn remember_text_revision(canonical: &Path, hash: &[u8; 32], revision: TextRevision) {
    let mut memory = super::state::lock_recover(memory());
    if let Some(observation) = memory.observations.get_mut(canonical) {
        if observation.hash == *hash && observation.text_revision.is_none() {
            observation.text_revision = Some(revision);
        }
    }
}

/// Forget remembered files under `roots` that a complete walk of those roots did not list.
pub(crate) fn retain_listed(roots: &[PathBuf], listed: &HashSet<&Path>) {
    let roots: Vec<PathBuf> = roots
        .iter()
        .map(|root| std::fs::canonicalize(root).unwrap_or_else(|_| root.clone()))
        .collect();
    super::state::lock_recover(memory()).observations.retain(|path, _| {
        listed.contains(path.as_path()) || !roots.iter().any(|root| path.starts_with(root))
    });
}

/// Remember observations persisted by an earlier process. An observation already held is
/// kept: it was taken by this process and is at least as recent.
pub(crate) fn seed(observations: impl IntoIterator<Item = (PathBuf, Observation)>) {
    super::state::lock_recover(memory()).seed(observations);
}

/// Whether a hash is remembered for `canonical`.
#[cfg(test)]
pub(crate) fn remembers(canonical: &Path) -> bool {
    super::state::lock_recover(memory()).observations.contains_key(canonical)
}

/// Forget everything remembered under `root`, as a restarted process would.
#[cfg(test)]
pub(crate) fn forget_under(root: &Path) {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut memory = super::state::lock_recover(memory());
    memory.observations.retain(|path, _| !path.starts_with(&root));
    memory.direct_reads.retain(|path, _| !path.starts_with(&root));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(len: u64, mtime_ns: u128) -> StatIdentity {
        StatIdentity { len, mtime_ns, change: None }
    }

    #[test]
    fn a_hash_taken_inside_the_racy_window_is_not_trusted() {
        let window = RACY_WINDOW.as_nanos();
        let mtime = 1_000 * window;
        let observed = |observed_at_ns| Observation {
            stat: stat(7, mtime),
            hash: [1; 32],
            observed_at_ns,
            text_revision: None,
        };
        assert!(!observed(mtime).trusted_for(&stat(7, mtime)), "taken in the same tick");
        assert!(!observed(mtime + window).trusted_for(&stat(7, mtime)), "on the window edge");
        assert!(observed(mtime + window + 1).trusted_for(&stat(7, mtime)), "past the window");
        assert!(
            !observed(mtime + window + 1).trusted_for(&stat(8, mtime)),
            "another size is another file",
        );
    }

    #[test]
    fn a_direct_read_of_other_bytes_ends_the_trust_in_a_remembered_hash() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("Module.bsl");
        // No change time, as on Windows, and a write long before the walk.
        let same_stat = stat(2, 1);
        let walk = || content_of(&path, &path, same_stat);

        std::fs::write(&path, "aa").unwrap();
        let first = walk();
        std::fs::write(&path, "bb").unwrap();
        assert_eq!(walk().hash, first.hash, "control: the stat alone does not show the write");

        super::super::scan::file_fingerprint(&path).unwrap();
        let after = walk();
        assert!(after.read, "the walk reads the file again");
        assert_eq!(after.hash, Some(*blake3::hash(b"bb").as_bytes()));

        super::super::scan::file_fingerprint(&path).unwrap();
        assert!(!walk().read, "a read of the same bytes leaves the hash remembered");
    }

    #[test]
    fn a_seeded_observation_does_not_restore_a_contradicted_hash() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("Module.bsl");

        std::fs::write(&path, "aa").unwrap();
        let old = content_of(&path, &path, stat(2, 2)).hash.unwrap();

        std::fs::write(&path, "bb").unwrap();
        super::super::scan::file_fingerprint(&path).unwrap();

        seed([(
            path.clone(),
            Observation {
                stat: stat(2, 1),
                hash: old,
                observed_at_ns: 10_000_000_000,
                text_revision: None,
            },
        )]);

        let got = content_of(&path, &path, stat(2, 1));
        assert!(got.read, "the walk must not trust a seeded hash after a contradicting read");
        assert_eq!(got.hash, Some(*blake3::hash(b"bb").as_bytes()));
    }

    #[test]
    fn an_in_flight_walk_does_not_publish_past_a_later_direct_read() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("Module.bsl");
        let same_stat = stat(2, 1);

        std::fs::write(&path, "aa").unwrap();
        let first = content_of(&path, &path, same_stat);

        std::fs::write(&path, "bb").unwrap();
        super::super::scan::file_fingerprint(&path).unwrap();

        let in_flight = content_of_inner(&path, &path, same_stat, || {
            std::fs::write(&path, "aa").unwrap();
            super::super::scan::file_fingerprint(&path).unwrap();
        });
        assert_eq!(in_flight.hash, Some(*blake3::hash(b"bb").as_bytes()));

        let after = content_of(&path, &path, same_stat);
        assert!(after.read, "a walk interleaved with a later direct read must not stay cached");
        assert_eq!(after.hash, first.hash);
    }

    #[test]
    fn retain_listed_from_an_earlier_walk_does_not_undo_direct_read_invalidation() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let roots = [dir.path().canonicalize().unwrap()];
        let earlier = project_model::SourceSet::scan(&roots);
        let path = roots[0].join("Module.bsl");
        let same_stat = stat(2, 1);

        std::fs::write(&path, "aa").unwrap();
        let old = *blake3::hash(b"aa").as_bytes();
        content_of_inner(&path, &path, same_stat, || {
            std::fs::write(&path, "bb").unwrap();
            super::super::scan::file_fingerprint(&path).unwrap();
            super::super::universe::file_stats_with_content_errors(&earlier, &roots);
        });

        seed([(
            path.clone(),
            Observation {
                stat: same_stat,
                hash: old,
                observed_at_ns: 10_000_000_000,
                text_revision: None,
            },
        )]);

        let got = content_of(&path, &path, same_stat);
        assert!(got.read, "neither the stale walk nor seed may reinstate the contradicted hash");
        assert_eq!(got.hash, Some(*blake3::hash(b"bb").as_bytes()));
    }

    #[test]
    fn direct_read_tracking_stays_bounded_and_blocks_seeding_on_overflow() {
        let mut mem = Memory::default();
        let a = PathBuf::from("/tmp/a.bsl");
        let b = PathBuf::from("/tmp/b.bsl");
        let c = PathBuf::from("/tmp/c.bsl");
        let h1 = *blake3::hash(b"11").as_bytes();
        let h2 = *blake3::hash(b"22").as_bytes();

        mem.record_direct_read(&a, h1, 2);
        mem.record_direct_read(&b, h1, 2);
        assert_eq!(mem.direct_reads.len(), 2);

        mem.record_direct_read(&c, h1, 2);
        assert!(mem.direct_reads.is_empty(), "overflow clears the bounded map");
        assert!(mem.seed_blocked);

        mem.seed([(
            a.clone(),
            Observation {
                stat: stat(2, 1),
                hash: h2,
                observed_at_ns: 10_000_000_000,
                text_revision: None,
            },
        )]);
        assert!(!mem.observations.contains_key(&a), "seeding stays blocked after overflow");
    }

    #[test]
    fn a_matching_direct_read_still_blocks_a_stale_seed_after_retain_listed() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let roots = [dir.path().canonicalize().unwrap()];
        let earlier = project_model::SourceSet::scan(&roots);
        let path = roots[0].join("Module.bsl");
        let same_stat = stat(2, 1);

        std::fs::write(&path, "bb").unwrap();
        let fresh = content_of(&path, &path, same_stat);
        super::super::scan::file_fingerprint(&path).unwrap();
        super::super::universe::file_stats_with_content_errors(&earlier, &roots);

        seed([(
            path.clone(),
            Observation {
                stat: same_stat,
                hash: *blake3::hash(b"aa").as_bytes(),
                observed_at_ns: 10_000_000_000,
                text_revision: None,
            },
        )]);

        let got = content_of(&path, &path, same_stat);
        assert_eq!((got.read, got.hash), (true, fresh.hash));
    }

    #[test]
    fn a_direct_read_of_another_path_does_not_discard_an_in_flight_walk() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let a = dir.path().join("A.bsl");
        let b = dir.path().join("B.bsl");
        let same_stat = stat(2, 1);

        std::fs::write(&a, "bb").unwrap();
        std::fs::write(&b, "cc").unwrap();
        let fresh = content_of_inner(&a, &a, same_stat, || {
            super::super::scan::file_fingerprint(&b).unwrap();
        });

        seed([(
            a.clone(),
            Observation {
                stat: same_stat,
                hash: *blake3::hash(b"aa").as_bytes(),
                observed_at_ns: 10_000_000_000,
                text_revision: None,
            },
        )]);

        let got = content_of(&a, &a, same_stat);
        assert!(!got.read, "an unrelated direct read must not prevent caching A");
        assert_eq!(got.hash, fresh.hash);
    }

    #[test]
    fn overlapping_walks_of_the_same_path_do_not_leave_an_older_hash_cached() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("Module.bsl");
        let same_stat = stat(2, 1);

        std::fs::write(&path, "aa").unwrap();
        content_of_inner(&path, &path, same_stat, || {
            std::fs::write(&path, "bb").unwrap();
            assert_eq!(
                content_of(&path, &path, same_stat).hash,
                Some(*blake3::hash(b"bb").as_bytes()),
            );
        });

        seed([(
            path.clone(),
            Observation {
                stat: same_stat,
                hash: *blake3::hash(b"aa").as_bytes(),
                observed_at_ns: 10_000_000_000,
                text_revision: None,
            },
        )]);

        let got = content_of(&path, &path, same_stat);
        assert_eq!(got.hash, Some(*blake3::hash(b"bb").as_bytes()));
    }

    #[test]
    fn overlapping_walks_cleared_by_retain_listed_still_block_stale_seed() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let roots = [dir.path().canonicalize().unwrap()];
        let path = roots[0].join("Module.bsl");
        let same_stat = stat(2, 1);

        std::fs::write(&path, "bb").unwrap();
        let fresh = content_of_inner(&path, &path, same_stat, || {
            assert!(content_of(&path, &path, same_stat).read);
            retain_listed(&roots, &HashSet::new());
        });

        seed([(
            path.clone(),
            Observation {
                stat: same_stat,
                hash: *blake3::hash(b"aa").as_bytes(),
                observed_at_ns: 10_000_000_000,
                text_revision: None,
            },
        )]);

        let got = content_of(&path, &path, same_stat);
        assert!(got.read);
        assert_eq!(got.hash, fresh.hash);
    }

    #[test]
    fn seed_does_not_populate_a_path_with_an_in_flight_walk() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let roots = [dir.path().canonicalize().unwrap()];
        let path = roots[0].join("Module.bsl");
        let same_stat = stat(2, 1);
        let new = Some(*blake3::hash(b"bb").as_bytes());

        std::fs::write(&path, "aa").unwrap();
        content_of_inner(&path, &path, stat(2, 2), || {
            std::fs::write(&path, "bb").unwrap();
            assert_eq!(content_of(&path, &path, same_stat).hash, new);
            retain_listed(&roots, &HashSet::new());
            seed([(
                path.clone(),
                Observation {
                    stat: same_stat,
                    hash: *blake3::hash(b"aa").as_bytes(),
                    observed_at_ns: 10_000_000_000,
                    text_revision: None,
                },
            )]);
        });

        let got = content_of(&path, &path, same_stat);
        assert_eq!((got.read, got.hash), (true, new));
    }
}
