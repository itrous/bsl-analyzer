use super::*;

/// The in-memory half of a carrier snapshot (see [`SearchEngine::capture_carriers`]).
pub struct CarrierCapture {
    roots: Option<WorkspaceRoots>,
    overlay_entries: HashSet<FileKey>,
    unread: HashSet<FileKey>,
    serves_external_baseline: bool,
    db_path: PathBuf,
}

impl CarrierCapture {
    /// Where the caller opens the reader [`Self::complete`] takes.
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Phase two: the store's carriers, read through `reader` — never the live connection.
    /// The manifest counts only when this engine serves an external baseline, as in the
    /// engine's own carrier read.
    pub fn complete(self, reader: &Store) -> Result<CarrierSnapshot, SearchError> {
        let carriers = crate::key_carriers::CarrierKeys {
            store_rows: reader
                .all_files_in_collection("code")?
                .into_iter()
                .map(|(key, _hash)| key)
                .collect(),
            overlay_entries: self.overlay_entries,
            unread: self.unread,
            fingerprints: reader.overlay_fingerprint_keys()?,
            manifest: if self.serves_external_baseline {
                reader
                    .load_baseline_manifest_fingerprints("code")?
                    .unwrap_or_default()
                    .into_keys()
                    .collect()
            } else {
                HashSet::new()
            },
        };
        Ok(CarrierSnapshot { roots: self.roots, carriers })
    }
}

/// Every key any carrier knows, with the root table it was read under.
pub struct CarrierSnapshot {
    roots: Option<WorkspaceRoots>,
    carriers: crate::key_carriers::CarrierKeys,
}

impl CarrierSnapshot {
    pub fn known_keys(&self) -> HashSet<FileKey> {
        self.carriers.all_keys()
    }

    /// The keys under `dirs` whose files are proven gone (see
    /// [`SearchEngine::vanished_workspace_keys`]).
    pub fn vanished_keys(&self, dirs: &[PathBuf]) -> Vec<FileKey> {
        match &self.roots {
            Some(roots) => vanished_keys_in(roots, &self.carriers, dirs),
            None => Vec::new(),
        }
    }

    /// The keys a drain's removals name: `removed_paths` are the exact paths it reported
    /// gone, `removed_subtrees` are the paths under which every indexed file is gone.
    /// `reader` is the store half the caller opened — the journal is read through it, off the
    /// engine lock, like the carriers themselves.
    ///
    /// A path the journal holds is answered by the journal ALONE: the spelling names the key
    /// its file was indexed under, and re-attribution now would name a different one — which
    /// is exactly the defect the pair exists to close (github#192). That answer is gated by
    /// the absence proof, so removing a link whose target lives takes nothing with it. A path
    /// the journal does not hold falls back to attribution, with the event-driven meaning it
    /// had before the journal existed.
    pub fn removal_keys(
        &self,
        reader: &Store,
        removed_paths: &[PathBuf],
        removed_subtrees: &[PathBuf],
    ) -> Result<Vec<FileKey>, SearchError> {
        let Some(roots) = &self.roots else {
            return Ok(Vec::new());
        };
        let mut keys = self.vanished_keys(removed_subtrees);
        let mut seen: HashSet<FileKey> = keys.iter().cloned().collect();
        for spelling in removal_spellings(roots, removed_subtrees) {
            for key in reader
                .path_spelling_key(&spelling, "code")?
                .into_iter()
                .chain(reader.path_spellings_under(&spelling, "code")?)
            {
                if !seen.contains(&key) && proven_absent_key(roots, &key) {
                    seen.insert(key.clone());
                    keys.push(key);
                }
            }
        }
        for key in removed_path_keys(roots, reader, removed_paths)? {
            if seen.insert(key.clone()) {
                keys.push(key);
            }
        }
        Ok(keys)
    }
}

