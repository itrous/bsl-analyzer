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
/// [`base_db::content_revision`] so [`GraphBatchSnapshot`] can reuse it without
/// re-reading every `.bsl` file from disk.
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
    /// Present when this process read the `.bsl` bytes; `None` for non-`.bsl` files or
    /// observations seeded from SQLite.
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
    /// UTF-8 revision computed from the same bytes for `.bsl` files.
    pub(crate) text_revision: Option<TextRevision>,
    /// Whether this call read the file rather than reusing a remembered hash.
    pub(crate) read: bool,
}

#[derive(Default)]
struct Memory {
    next_generation: u64,
    entries: HashMap<PathBuf, Entry>,
}

#[derive(Clone, Copy)]
struct Entry {
    /// Non-zero when written or invalidated by this process; `0` for observations seeded from
    /// SQLite so an in-process read still wins over a concurrent seed.
    generation: u64,
    observation: Option<Observation>,
}

impl Memory {
    fn next_generation(&mut self) -> u64 {
        self.next_generation += 1;
        self.next_generation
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
    let before_gen = {
        let memory = super::state::lock_recover(memory());
        match memory.entries.get(canonical) {
            Some(entry) => {
                if let Some(observation) =
                    entry.observation.filter(|observation| observation.trusted_for(&stat))
                {
                    return ContentRead {
                        hash: Some(observation.hash),
                        observed_at_ns: Some(observation.observed_at_ns),
                        text_revision: observation.text_revision,
                        read: false,
                    };
                }
                entry.generation
            }
            None => 0,
        }
    };
    // Taken before the read: a write landing during the read then falls inside the racy window
    // of this observation instead of after it.
    let observed_at_ns = now_ns();
    match stdx::read_gate::read_aliased(canonical, walked) {
        Ok(bytes) => {
            let hash = *blake3::hash(&bytes).as_bytes();
            let text_revision =
                bsl_conventions::has_extension(canonical, bsl_conventions::BSL_EXTENSION).then(
                    || match std::str::from_utf8(&bytes) {
                        Ok(text) => TextRevision::Valid(base_db::content_revision(text)),
                        Err(_) => TextRevision::InvalidUtf8,
                    },
                );
            before_publish();
            let mut memory = super::state::lock_recover(memory());
            let current_gen = memory.entries.get(canonical).map_or(0, |entry| entry.generation);
            if current_gen == before_gen {
                let generation = memory.next_generation();
                memory.entries.insert(
                    canonical.to_path_buf(),
                    Entry {
                        generation,
                        observation: Some(Observation {
                            stat,
                            hash,
                            observed_at_ns,
                            text_revision,
                        }),
                    },
                );
            } else if memory
                .entries
                .get(canonical)
                .and_then(|entry| entry.observation)
                .is_some_and(|observation| observation.hash != hash)
            {
                let generation = memory.next_generation();
                if let Some(entry) = memory.entries.get_mut(canonical) {
                    entry.generation = generation;
                    entry.observation = None;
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
            let generation = memory.next_generation();
            memory.entries.insert(canonical.to_path_buf(), Entry { generation, observation: None });
            ContentRead { hash: None, observed_at_ns: None, text_revision: None, read: true }
        }
    }
}

/// Drop the remembered hash of `canonical` when a direct read of the file just found other
/// bytes. Where a stat has no change time (Windows), a write that restores the size and the
/// modification time leaves the remembered hash trusted, so every later walk would answer
/// with the old bytes and disagree with that read for good.
///
/// The entry stays occupied with a bumped generation rather than being removed, so neither a
/// later [`seed`] from SQLite nor an in-flight [`content_of`] that started before this read can
/// publish an older hash over it.
pub(crate) fn forget_if_outdated(canonical: &Path, read: &[u8; 32]) {
    let mut memory = super::state::lock_recover(memory());
    let generation = memory.next_generation();
    match memory.entries.get_mut(canonical) {
        Some(entry) => {
            entry.generation = generation;
            if entry.observation.is_some_and(|observation| observation.hash != *read) {
                entry.observation = None;
            }
        }
        None => {
            memory.entries.insert(canonical.to_path_buf(), Entry { generation, observation: None });
        }
    }
}

/// Forget remembered files under `roots` that a complete walk of those roots did not list.
pub(crate) fn retain_listed(roots: &[PathBuf], listed: &HashSet<&Path>) {
    let roots: Vec<PathBuf> = roots
        .iter()
        .map(|root| std::fs::canonicalize(root).unwrap_or_else(|_| root.clone()))
        .collect();
    super::state::lock_recover(memory()).entries.retain(|path, _| {
        listed.contains(path.as_path()) || !roots.iter().any(|root| path.starts_with(root))
    });
}

/// Remember observations persisted by an earlier process. An observation already held is
/// kept: it was taken by this process and is at least as recent.
pub(crate) fn seed(observations: impl IntoIterator<Item = (PathBuf, Observation)>) {
    let mut memory = super::state::lock_recover(memory());
    for (path, observation) in observations {
        memory
            .entries
            .entry(path)
            .or_insert(Entry { generation: 0, observation: Some(observation) });
    }
}

/// Whether a hash is remembered for `canonical`.
#[cfg(test)]
pub(crate) fn remembers(canonical: &Path) -> bool {
    super::state::lock_recover(memory())
        .entries
        .get(canonical)
        .is_some_and(|entry| entry.observation.is_some())
}

/// Forget everything remembered under `root`, as a restarted process would.
#[cfg(test)]
pub(crate) fn forget_under(root: &Path) {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    super::state::lock_recover(memory()).entries.retain(|path, _| !path.starts_with(&root));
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
}
