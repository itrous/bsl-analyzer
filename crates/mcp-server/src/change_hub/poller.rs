use super::*;

/// How long a re-arm caller waits for the hub thread's acknowledgement before
/// reporting failure. The thread only pumps events, so this is generous.
pub(super) const REARM_ACK_TIMEOUT: Duration = Duration::from_secs(30);

/// How often the hub re-checks that its declared coverage is still live.
///
/// A symlinked root retargeted in place emits no event at all, so nothing but this
/// interval bounds how long a daemon can watch a tree nobody declared any more. Thirty
/// seconds sits alongside the consumers' own reconcile cadence, and the check itself is
/// a handful of `stat` calls over a handful of targets.
pub(super) const COVERAGE_TICK_PERIOD: Duration = Duration::from_secs(30);

/// How often the fallback poll walks the targets when no watch could be set up.
pub(super) const POLL_INTERVAL: Duration = Duration::from_secs(60);

/// How many bytes one poll reads to verify contents a stat cannot vouch for.
pub(super) const VERIFY_BYTES: u64 = 32 * 1024 * 1024;

/// The fallback poll's cadence and read budget.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PollConfig {
    pub(crate) period: Duration,
    pub(crate) verify_bytes: u64,
}

impl PollConfig {
    pub(crate) const PRODUCTION: Self = Self { period: POLL_INTERVAL, verify_bytes: VERIFY_BYTES };
}

/// What the fallback poll has done, for a status to report.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct PollStatus {
    pub(super) last: Option<Instant>,
    pub(super) polls: u64,
    /// Bytes under the polled targets as of the last walk: with the read budget it bounds how
    /// long an edit that kept its size and mtime can go unnoticed.
    pub(super) bytes: u64,
}

/// What the fallback poll knows about one file.
pub(super) struct PolledFile {
    raw: PathBuf,
    stamp: (Option<SystemTime>, u64),
}

/// The fallback poll's own record of the tree: a `(mtime, len)` per file, and its OWN content
/// hash per file. The hashes answer "did this file change since the poll last read it", never
/// "does it match a baseline" — no store, no index mode, nothing a consumer owns takes part.
/// The most the blind poll's content check reads in one hold of the poller.
///
/// The budget it spends is `verify_bytes`; this is how much of it may be read before the lock
/// goes back, so a hub thread declaring a root blind waits for a slice rather than for a whole
/// file. Large enough that the per-slice overhead is noise next to the read itself.
pub(super) const VERIFY_SLICE: u64 = 256 * 1024;

#[derive(Default)]
pub(super) struct Poller {
    pub(super) files: HashMap<PathBuf, PolledFile>,
    pub(super) priority_dirs: std::collections::HashSet<PathBuf>,
    pub(super) hashes: HashMap<PathBuf, blake3::Hash>,
    verify_next: usize,
    /// A file whose reading a tick's budget cut short, resumed where it stopped.
    partial: HashMap<PathBuf, PartialRead>,
    /// The same for the first reading of a root that has just turned blind. Kept apart, because
    /// that reading and the ordinary rotation take turns, and one slot would throw the other's
    /// progress away on every turn.
    baseline_partial: HashMap<PathBuf, PartialRead>,
    /// Whose turn the next content check is while a first reading is under way.
    baseline_turn: bool,
    /// The first picture is taken. A file first read after it may have changed since the
    /// reconcile that picture stood for, and no earlier hash would show it.
    pub(super) pictured: bool,
    /// Except these: keys of a root that has just turned blind, whose first hash is the
    /// baseline and not news. That is sound only because the reconcile announcing the blindness
    /// is held back until every one of them has been read: a consumer's re-read then follows
    /// the baseline, and any edit after the baseline differs from it. Announced first, an edit
    /// landing between a consumer's re-read and the first hash became the baseline in silence.
    pub(super) unpictured: std::collections::BTreeSet<PathBuf>,
    /// Bytes the content check read in the last poll.
    #[cfg(test)]
    pub(super) last_read: u64,
    /// Stop of the thread this poller belongs to; a wait on the source pause ends when raised.
    pub(super) stop: Option<Arc<StopFlag>>,
}

/// How far the content check has read one file, and the hash so far.
struct PartialRead {
    stamp: (Option<SystemTime>, u64),
    offset: u64,
    hasher: blake3::Hasher,
}