/// The store key of a workspace `.bsl` file under `roots`, or `None` when it is not a `.bsl`
/// or lies outside every registered root (see [`SearchEngine::workspace_file_key`]).
///
/// A thin projection over [`WorkspaceRoots::file_key`], which owns the role branch: this computes
/// the two spellings and the target's role — the only two facts the branch needs, and both read
/// off the path rather than the table — and hands them over.
///
/// The role branch has ONE home, and this adapter is it; attribution as a whole does not, and does
/// not have to. [`WorkspaceRoots::root_of`] is called directly elsewhere, legitimately — on the
/// output of the shared walk, which admits only files whose two spellings agree by role, and on
/// canonical paths, which have no role at all. What no caller may do is rank a canonical target
/// that does not take part in attribution: for a `.bsl`-spelled link onto a non-source target that
/// is a key the walk FORBIDS to exist, and the publisher used to mint one by calling `root_of`
/// directly (github#278).
pub fn workspace_file_key_in(roots: &WorkspaceRoots, path: &Path) -> Option<FileKey> {
    if !bsl_conventions::has_extension(path, bsl_conventions::BSL_EXTENSION) {
        return None;
    }
    let (walked, canonical) = roots.spellings_of(path);
    // A `.bsl`-spelled link may resolve to a non-source target — by role, or by not being
    // a regular file at all (a directory spelled `.bsl`). A key under such a target's root
    // would be one that is FORBIDDEN to exist (the walk drops such files), so canonical
    // attribution is meaningless there; the walked spelling is the only key the file could
    // ever have been indexed under — the key a removal must reach. A GONE target still
    // attributes canonically: it was a file if it was anything, and the removal path needs
    // the last known spelling.
    let target_is_source = project_model::file_role(&canonical) == project_model::FileRole::Source
        && match std::fs::metadata(&canonical) {
            Ok(metadata) => metadata.is_file(),
            Err(_) => true,
        };
    roots.file_key(&walked, &canonical, target_is_source)
}

/// Whether the indexed file at this path is PROVEN to be gone, as opposed to merely unreadable.
///
/// Following links, because a link whose target is deleted is deleted as far as anything
/// reading the file is concerned. `NotADirectory` counts too: a path whose parent is a file
/// cannot exist. So does anything that is not a regular file — a directory now standing at
/// the path is not the file the walk indexed, and the walk would never index it. Everything
/// else — a permission error, a momentary race — is an unanswered question, and an
/// unanswered question is not evidence of deletion.
pub(super) fn proven_absent(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(metadata) => !metadata.is_file(),
        Err(err) => {
            matches!(err.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory)
        }
    }
}

/// The spellings a removal of one of `paths` can arrive under: the path as given on disk,
/// and its canonical counterpart while one still resolves. Both are recorded at index time
/// (the walk has both sides), so both are tried when a removal asks who the spelling was.
pub(super) fn removal_spellings(roots: &WorkspaceRoots, paths: &[PathBuf]) -> Vec<String> {
    let mut spellings = Vec::new();
    let mut seen = HashSet::new();
    for path in paths {
        let (walked, canonical) = roots.spellings_of(path);
        for spelling in [walked, canonical] {
            let rendered = spelling.to_string_lossy().into_owned();
            if !rendered.is_empty() && seen.insert(rendered.clone()) {
                spellings.push(rendered);
            }
        }
    }
    spellings
}

/// The keys a drain's removed PATHS name, with the journal answering for a spelling it holds
/// and attribution for a spelling it does not.
///
/// A path the journal holds is answered by the journal alone: the spelling names the key its
/// file was indexed under, and re-attribution now would name a different one — which is the
/// defect the pair exists to close (github#192). The journal answer is gated by the absence
/// proof, so removing a link whose target lives takes nothing with it. A spelling the journal
/// does not hold keeps the event-driven attribution it had before the journal existed: a store
/// whose journal has not been populated yet behaves exactly as it used to.
pub fn removed_path_keys(
    roots: &WorkspaceRoots,
    reader: &Store,
    removed_paths: &[PathBuf],
) -> Result<Vec<FileKey>, SearchError> {
    let mut keys = Vec::new();
    let mut seen: HashSet<FileKey> = HashSet::new();
    for path in removed_paths {
        let mut recorded = None;
        for spelling in removal_spellings(roots, std::slice::from_ref(path)) {
            if let Some(key) = reader.path_spelling_key(&spelling, "code")? {
                recorded = Some(key);
                break;
            }
        }
        match recorded {
            Some(key) => {
                if proven_absent_key(roots, &key) && seen.insert(key.clone()) {
                    keys.push(key);
                }
            }
            None => {
                if let Some(key) = workspace_file_key_in(roots, path) {
                    if seen.insert(key.clone()) {
                        keys.push(key);
                    }
                }
            }
        }
    }
    Ok(keys)
}

/// Whether the file `key` names is proven gone, through the spelling a reader opens it by.
pub(super) fn proven_absent_key(roots: &WorkspaceRoots, key: &FileKey) -> bool {
    roots.resolve(key).is_some_and(|path| proven_absent(&path))
}

/// The keys under `dirs` whose files are proven gone, attributed by the DECLARED spellings
/// alone and chosen from every carrier (see [`SearchEngine::vanished_workspace_keys`]).
pub(super) fn vanished_keys_in(
    roots: &WorkspaceRoots,
    carriers: &crate::key_carriers::CarrierKeys,
    dirs: &[PathBuf],
) -> Vec<FileKey> {
    // Attributed by the DECLARED spellings alone: the directory is gone, so there is
    // nothing left on disk to canonicalise, and its keys were spelled the way the walk
    // reached it.
    //
    // Two kinds of key go with a directory, and attribution alone finds only the first.
    // It answers "which root owns this file", and a root owns no file at its own path,
    // so a directory that IS a root — an extension deleted whole, a configuration that
    // is the workspace — attributes to nothing at all. Its keys are its root's.
    let mut prefixes: Vec<FileKey> = Vec::new();
    let mut swallowed_roots: HashSet<String> = HashSet::new();
    for dir in dirs {
        let walked = if dir.is_absolute() {
            dir.clone()
        } else {
            roots.configuration().unwrap_or_else(|| roots.workspace()).join(dir)
        };
        // Both spellings, for the same reason point removal canonicalises: a root
        // declared through a link owns the files physically under its target, and the
        // declared path alone would hand the subtree to the enclosing alias root —
        // whose keys are not the ones in the store.
        let canonical = crate::workspace_roots::canonical_spelling(&walked);
        prefixes.extend(roots.root_of_declared(&walked));
        prefixes.extend(roots.root_of(&walked, &canonical));
        swallowed_roots.extend(
            roots
                .entries()
                .filter(|(_, declared)| {
                    declared.starts_with(&walked) || declared.starts_with(&canonical)
                })
                .map(|(id, _)| id.to_owned()),
        );
        // A root declared THROUGH a link keeps its declared spelling, while its files —
        // and the roots registered under its target — are spelled from the target, which
        // the table captured when it was built. When the target is what got deleted, the
        // removed path is the root's declared spelling (or a path inside it), and the
        // nested roots match neither spelling of it: their keys would be left behind,
        // spelled as the walk saw them through the link that is now gone (github#190).
        // The nested roots are read from the table for exactly that reason — the disk can
        // no longer say where the link led. Candidates only: every key is still proven
        // gone file by file below.
        for (_, declared, target) in roots.entries_with_canonical() {
            if declared != walked && !crate::workspace_roots::starts_at(&walked, declared) {
                continue;
            }
            swallowed_roots.extend(
                roots
                    .entries_with_canonical()
                    .filter(|(_, nested_declared, nested_canonical)| {
                        crate::workspace_roots::starts_at(nested_declared, target)
                            || crate::workspace_roots::starts_at(nested_canonical, target)
                    })
                    .map(|(nested_id, _, _)| nested_id.to_owned()),
            );
        }
    }
    if prefixes.is_empty() && swallowed_roots.is_empty() {
        return Vec::new();
    }
    carriers
        .all_keys()
        .into_iter()
        .filter(|key| {
            swallowed_roots.contains(&key.root_id)
                || prefixes.iter().any(|prefix| key.is_under(prefix))
        })
        .filter(|key| roots.resolve(key).is_some_and(|path| proven_absent(&path)))
        .collect()
}

impl SearchEngine {
    /// The store key of a workspace `.bsl` file, or `None` when it is not a
    /// `.bsl` or lies outside every registered root. Shared by the workspace
    /// point-update entry points.
    ///
    /// A relative path is taken as configuration-relative — that is the only reading
    /// available, and the callers that pass one have already stripped the prefix
    /// themselves. The canonical spelling is what attribution ranks roots by, which
    /// is why [`WorkspaceRoots::root_of`] takes two; both come from the one procedure
    /// [`WorkspaceRoots::spellings_of`], so a `.bsl` and a descriptor cannot be
    /// attributed by different rules.
    pub fn workspace_file_key(&self, path: &Path) -> Option<FileKey> {
        workspace_file_key_in(self.workspace_roots.as_ref()?, path)
    }