/// What a walk saw, and where it could not look: a path it could not stat or read for
/// another reason than absence says nothing about the files below it.
#[derive(Default)]
pub(super) struct Walked {
    pub(super) files: HashMap<PathBuf, PolledFile>,
    pub(super) priority_dirs: std::collections::HashSet<PathBuf>,
    unreadable: Vec<PathBuf>,
}

/// The content check reads in pieces of this size, so a tick holds no more than one in memory.
const VERIFY_CHUNK: usize = 64 * 1024;

impl Poller {
    pub(super) fn with_stop(stop: Arc<StopFlag>) -> Self {
        Self { stop: Some(stop), ..Self::default() }
    }

    /// Every file the scope lets the hub record, keyed as the event path keys it.
    pub(super) fn walk(targets: &[WatchTarget], scope: &Scope) -> Walked {
        let mut found: Vec<(PathBuf, PathBuf, ChangeKind)> = Vec::new();
        let mut unreadable = Vec::new();
        for target in targets {
            if target.recursive {
                collect_subtree_noting(
                    &target.path,
                    &mut found,
                    Some(&mut unreadable),
                    scope.paths.exclusions(),
                );
            } else {
                if scope.is_excluded(&target.path) {
                    continue;
                }
                match std::fs::read_dir(&target.path) {
                    Ok(entries) => {
                        for entry in entries.flatten() {
                            let path = entry.path();
                            if path.is_file() {
                                found.push((
                                    resolve_as_far_as_it_goes(&path),
                                    path,
                                    ChangeKind::MaybeChanged,
                                ));
                            } else if path.is_dir() && !scope.is_excluded(&path) {
                                // In polling fallback, `declared` stays static; probe newly
                                // created `DT-INF/PROJECT.PMF`, `Configuration/Configuration.mdo`,
                                // and `src/Configuration/{Configuration.mdo,Configuration.xml}`
                                // inside immediate sibling subdirectories without recursive walks.
                                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                                let push_polled = |p: PathBuf,
                                                   found: &mut Vec<(
                                    PathBuf,
                                    PathBuf,
                                    ChangeKind,
                                )>| {
                                    if p.is_file() {
                                        found.push((
                                            resolve_as_far_as_it_goes(&p),
                                            p,
                                            ChangeKind::MaybeChanged,
                                        ));
                                    }
                                };
                                let probe_external_collection = |col_dir: &Path,
                                                                 found: &mut Vec<(
                                    PathBuf,
                                    PathBuf,
                                    ChangeKind,
                                )>| {
                                    if let Ok(entries) = std::fs::read_dir(col_dir) {
                                        for entry in entries.flatten() {
                                            let obj_dir = entry.path();
                                            if !obj_dir.is_dir() {
                                                continue;
                                            }
                                            let Some(obj_name) =
                                                obj_dir.file_name().and_then(|n| n.to_str())
                                            else {
                                                continue;
                                            };
                                            if obj_name.is_empty() || obj_name.as_bytes()[0] == b'.'
                                            {
                                                continue;
                                            }
                                            let names = bsl_conventions::DirTree::child_names(
                                                &bsl_conventions::RealFs,
                                                &obj_dir,
                                            );
                                            if let Some(mdo) =
                                                bsl_conventions::find_listed_child_stem_exact(
                                                    &obj_dir,
                                                    names.iter().map(std::ffi::OsString::as_os_str),
                                                    obj_name,
                                                    bsl_conventions::MDO_EXTENSION,
                                                )
                                            {
                                                push_polled(mdo, found);
                                            }
                                        }
                                    }
                                };
                                let probe_root_descriptors = |dir: &Path,
                                                              found: &mut Vec<(
                                    PathBuf,
                                    PathBuf,
                                    ChangeKind,
                                )>| {
                                    if let Ok(entries) = std::fs::read_dir(dir) {
                                        for entry in entries.flatten() {
                                            let child = entry.path();
                                            if child.is_file()
                                                && bsl_conventions::has_extension(
                                                    &child,
                                                    bsl_conventions::XML_EXTENSION,
                                                )
                                            {
                                                push_polled(child, found);
                                            } else if child.is_dir()
                                                && child
                                                    .file_name()
                                                    .and_then(|n| n.to_str())
                                                    .and_then(
                                                        bsl_metadata::external_object::external_collection_kind,
                                                    )
                                                    .is_some()
                                            {
                                                probe_external_collection(&child, found);
                                            }
                                        }
                                    }
                                    if let Some(cfg) = bsl_conventions::find_child_ci_in(
                                        &bsl_conventions::RealFs,
                                        dir,
                                        bsl_conventions::ConventionalName::Configuration
                                            .canonical(),
                                    ) {
                                        if let Some(mdo) = bsl_conventions::find_child_ci_in(
                                            &bsl_conventions::RealFs,
                                            &cfg,
                                            bsl_conventions::ConventionalName::ConfigurationMdo
                                                .canonical(),
                                        ) {
                                            push_polled(mdo, found);
                                        }
                                    }
                                };
                                if bsl_conventions::conventional_of(name)
                                    == Some(bsl_conventions::ConventionalName::DtInf)
                                {
                                    if let Some(pmf) = bsl_conventions::find_child_ci_in(
                                        &bsl_conventions::RealFs,
                                        &path,
                                        bsl_conventions::ConventionalName::ProjectPmf.canonical(),
                                    ) {
                                        push_polled(pmf, &mut found);
                                    }
                                } else if bsl_conventions::conventional_of(name)
                                    == Some(bsl_conventions::ConventionalName::Configuration)
                                {
                                    if let Some(mdo) = bsl_conventions::find_child_ci_in(
                                        &bsl_conventions::RealFs,
                                        &path,
                                        bsl_conventions::ConventionalName::ConfigurationMdo
                                            .canonical(),
                                    ) {
                                        push_polled(mdo, &mut found);
                                    }
                                } else if name.eq_ignore_ascii_case("src") {
                                    probe_root_descriptors(&path, &mut found);
                                } else if bsl_metadata::external_object::external_collection_kind(
                                    name,
                                )
                                .is_some()
                                {
                                    probe_external_collection(&path, &mut found);
                                } else if scope.sibling_parents.iter().any(|sp| sp.is(&target.path))
                                {
                                    if let Some(dt_inf) = bsl_conventions::find_child_ci_in(
                                        &bsl_conventions::RealFs,
                                        &path,
                                        bsl_conventions::ConventionalName::DtInf.canonical(),
                                    ) {
                                        if let Some(pmf) = bsl_conventions::find_child_ci_in(
                                            &bsl_conventions::RealFs,
                                            &dt_inf,
                                            bsl_conventions::ConventionalName::ProjectPmf
                                                .canonical(),
                                        ) {
                                            push_polled(pmf, &mut found);
                                        }
                                    }
                                    probe_root_descriptors(&path, &mut found);
                                    if let Some(src) = bsl_conventions::find_child_ci_in(
                                        &bsl_conventions::RealFs,
                                        &path,
                                        "src",
                                    ) {
                                        probe_root_descriptors(&src, &mut found);
                                    }
                                }
                            }
                        }
                    }
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        unreadable.push(target.path.clone());
                    }
                    Err(_) => {}
                }
            }
        }
        let mut files = HashMap::new();
        for (canonical, raw, _) in found.into_iter().filter(|(_, raw, _)| scope.may_record(raw)) {
            match std::fs::metadata(&raw) {
                Ok(meta) => {
                    let stamp = (meta.modified().ok(), meta.len());
                    files.insert(canonical, PolledFile { raw, stamp });
                }
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => unreadable.push(raw),
                Err(_) => {}
            }
        }
        let mut priority_dirs = std::collections::HashSet::new();
        for target in targets {
            if !target.recursive {
                // Record Designer companion object directories (`<Name>/` beside `<Name>.xml`)
                // inside non-recursive watched external roots so polling detects staged
                // Designer exports when `<Name>/` appears after `<Name>.xml`.
                if let Ok(entries) = std::fs::read_dir(&target.path) {
                    for entry in entries.flatten() {
                        let p = entry.path();
                        if p.is_file()
                            && bsl_conventions::has_extension(&p, bsl_conventions::XML_EXTENSION)
                            && scope.may_record(&p)
                        {
                            let obj_dir = p.with_extension("");
                            if obj_dir.is_dir() {
                                priority_dirs.insert(resolve_as_far_as_it_goes(&obj_dir));
                            }
                        }
                    }
                }
            }
        }
        for cfg_dir in &scope.config_dirs {
            for rel in ["cfe", "Расширения", "src/cfe", "epf", "src/epf", "erf", "src/erf"]
            {
                let candidate = cfg_dir.declared().join(rel);
                if candidate.is_dir() {
                    priority_dirs.insert(resolve_as_far_as_it_goes(&candidate));
                }
            }
        }
        Walked { files, priority_dirs, unreadable }
    }

    /// One poll: what moved since the last one, by stat and then by content within `budget`
    /// bytes. `map_only` takes the first picture and reports nothing.
    pub(super) fn poll(
        &mut self,
        targets: &[WatchTarget],
        scope: &Scope,
        budget: u64,
        map_only: bool,
    ) -> Vec<(PathBuf, PathBuf, ChangeKind)> {
        let now = Self::walk(targets, scope);
        self.take(now, budget, map_only)
    }

    /// [`Self::poll`] over a walk already taken.
    pub(super) fn take(
        &mut self,
        now: Walked,
        budget: u64,
        map_only: bool,
    ) -> Vec<(PathBuf, PathBuf, ChangeKind)> {
        let Walked { files: mut now, priority_dirs: now_priority_dirs, unreadable } = now;
        // A file under a path the walk could not look into is not gone: it keeps its last
        // stamp until the walk can see it again.
        for (key, old) in &self.files {
            if !now.contains_key(key) && unreadable.iter().any(|path| old.raw.starts_with(path)) {
                now.insert(key.clone(), PolledFile { raw: old.raw.clone(), stamp: old.stamp });
            }
        }
        let mut records = Vec::new();
        if !map_only {
            for dir in now_priority_dirs.symmetric_difference(&self.priority_dirs) {
                records.push((dir.clone(), dir.clone(), ChangeKind::SubtreeRemoved));
            }
            for (key, file) in &now {
                if self.files.get(key).is_none_or(|old| old.stamp != file.stamp) {
                    records.push((key.clone(), file.raw.clone(), ChangeKind::MaybeChanged));
                }
            }
            for (key, old) in &self.files {
                if !now.contains_key(key) {
                    records.push((key.clone(), old.raw.clone(), ChangeKind::MaybeRemoved));
                }
            }
        }
        self.priority_dirs = now_priority_dirs;
        self.hashes.retain(|key, _| now.contains_key(key));
        self.unpictured.retain(|key| now.contains_key(key));
        self.partial.retain(|key, _| now.contains_key(key));
        self.baseline_partial.retain(|key, _| now.contains_key(key));
        self.files = now;
        self.verify(budget, &mut records);
        if map_only {
            self.pictured = true;
        }
        records
    }

    /// Read the next files in turn, no more than `budget` bytes in all and at least some of
    /// one file, and report those whose bytes changed since this poll last read them. A file
    /// larger than what is left of the budget is read across ticks. A file read for the first
    /// time after the picture is reported too — it may have changed unseen before that
    /// reading — and a change is reported once: the new hash replaces the old one.
    ///
    /// While a root that has just turned blind is being read for the first time, that reading
    /// and the ordinary rotation take turns: the first reading is what its reconcile waits for,
    /// and the rotation is what finds edits in every root already read — neither waits for the
    /// other to finish.
    pub(super) fn verify(
        &mut self,
        budget: u64,
        records: &mut Vec<(PathBuf, PathBuf, ChangeKind)>,
    ) {
        let mut keys: Vec<PathBuf> = self.files.keys().cloned().collect();
        keys.sort();
        let (baseline, settled): (Vec<PathBuf>, Vec<PathBuf>) =
            keys.into_iter().partition(|key| self.unpictured.contains(key));
        let mut left = budget.max(1);
        let baseline_turn = if baseline.is_empty() {
            false
        } else if settled.is_empty() {
            true
        } else {
            self.baseline_turn = !self.baseline_turn;
            self.baseline_turn
        };
        if baseline_turn {
            for key in &baseline {
                if left == 0 || !self.read_one(key, true, &mut left, records) {
                    break;
                }
            }
        } else {
            let mut visited = 0;
            while visited < settled.len() && left > 0 {
                let index = self.verify_next % settled.len();
                if !self.read_one(&settled[index], false, &mut left, records) {
                    break;
                }
                self.verify_next = index + 1;
                visited += 1;
            }
        }
        #[cfg(test)]
        {
            self.last_read = budget.max(1) - left;
        }
    }

    /// Read `key` on from where its slot stopped. `false` when the budget ran out inside it.
    fn read_one(
        &mut self,
        key: &PathBuf,
        baseline: bool,
        left: &mut u64,
        records: &mut Vec<(PathBuf, PathBuf, ChangeKind)>,
    ) -> bool {
        let (raw, stamp) = {
            let file = &self.files[key];
            (file.raw.clone(), file.stamp)
        };
        let slots = if baseline { &mut self.baseline_partial } else { &mut self.partial };
        let mut reading = match slots.remove(key) {
            Some(partial) if partial.stamp == stamp => partial,
            _ => PartialRead { stamp, offset: 0, hasher: blake3::Hasher::new() },
        };
        match Self::read_some(&raw, &mut reading, left, self.stop.as_deref()) {
            // Unreadable now: nothing to compare, and the stat walk still sees it. Nor is there
            // a baseline to take, so the reading that does succeed later is news, not one.
            ReadStep::Unreadable => {
                self.unpictured.remove(key);
                true
            }
            // A pause on this path stops only this path, not the verification of every other
            // root: keep its partial progress and let the caller move on to the next key.
            ReadStep::Paused => {
                slots.insert(key.clone(), reading);
                true
            }
            ReadStep::Partial => {
                slots.insert(key.clone(), reading);
                false
            }
            ReadStep::Done => {
                let hash = reading.hasher.finalize();
                let already = records.iter().any(|(recorded, _, _)| recorded == key);
                let changed = match self.hashes.insert(key.clone(), hash) {
                    Some(previous) => previous != hash,
                    None => {
                        // Taken off the list whatever the picture says, so one silent
                        // reading is all a key ever gets.
                        let covered = self.unpictured.remove(key);
                        self.pictured && !covered
                    }
                };
                if changed && !already {
                    records.push((key.clone(), raw, ChangeKind::MaybeChanged));
                }
                true
            }
        }
    }

    /// Every file of the roots that turned blind has been read once, or could not be.
    pub(super) fn baseline_complete(&self) -> bool {
        !self.files.keys().any(|key| self.unpictured.contains(key))
    }

    /// Read on from `reading.offset`, at most `left` bytes, into its hash.
    fn read_some(
        path: &Path,
        reading: &mut PartialRead,
        left: &mut u64,
        stop: Option<&StopFlag>,
    ) -> ReadStep {
        use std::io::{Read, Seek, SeekFrom};
        let cancelled = || stop.is_some_and(StopFlag::is_raised);
        if cancelled() {
            return ReadStep::Unreadable;
        }
        // Never wait for a source pause under the poller lock: the caller skips this key for
        // now so the other roots keep being verified.
        let mut file = match stdx::read_gate::open_unless_paused(path) {
            Ok(Some(file)) => file,
            Ok(None) => return ReadStep::Paused,
            Err(_) => return ReadStep::Unreadable,
        };
        let Ok(mut seek) = file.seek(SeekFrom::Start(reading.offset)) else {
            return ReadStep::Unreadable;
        };
        let _ = &mut seek;
        let mut buffer = vec![0u8; VERIFY_CHUNK];
        loop {
            if cancelled() {
                return ReadStep::Unreadable;
            }
            if *left == 0 {
                let at_end = reading.offset >= reading.stamp.1
                    && file.read(&mut [0u8]).is_ok_and(|read| read == 0);
                return if at_end { ReadStep::Done } else { ReadStep::Partial };
            }
            let want = buffer.len().min(usize::try_from(*left).unwrap_or(usize::MAX));
            let read = match file.read(&mut buffer[..want]) {
                Ok(read) => read,
                Err(_) => return ReadStep::Unreadable,
            };
            if read == 0 {
                return ReadStep::Done;
            }
            reading.hasher.update(&buffer[..read]);
            reading.offset += read as u64;
            *left -= read as u64;
        }
    }

    pub(super) fn bytes(&self) -> u64 {
        self.files.values().map(|file| file.stamp.1).sum()
    }
}

enum ReadStep {
    Done,
    Partial,
    Paused,
    Unreadable,
}