    /// Phase one of a carrier snapshot: the in-memory carriers, read under the caller's
    /// engine lock. The store's carriers are read by [`CarrierCapture::complete`] through a
    /// connection of the caller's own, off every lock — reading every stored key under the
    /// engine mutex is what used to park every request behind a whole-store load.
    pub fn capture_carriers(&self) -> Result<CarrierCapture, SearchError> {
        let (overlay_entries, unread) = self
            .workspace_overlay_cache
            .lock()
            .map_err(|e| SearchError::Index(format!("workspace overlay cache lock error: {e}")))?
            .known_keys();
        Ok(CarrierCapture {
            roots: self.workspace_roots.clone(),
            overlay_entries,
            unread,
            serves_external_baseline: self.serves_external_baseline,
            db_path: self.store.db_path().to_path_buf(),
        })
    }

    /// Remove one workspace `.bsl` file after a local deletion, closing every path a
    /// stale hit could survive:
    /// - drops its `files` row and cascaded `chunks`/FTS rows from the store;
    /// - hides a baseline (Postgres-mode) copy of the same path in the overlay so it
    ///   cannot resurrect the file;
    /// - marks the path dirty in the in-memory overlay cache so a cached entry stops
    ///   serving stale hits on the next refresh (`refresh_dirty_paths` hides a gone file);
    /// - evicts exactly the deleted chunks' vectors from the live index incrementally.
    ///
    /// The store deletion bumps `embedding_generation` (via the delete triggers), so the
    /// persisted vector sidecar already invalidates and a cold start rebuilds — this path
    /// deliberately does NOT reload every embedding or re-persist the sidecar. Returns
    /// whether the path was a workspace `.bsl`.
    pub fn remove_workspace_path(&mut self, path: impl AsRef<Path>) -> Result<bool, SearchError> {
        let path = path.as_ref();
        // The journal speaks for a spelling it holds, alone: it names the key the file was
        // indexed under, while re-attribution now would name a different one — that is the
        // whole reason the pair is kept (github#192). Its answer is gated by the absence
        // proof, so a link removed while its target lives takes nothing with it.
        if let Some(recorded) = self.recorded_spelling_key(path)? {
            let roots = self.workspace_roots.as_ref().expect("a recorded spelling has a table");
            if proven_absent_key(roots, &recorded) {
                self.remove_workspace_key(&recorded)?;
            }
            return Ok(true);
        }
        // No record: the spelling is answered by attribution with its event-driven meaning,
        // exactly as before the journal existed.
        let Some(key) = self.workspace_file_key(path) else {
            return Ok(false);
        };
        self.remove_workspace_key(&key)?;
        Ok(true)
    }

    /// The journal's answer for the spellings `path` can arrive under — the path as given and
    /// its canonical counterpart while one still resolves.
    pub(super) fn recorded_spelling_key(
        &self,
        path: &Path,
    ) -> Result<Option<FileKey>, SearchError> {
        let Some(roots) = self.workspace_roots.as_ref() else {
            return Ok(None);
        };
        for spelling in removal_spellings(roots, &[path.to_path_buf()]) {
            if let Some(key) = self.store.path_spelling_key(&spelling, "code")? {
                return Ok(Some(key));
            }
        }
        Ok(None)
    }

    /// Record the spellings a path was indexed under: the one given, and its canonical
    /// counterpart while it resolves.
    ///
    /// Called where an index WRITE happens, not where a query does: the journal describes the
    /// generation this store serves, and a lookup has no business extending it (github#192).
    pub fn record_workspace_path_spelling(
        &self,
        path: &Path,
        key: &FileKey,
    ) -> Result<(), SearchError> {
        let Some(roots) = self.workspace_roots.as_ref() else {
            return Ok(());
        };
        let (walked, canonical) = roots.spellings_of(path);
        self.record_workspace_spellings(key, &[walked.as_path(), canonical.as_path()])
    }

    /// [`Self::record_workspace_path_spelling`] for spellings the caller already holds — a
    /// walk has both sides in hand, and re-deriving the canonical one would read a disk the
    /// walk no longer describes.
    pub fn record_workspace_spellings(
        &self,
        key: &FileKey,
        spellings: &[&Path],
    ) -> Result<(), SearchError> {
        let mut records: Vec<(String, FileKey)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for spelling in spellings {
            let rendered = spelling.to_string_lossy().into_owned();
            if !rendered.is_empty() && seen.insert(rendered.clone()) {
                records.push((rendered, key.clone()));
            }
        }
        self.store.record_path_spellings("code", &records)
    }

    /// [`Self::remove_workspace_path`] for a caller that already holds the store
    /// key. A key read back from the store must NOT be re-attributed: its path is
    /// relative to its own root, and re-deriving it from the workspace would hand
    /// an extension's file to the configuration and leave the real row in place.
    pub fn remove_workspace_key(&mut self, key: &FileKey) -> Result<(), SearchError> {
        // A manifest this engine cannot read is not evidence of "no baseline copy": guessing
        // `false` would skip the hiding that stops the copy from being served.
        let has_baseline =
            self.dispatched_manifest_fingerprints()?.is_some_and(|m| m.contains_key(key));
        self.remove_workspace_key_with(key, has_baseline)
    }

    /// Drop the indexed files under `dirs` that are no longer on disk, across every carrier.
    ///
    /// A vanished directory arrives as ONE event naming the directory itself, while the files
    /// that went with it are never named — the walk that would have enumerated them is
    /// exactly what is no longer possible. Point removal cannot express this: it keys through
    /// [`Self::workspace_file_key`], which answers `None` for anything that is not a `.bsl`,
    /// so a call on a directory is silently a no-op.
    ///
    /// Each candidate key is then checked against disk INDIVIDUALLY rather than trusting the
    /// event or the state of the directory itself. Both of those are too coarse to be
    /// trusted with a whole subtree: an event says what was true when it fired, and a
    /// directory that is back says nothing about which of its files came back with it. The
    /// key's own file is the only thing that answers the question actually being asked.
    /// Anything that is not a proven absence — a permission error, a race — keeps its key.
    ///
    /// Callers pass every path a batch reported gone, not just the ones that look like
    /// directories: the answer for a path that really was a file is simply an empty
    /// candidate set, since no key lives strictly under it. Taking them together is what
    /// keeps this to ONE reading of the carriers per batch.
    ///
    /// Candidates come from every carrier for the same reason a reconcile does (see
    /// [`Self::carrier_keys`]): against a remote baseline there are no local rows at all.
    /// Returns the number of removed keys.
    pub fn remove_vanished_under(&mut self, dirs: &[PathBuf]) -> Result<usize, SearchError> {
        let candidates = self.vanished_workspace_keys(dirs)?;
        self.remove_workspace_keys(candidates)
    }

    /// Materialize subtree removals, including filesystem absence checks, before a caller enters
    /// its publication barrier.
    pub fn vanished_workspace_keys(&self, dirs: &[PathBuf]) -> Result<Vec<FileKey>, SearchError> {
        let Some(roots) = self.workspace_roots.as_ref() else {
            return Ok(Vec::new());
        };
        let mut candidates = vanished_keys_in(roots, &self.carrier_keys()?, dirs);
        let mut seen: HashSet<FileKey> = candidates.iter().cloned().collect();
        // The journal answers what attribution no longer can — the key a removed spelling was
        // indexed under — and the absence proof gates every journal answer, so a spelling whose
        // file lives on (a link removed while its target stays) takes nothing with it
        // (github#192).
        for spelling in removal_spellings(roots, dirs) {
            let recorded = self
                .store
                .path_spelling_key(&spelling, "code")?
                .into_iter()
                .chain(self.store.path_spellings_under(&spelling, "code")?);
            for key in recorded {
                if !seen.contains(&key) && proven_absent_key(roots, &key) {
                    seen.insert(key.clone());
                    candidates.push(key);
                }
            }
        }
        Ok(candidates)
    }

    /// Apply an already-materialized removal set without further filesystem probes.
    pub fn remove_workspace_keys(
        &mut self,
        candidates: Vec<FileKey>,
    ) -> Result<usize, SearchError> {
        let lifecycle_batch = Batch::new(self.store.db_path(), Reason::FileDeleted);
        let result = lifecycle_batch.context().in_scope(|| {
            let carriers = self.carrier_keys()?;
            let hidden = match self.workspace_overlay_cache.lock() {
                Ok(cache) => cache.hidden_keys(),
                Err(error) => {
                    tracing::warn!("failed to read overlay hidings for a removal batch: {error}");
                    HashSet::new()
                }
            };
            let batch = self.remove_key_batch(candidates, &carriers, &hidden);
            if let Some(error) = batch.first_error {
                return Err(SearchError::Index(format!(
                    "removal batch cleared {} keys and failed on {}; first failure: {error}",
                    batch.removed, batch.failed
                )));
            }
            Ok(batch.removed)
        });
        lifecycle_batch.finish(if result.is_ok() { Outcome::Completed } else { Outcome::Failed });
        result
    }

    /// Snapshot every known workspace key from all carriers for an external reconcile plan.
    pub fn known_workspace_keys(&self) -> Result<HashSet<FileKey>, SearchError> {
        Ok(self.carrier_keys()?.all_keys())
    }

    /// [`Self::remove_workspace_key`] with the baseline evidence already resolved, so a batch
    /// caller loads the manifest once instead of once per key.
    ///
    /// The store row goes LAST, after every step that can fail. That row is what a reconcile
    /// selects the key by, so dropping it first would turn any later failure into a silent
    /// loss: the retry mark reaches the overlay alone, and the chunk ids the vector eviction
    /// needs come from the row itself. Leaving it in place instead makes the very next
    /// reconcile pick the key up exactly where this pass left it.
    ///
    /// One window stays open and is accepted knowingly: if the final row delete fails after
    /// the vectors are out, a file that turns out to still exist (a removal event that lied,
    /// or a delete-and-recreate) keeps its row and loses its vectors until a rebuild — the
    /// point refresh finds it equal to the baseline and reindexes nothing. Closing it needs
    /// atomicity between an in-memory index and SQLite, which does not exist here; every
    /// other order merely moves the window (evicting after the row delete strands vectors
    /// with no row left to find them by).
    pub(super) fn remove_workspace_key_with(
        &mut self,
        key: &FileKey,
        has_baseline: bool,
    ) -> Result<(), SearchError> {
        // The retry obligation comes FIRST: every operation below can fail, and returning
        // early without the mark would leave no signal for the point path — while the rows
        // still tell the old story. A poisoned lock is a dead process, not a key state, but
        // it does mean the obligation was not recorded, so it is not a success either.
        {
            let mut cache = self.workspace_overlay_cache.lock().map_err(|e| {
                SearchError::Index(format!("workspace overlay cache lock error: {e}"))
            })?;
            // The removal records its mark and its hiding; the MODE is not flipped here, for
            // the same reason as in `mark_workspace_key_dirty` — a removal is not a feeder
            // either, and the boot reconcile runs long before any sink exists (github#186).
            cache.mark_dirty_path(key.clone());
        }
        // Collected before the row goes, because the row is where they live.
        let chunk_ids = self.store.chunk_ids_for_file("code", &key.root_id, &key.path)?;
        // The dead file's fingerprint row must not survive it: the dirty mark dies with the
        // process, and a namesake recreated at the same (len, mtime, canonical) would inherit
        // the "verified" claim across a restart.
        self.store.delete_overlay_fingerprint_entries(std::slice::from_ref(key))?;
        {
            // The deletion is proven, so drop the overlay entry at once — the point refresh
            // would read a root that vanished WITH the file as "unreachable, retry" and leave
            // a ghost entry. The mark still re-checks the disk: if the event lied, the next
            // point pass republishes the live file.
            let mut cache = self.workspace_overlay_cache.lock().map_err(|e| {
                SearchError::Index(format!("workspace overlay cache lock error: {e}"))
            })?;
            cache.remove_known_deleted(key, has_baseline);
        }
        // Second to last, right before the row that names the chunks: evicting earlier would
        // strip a file of its vectors on any LATER failure, and a removal event that turns out
        // to have lied leaves the file unchanged on disk — so the point refresh settles it as
        // equal to the baseline, reindexes nothing, and the vectors never come back.
        for id in chunk_ids {
            #[cfg(test)]
            if FORCE_VECTOR_REMOVE_ERROR.with(std::cell::Cell::get) {
                return Err(SearchError::Index("forced vector removal failure".to_owned()));
            }
            if let Err(error) = self.index.remove(id) {
                self.observe_live_index("live_index_evicted", Reason::FileDeleted, Outcome::Failed);
                return Err(error);
            }
        }
        self.observe_live_index("live_index_evicted", Reason::FileDeleted, Outcome::Completed);
        self.store.remove_file_with_token_layout(
            &key.root_id,
            &key.path,
            "code",
            self.embedder.as_ref().and_then(Embedder::token_layout_claim),
        )?;
        // Housekeeping, not coverage: a failure here leaves at most one stale record, which the
        // next index write at the same spelling overwrites, so the removal is not failed over it
        // (github#192).
        if let Err(error) =
            self.store.forget_path_spellings_for_key(&key.root_id, &key.path, "code")
        {
            tracing::warn!(
                root = ?key.root_id,
                path = %key.path,
                "failed to forget a removed key's path spellings: {error}"
            );
        }
        Ok(())
    }

    /// One reading of every carrier that can still know about a workspace file, taken once
    /// per operation: each carrier costs a load, and asking per key would turn a reconcile
    /// into a query per stored file.
    ///
    /// A carrier that cannot be read is left EMPTY rather than guessed at, and the two cases
    /// mean different things. The manifest is empty whenever this engine does not serve an
    /// external baseline — its rows deliberately survive a mode switch, so a local engine
    /// must not read them as evidence. The overlay is empty only if its lock is poisoned,
    /// which is a dead process rather than a key state.
    pub(super) fn carrier_keys(&self) -> Result<crate::key_carriers::CarrierKeys, SearchError> {
        let mut carriers = crate::key_carriers::CarrierKeys {
            store_rows: self
                .store
                .all_files_in_collection("code")?
                .into_iter()
                .map(|(key, _hash)| key)
                .collect(),
            ..Default::default()
        };
        {
            // A carrier that could not be read leaves its keys out of the reconcile entirely,
            // so a silent empty set would report a full sweep that never looked here.
            let cache = self.workspace_overlay_cache.lock().map_err(|e| {
                SearchError::Index(format!("workspace overlay cache lock error: {e}"))
            })?;
            let (entries, unread) = cache.known_keys();
            carriers.overlay_entries = entries;
            carriers.unread = unread;
        }
        // Keys only, without a snapshot id: the snapshot-aware load clears the table when the
        // rows belong to another snapshot, and it would need the manifest header — making a
        // reconcile of a LOCAL index fail on a carrier that mode does not even serve.
        carriers.fingerprints = self.store.overlay_fingerprint_keys()?;
        carriers.manifest =
            self.dispatched_manifest_fingerprints()?.unwrap_or_default().into_keys().collect();
        Ok(carriers)
    }

    /// Reconcile the workspace `code` collection against the set of `.bsl` files actually
    /// present on disk (`present_abs`, absolute paths from a fresh walk): every key no longer
    /// present is removed via [`Self::remove_workspace_key_with`] (overlay dirty + baseline
    /// hiding + incremental vector eviction). This closes the gap where a file deleted during
    /// a lost watch window (change-hub overflow or a structural subtree rescan) keeps its rows
    /// and vectors forever, because the ordinary drift path only marks files that still exist.
    ///
    /// Candidates come from EVERY carrier (see [`Self::carrier_keys`]), not from the store
    /// rows alone: those rows are a snapshot of the boot walk, so a file indexed afterwards
    /// has no row at all, and against a remote baseline there are no local rows whatsoever.
    /// Bounded O(known keys) and driven only on the rare rescan branch; the caller walks the
    /// tree OUTSIDE the engine lock and passes the result here. Returns the number of removed
    /// keys.
    pub fn reconcile_workspace_files(
        &mut self,
        present_abs: &HashSet<std::path::PathBuf>,
    ) -> Result<usize, SearchError> {
        match self
            .reconcile_workspace_files_fenced(present_abs, |apply| FenceOutcome::Applied(apply()))?
        {
            FenceOutcome::Applied(removed) => Ok(removed),
            FenceOutcome::TransientRefusal | FenceOutcome::Superseded | FenceOutcome::Released => {
                unreachable!("the permit-all reconcile fence cannot refuse")
            }
        }
    }

    pub fn reconcile_workspace_files_fenced<F>(
        &mut self,
        present_abs: &HashSet<std::path::PathBuf>,
        mut apply: F,
    ) -> Result<FenceOutcome<usize>, SearchError>
    where
        F: FnMut(
            &mut dyn FnMut() -> Result<(), SearchError>,
        ) -> FenceOutcome<Result<(), SearchError>>,
    {
        let lifecycle_batch = Batch::new(self.store.db_path(), Reason::FileDeleted);
        let result = lifecycle_batch.context().in_scope(|| {
            if self.workspace_roots.is_none() {
                return Ok(FenceOutcome::Applied(0));
            }
            // The present files under the same keying the `code` collection uses, so
            // a file of one root never answers for the same relative path in another.
            let present: HashSet<FileKey> =
                present_abs.iter().filter_map(|p| self.workspace_file_key(p)).collect();
            let carriers = self.carrier_keys()?;
            // A manifest-only key survives its own removal — the row belongs to someone else's
            // corpus and only its hiding is ours to write — so without this the next reconcile
            // would select it again, and every pass would report a removal that changes nothing.
            // Read once, and only for that case: hiding elsewhere proves absence from disk, not
            // a settled key (a clean full pass hides a baseline key while its row lives on).
            let hidden = match self.workspace_overlay_cache.lock() {
                Ok(cache) => cache.hidden_keys(),
                Err(error) => {
                    tracing::warn!("failed to read overlay hidings for a reconcile: {error}");
                    HashSet::new()
                }
            };
            let mut candidates: Vec<_> =
                carriers.all_keys().into_iter().filter(|key| !present.contains(key)).collect();
            candidates.sort();
            let mut batch = RemovedBatch::default();
            for key in candidates {
                if carriers.manifest_is_sole_carrier(&key) && hidden.contains(&key) {
                    continue;
                }
                let has_baseline = carriers.manifest.contains(&key);
                let mut removal = None;
                let admitted = Self::fenced_value(&mut apply, || {
                    removal = Some(self.remove_workspace_key_with(&key, has_baseline));
                    Ok(())
                })?;
                match admitted {
                    FenceOutcome::Applied(()) => {}
                    FenceOutcome::TransientRefusal => return Ok(FenceOutcome::TransientRefusal),
                    FenceOutcome::Superseded => return Ok(FenceOutcome::Superseded),
                    FenceOutcome::Released => return Ok(FenceOutcome::Released),
                }
                match removal.expect("an admitted reconcile operation runs once") {
                    Ok(()) => batch.removed += 1,
                    Err(error) => {
                        tracing::warn!(
                            root = %key.root_id,
                            path = %key.path,
                            "failed to remove a deleted file from the index: {error}"
                        );
                        batch.failed += 1;
                        batch.first_error.get_or_insert(error);
                    }
                }
            }
            if let Some(error) = batch.first_error {
                return Err(SearchError::Index(format!(
                    "reconcile removed {} keys and failed on {}; first failure: {error}",
                    batch.removed, batch.failed
                )));
            }
            Ok(FenceOutcome::Applied(batch.removed))
        });
        lifecycle_batch.finish(match &result {
            Ok(FenceOutcome::Applied(_)) => Outcome::Completed,
            Ok(FenceOutcome::TransientRefusal) => Outcome::Refused,
            Ok(FenceOutcome::Superseded | FenceOutcome::Released) => Outcome::Interrupted,
            Err(_) => Outcome::Failed,
        });
        result
    }

    /// Remove a chosen set of keys, with the carrier reading and the hiding reading already
    /// taken once for the whole batch.
    ///
    /// Shared by every batch removal so the rules that make one correct — skip a key whose
    /// removal would be a no-op, resolve baseline evidence per key, survive a single key's
    /// failure — live in one place rather than being restated per caller.
    pub(super) fn remove_key_batch(
        &mut self,
        candidates: Vec<FileKey>,
        carriers: &crate::key_carriers::CarrierKeys,
        hidden: &HashSet<FileKey>,
    ) -> RemovedBatch {
        // Sorted so a batch removes in a stable order regardless of hash iteration.
        let mut candidates = candidates;
        candidates.sort();
        let mut batch = RemovedBatch::default();
        for key in candidates {
            // A manifest-only key survives its own removal — the row belongs to someone else's
            // corpus and only its hiding is ours to write — so without this the next pass would
            // select it again and report a removal that changes nothing.
            if carriers.manifest_is_sole_carrier(&key) && hidden.contains(&key) {
                continue;
            }
            let has_baseline = carriers.manifest.contains(&key);
            // A key that cannot be removed does not cost the rest of the batch its pass: each
            // key's carriers are independent, and aborting here would strand every key after
            // the first fault until some later rescan happens to run.
            match self.remove_workspace_key_with(&key, has_baseline) {
                Ok(()) => batch.removed += 1,
                Err(error) => {
                    tracing::warn!(
                        root = %key.root_id,
                        path = %key.path,
                        "failed to remove a deleted file from the index: {error}"
                    );
                    batch.failed += 1;
                    batch.first_error.get_or_insert(error);
                }
            }
        }
        batch
    }
}
