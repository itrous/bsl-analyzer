use super::*;

impl SearchEngine {
    pub fn enable_workspace_watcher_mode(&mut self) {
        if let Ok(mut cache) = self.workspace_overlay_cache.lock() {
            cache.enable_watcher_mode();
        }
    }

    pub fn set_workspace_baseline_hash_mode(&mut self, hash_mode: BaselineHashMode) {
        self.workspace_baseline_hash_mode = hash_mode;
        if let Ok(mut cache) = self.workspace_overlay_cache.lock() {
            cache.clear();
        }
    }

    pub fn mark_workspace_path_dirty(
        &self,
        path: impl AsRef<std::path::Path>,
    ) -> Result<bool, SearchError> {
        let path = path.as_ref();
        let Some(key) = self.workspace_file_key(path) else {
            return Ok(false);
        };
        self.record_point_spelling(path, &key);
        self.mark_workspace_key_dirty(key)?;
        Ok(true)
    }

    /// Record a point event's spelling, best effort.
    ///
    /// A point mark is an index WRITE, and the spelling it arrived as is what a later removal
    /// of that spelling looks up — a failure costs that fallback, not the mark (github#192).
    pub(super) fn record_point_spelling(&self, path: &Path, key: &FileKey) {
        if let Err(error) = self.record_workspace_path_spelling(path, key) {
            tracing::warn!(?path, "failed to record a point event's path spelling: {error}");
        }
    }

    pub fn mark_workspace_key_dirty(&self, key: FileKey) -> Result<(), SearchError> {
        let mut cache = self
            .workspace_overlay_cache
            .lock()
            .map_err(|e| SearchError::Index(format!("workspace overlay cache lock error: {e}")))?;
        // The mark is recorded, the mode is NOT flipped: watcher mode doubles as "skip the full
        // rescan", and a mark alone is not a feeder — a store nothing feeds would stop seeing
        // the disk for good (github#186). The mode is enabled where the feed is: by the sink
        // that consumes the hub, and by nothing else.
        cache.mark_dirty_path(key);
        Ok(())
    }

    /// Hand a key's context obligation to its overlay record, when the overlay holds one — the ONE
    /// place either render branch asks who else carries a key, so neither can disagree about who
    /// owns the work. Called ONCE per key, before the pass chooses what to do with the store's own
    /// copy, and its answer decides that choice: `true` means a record serves this key and was
    /// marked dirty here (whose executor is the point refresh, rendering from the provider the
    /// cache holds now), `false` means the store's copy is the only carrier and the caller clears
    /// the context mark exactly as it always has.
    ///
    /// The cache is locked directly, not through a `mark_*` engine method: the context refresh
    /// already runs under the engine lock, and re-entering it here would deadlock.
    pub(super) fn hand_context_obligation_to_overlay(
        &self,
        key: &FileKey,
    ) -> Result<bool, SearchError> {
        let mut cache = self
            .workspace_overlay_cache
            .lock()
            .map_err(|e| SearchError::Index(format!("workspace overlay cache lock error: {e}")))?;
        if !cache.holds_entry(key) {
            return Ok(false);
        }
        cache.mark_dirty_path(key.clone());
        Ok(true)
    }

    /// Apply one already-materialized drift slice. The host advances its cursors only after this
    /// returns `Continue(Ok(_))`; cancellation rolls back every Store mutation in the slice.
    ///
    /// Returns the seq the slice's context-dirty marks were stamped with, `None` when it placed
    /// none: the host hands it to whoever consumes the marks, together with the fact that
    /// caused them.
    pub fn apply_prepared_workspace_drift_batch(
        &mut self,
        dirty_keys: &[FileKey],
        removed_keys: &[FileKey],
        context_keys: &[FileKey],
        checkpoint: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> ControlFlow<(), Result<Option<i64>, SearchError>> {
        let _bounded = crate::point_refresh::BoundedPublication::enter();
        let rows = dirty_keys.len() + removed_keys.len() + context_keys.len();
        if rows > WORKSPACE_APPLY_BATCH_ROWS {
            return ControlFlow::Continue(Err(SearchError::Index(format!(
                "workspace drift batch has {rows} rows; maximum is {WORKSPACE_APPLY_BATCH_ROWS}"
            ))));
        }
        let mut cache = match self.workspace_overlay_cache.lock() {
            Ok(cache) => cache,
            Err(error) => {
                return ControlFlow::Continue(Err(SearchError::Index(format!(
                    "workspace overlay cache lock error: {error}"
                ))));
            }
        };
        let outcome =
            match self.store.apply_workspace_drift_batch(removed_keys, context_keys, checkpoint) {
                Ok(ControlFlow::Continue(outcome)) => outcome,
                Ok(ControlFlow::Break(())) => return ControlFlow::Break(()),
                Err(error) => return ControlFlow::Continue(Err(error)),
            };
        let WorkspaceDriftStoreOutcome { removed_chunk_ids, context_mark_seq } = outcome;
        if let Some(seq) = context_mark_seq {
            self.store.observe_committed_mark_seq(seq);
            let mut evidence = self.semantic_qualification.get();
            evidence.context_pending = true;
            self.semantic_qualification.set(evidence);
        }
        let mut eviction_outcome = Outcome::Completed;
        let evicted_any = !removed_chunk_ids.is_empty();
        for chunk_id in removed_chunk_ids {
            if let Err(error) = self.index.remove(chunk_id) {
                eviction_outcome = Outcome::Failed;
                self.invalidate_semantic_coverage();
                tracing::warn!(chunk_id, "failed to evict a committed drift removal: {error}");
            }
        }
        if evicted_any {
            self.observe_live_index("live_index_evicted", Reason::FileDeleted, eviction_outcome);
        }
        // The feed has just proved itself: this many keys arrived from it. Enabling the mode
        // here — and not on a bare mark or removal — is what keeps "watcher mode" meaning "a
        // feed is attached" (github#186). An empty slice says nothing about a feed.
        if rows > 0 {
            cache.enable_watcher_mode();
        }
        for key in dirty_keys {
            cache.mark_dirty_path(key.clone());
        }
        for key in removed_keys {
            cache.mark_dirty_path(key.clone());
            // A shared baseline may hold a copy, and hiding it conservatively needs no manifest
            // loaded inside the publication. A local store has no copy beyond the rows this
            // batch just deleted: there is nothing to hide.
            cache.remove_known_deleted(key, self.serves_external_baseline);
        }
        ControlFlow::Continue(Ok(context_mark_seq))
    }

    /// Mark one workspace `.bsl` file's stored graph context stale, so a later
    /// reindex/embed pass re-renders it. Cheap metadata write (a side-table upsert, no
    /// chunk mutation, so the vector sidecar is not invalidated). Returns whether the
    /// path was a workspace `.bsl`.
    pub fn mark_workspace_path_context_dirty(
        &self,
        path: impl AsRef<Path>,
    ) -> Result<bool, SearchError> {
        let path = path.as_ref();
        let Some(key) = self.workspace_file_key(path) else {
            return Ok(false);
        };
        self.mark_workspace_key_context_dirty(&key)?;
        Ok(true)
    }

    /// Mark files just written without a context the provider failed to render, so a context
    /// refresh renders them, and tell the provider's owner which marks are owed.
    pub(super) fn owe_graph_contexts<'k>(
        &self,
        keys: impl IntoIterator<Item = &'k FileKey>,
    ) -> Result<(), SearchError> {
        let mut high = None;
        for key in keys {
            high = Some(self.store.mark_context_dirty("code", &key.root_id, &key.path)?);
        }
        if let (Some(high), Some(provider)) = (high, self.graph_context_provider.as_deref()) {
            provider.context_marks_owed(high);
        }
        Ok(())
    }

    pub fn mark_workspace_key_context_dirty(&self, key: &FileKey) -> Result<(), SearchError> {
        self.store.mark_context_dirty("code", &key.root_id, &key.path)?;
        let mut evidence = self.semantic_qualification.get();
        evidence.context_pending = true;
        self.semantic_qualification.set(evidence);
        Ok(())
    }

    /// Mark every indexed workspace file context-dirty (a configuration-root descriptor
    /// changed: conservatively assume any module's context could shift). Returns the
    /// number of files marked.
    pub fn mark_workspace_context_dirty(&self) -> Result<usize, SearchError> {
        let count = self.store.mark_collection_context_dirty("code")?.0;
        if count > 0 {
            let mut evidence = self.semantic_qualification.get();
            evidence.context_pending = true;
            self.semantic_qualification.set(evidence);
        }
        Ok(count)
    }

    /// [`Self::mark_workspace_context_dirty`] for a caller that consumes the batch in the same
    /// breath: the rows are stamped at `stamp_seq` — the bound of the build the re-render will
    /// run against — so that same bound clears exactly this batch, and a file carrying a
    /// fresher drift keeps its own mark instead of being swept up by it. Returns the number of
    /// rows written.
    pub fn mark_workspace_context_dirty_at(&self, stamp_seq: i64) -> Result<usize, SearchError> {
        let count = self.store.mark_collection_context_dirty_at("code", stamp_seq)?;
        if count > 0 {
            let mut evidence = self.semantic_qualification.get();
            evidence.context_pending = true;
            self.semantic_qualification.set(evidence);
        }
        Ok(count)
    }

    /// The set of paths currently marked context-dirty in `collection`.
    pub fn context_dirty_paths(&self, collection: &str) -> Result<HashSet<FileKey>, SearchError> {
        self.store.context_dirty_paths(collection)
    }

    /// A handle to the highest context-dirty mark seq this store has observed. The graph
    /// layer reads it at build start to bound which marks that build's publish may consume;
    /// the stamps themselves are allocated by the database. See [`Store::mark_seq_handle`].
    pub fn mark_seq_handle(&self) -> Arc<AtomicI64> {
        self.store.mark_seq_handle()
    }

    /// Re-render the stored `graph_context` of every chunk whose owning file was marked
    /// context-dirty (a metadata `.xml` it owns changed), using the freshly published
    /// graph. Only chunks whose context actually changed are rewritten, and only those
    /// have their embedding cleared (NULL) so the existing NULL-embedding embed machinery
    /// re-embeds them; an unchanged context clears the mark and touches nothing. The mark
    /// is cleared for a successfully processed path (an orphan mark for a file no longer in
    /// the store clears too), but a path whose render FAILED keeps its mark so the next
    /// publish retries it. Callers pass the provider built from the just-published graph;
    /// with no graph there is no provider and nothing is called, so marks simply persist.
    ///
    /// `seq_bound` is the mark sequence captured when the publishing build STARTED (see
    /// [`Store::mark_seq_handle`]): only marks at or below it are read and cleared. A drift
    /// that landed after the build started carries a higher `seq` and is left untouched —
    /// its mark is not cleared against a graph that predates it, and a re-mark of an
    /// in-flight path survives the bounded clear. Pass [`i64::MAX`] to consume every mark
    /// (an unbounded caller, e.g. a graph with no wired mark-seq source).
    #[allow(
        clippy::type_complexity,
        reason = "the local permit-all adapter mirrors the existing host checkpoint callback"
    )]
    pub fn refresh_dirty_contexts(
        &self,
        provider: &dyn crate::ports::GraphContextProvider,
        seq_bound: i64,
    ) -> Result<ContextRefreshStats, SearchError> {
        let mut apply = |operation: &mut dyn FnMut(
            &mut dyn FnMut() -> ControlFlow<()>,
        )
            -> ControlFlow<(), Result<(), SearchError>>| {
            let mut checkpoint = || ControlFlow::Continue(());
            match operation(&mut checkpoint) {
                ControlFlow::Break(()) => FenceOutcome::Released,
                ControlFlow::Continue(result) => FenceOutcome::Applied(result),
            }
        };
        let (stats, outcome) =
            self.refresh_dirty_contexts_fenced(provider, seq_bound, false, &mut apply)?;
        match outcome {
            FenceOutcome::Applied(()) => Ok(stats),
            FenceOutcome::TransientRefusal | FenceOutcome::Superseded | FenceOutcome::Released => {
                unreachable!("the permit-all context refresh fence cannot refuse")
            }
        }
    }

    /// Prepare graph-context strings before lease admission, then publish no more than 64
    /// mark/chunk/clear mutations per fenced SQLite transaction. A topology refresh marks every
    /// eligible code file at the graph build's existing sequence bound; a fresher mark is never
    /// overwritten or consumed.
    pub fn refresh_dirty_contexts_fenced<A>(
        &self,
        provider: &dyn crate::ports::GraphContextProvider,
        seq_bound: i64,
        topology_changed: bool,
        apply: &mut A,
    ) -> Result<(ContextRefreshStats, FenceOutcome<()>), SearchError>
    where
        A: FnMut(
            &mut dyn FnMut(
                &mut dyn FnMut() -> ControlFlow<()>,
            ) -> ControlFlow<(), Result<(), SearchError>>,
        ) -> FenceOutcome<Result<(), SearchError>>,
    {
        let lifecycle_batch = Batch::new(self.store.db_path(), Reason::ContextChanged);
        let lifecycle_result = lifecycle_batch.context().in_scope(|| {
            let bounded = self.store.context_dirty_paths_bounded("code", seq_bound)?;
            if topology_changed || !bounded.is_empty() {
                let mut evidence = self.semantic_qualification.get();
                evidence.context_pending = true;
                self.semantic_qualification.set(evidence);
            }
            let mut keys = bounded.clone();
            if topology_changed {
                let all_dirty = self.store.context_dirty_paths("code")?;
                for (key, _) in self.store.all_files_in_collection("code")? {
                    if !all_dirty.contains(&key) || bounded.contains(&key) {
                        keys.insert(key);
                    }
                }
            }
            let mut keys: Vec<_> = keys.into_iter().collect();
            keys.sort();

            let mut mutations = Vec::new();
            let token_claim = self
                .embedder
                .as_ref()
                .and_then(Embedder::token_layout_claim)
                .map(str::to_owned);
            let token_policy = self
                .embedder
                .as_ref()
                .and_then(Embedder::token_policy);
            let mut token_replacements = Vec::new();
            let mut retained_context = false;
            let mut transferred = 0usize;
            if topology_changed {
                mutations.extend(
                    keys.iter()
                        .cloned()
                        .map(|key| ContextRefreshMutation::Mark { key, seq: seq_bound }),
                );
            }
            for key in keys {
                // The ONE place a key's OTHER carrier is decided — whatever this pass does with
                // the store's own copy of it. A key an overlay record serves (it hides the store's
                // rows, or is what the store cannot serve at all) is handed that record's dirty
                // mark here, before the context mark is consumed below, so the key is never left
                // with neither carrier. The point path is that mark's executor: it rebuilds the
                // record from the provider the cache holds now. Every outcome below uses this one
                // verdict, so no branch can quietly leave a served record on the old context.
                let handed = self.hand_context_obligation_to_overlay(&key)?;
                if handed {
                    transferred += 1;
                }
                if token_claim.is_some() {
                    let (Some(embedder), Some(policy), Some(roots)) = (
                        self.embedder.as_ref(),
                        token_policy,
                        self.workspace_roots.as_ref(),
                    ) else {
                        retained_context = true;
                        continue;
                    };
                    let Some(path) = roots.resolve(&key) else {
                        retained_context = true;
                        continue;
                    };
                    let content = match stdx::read_gate::read_to_string(&path) {
                        Ok(content) => content,
                        Err(error) => {
                            tracing::warn!(root = %key.root_id, path = %key.path, "context refresh source read failed; keeping dirty mark: {error}");
                            retained_context = true;
                            continue;
                        }
                    };
                    let content_hash = blake3::hash(content.as_bytes()).as_bytes().to_vec();
                    if self.store.file_hash(&key.root_id, &key.path)?.as_deref()
                        != Some(content_hash.as_slice())
                    {
                        // The disk is not the version the store holds, so the token replacement
                        // below — fenced to a byte-identical store version — cannot answer this
                        // key. The record that serves it was handed the obligation above; the
                        // store's own mark is cleared here, since nothing in this pass can answer
                        // it. A key with NO record keeps its mark: a store-side pass that puts
                        // this content into the store is what has to answer it.
                        if handed {
                            mutations.push(ContextRefreshMutation::Clear {
                                key: key.clone(),
                                seq_bound,
                            });
                            continue;
                        }
                        retained_context = true;
                        continue;
                    }
                    let mut check = |input: &str| embedder.check_singleton_input(input);
                    let documents = crate::document::prepare_file_documents_with_context(
                        &key,
                        &content,
                        |chunk| match chunk.kind {
                            code_chunk::ChunkKind::Procedure | code_chunk::ChunkKind::Function => {
                                provider
                                    .try_graph_context_with_source(
                                        &key,
                                        &chunk.name,
                                        chunk.kind.label(),
                                        &content,
                                    )
                                    .map_err(|error| SearchError::Index(error.to_string()))
                            }
                            code_chunk::ChunkKind::ModuleHeader => Ok(None),
                        },
                        policy,
                        embedder.document_prefix(),
                        &mut check,
                    );
                    let documents = match documents {
                        Ok(documents) => documents,
                        Err(error) => {
                            tracing::warn!(root = %key.root_id, path = %key.path, "context refresh preparation failed; keeping dirty mark: {error}");
                            retained_context = true;
                            continue;
                        }
                    };
                    let (chunks, contexts, spans) =
                        crate::document::chunks_contexts_and_spans(&documents);
                    // The store's copy IS the disk's here, so the token replacement above answers
                    // the store's mark — but a record that serves this key was handed its own
                    // obligation at the top of this turn, and its rebuild is a separate one: what
                    // the store reindexes is the copy the record hides.
                    token_replacements.push((key.clone(), content_hash, chunks, contexts, spans));
                    lifecycle::decision(
                        self.store.db_path(),
                        &key,
                        Reason::ContextChanged,
                        None,
                        None,
                    );
                    continue;
                }
                // A render error for ANY method of this path keeps the mark: the failure is
                // transient (the graph DB could not be read), so the next publish must retry
                // the whole path rather than clearing it against a half-failed render. A
                // legitimate `Ok(None)` (a method with no graph presence, or a file entirely
                // gone from the graph) is not an error and clears normally.
                let rows = self.store.chunks_with_context_for_file(
                    "code",
                    &key.root_id,
                    &key.path,
                )?;
                let source = self
                    .workspace_roots
                    .as_ref()
                    .and_then(|roots| roots.resolve(&key))
                    .and_then(|path| stdx::read_gate::read_to_string(path).ok());
                let mut render_failed = false;
                let mut updates = Vec::new();
                for (id, symbol_name, kind, stored) in rows {
                    let rendered = match source.as_deref() {
                        Some(source) => provider.try_graph_context_with_source(
                            &key,
                            &symbol_name,
                            &kind,
                            source,
                        ),
                        None => provider.try_graph_context_for_key(&key, &symbol_name, &kind),
                    };
                    match rendered {
                        Ok(rendered) => {
                            if rendered.as_deref() != stored.as_deref() {
                                updates.push(ContextRefreshMutation::Update {
                                    chunk_id: id,
                                    graph_context: rendered,
                                });
                            }
                        }
                        Err(e) => {
                            render_failed = true;
                            tracing::warn!(
                                root = %key.root_id,
                                path = %key.path,
                                method = %symbol_name,
                                "graph context render failed; keeping dirty mark for retry: {e}"
                            );
                        }
                    }
                }
                lifecycle::decision(
                    self.store.db_path(),
                    &key,
                    if render_failed {
                        Reason::ReadError
                    } else if updates.is_empty() {
                        Reason::Unchanged
                    } else {
                        Reason::ContextChanged
                    },
                    None,
                    None,
                );
                if render_failed {
                    retained_context = true;
                    continue;
                }
                // The store rows above are re-rendered whatever else carries the key. A RECORD that
                // hides them was handed its own obligation at the top of this key's turn, so the
                // clear below leaves the key with the record as its carrier; a key with no record
                // has nothing else to rebuild and clears as it always has.
                mutations.extend(updates);
                mutations.push(ContextRefreshMutation::Clear { key, seq_bound });
            }

            let mut stats =
                ContextRefreshStats { paths_transferred: transferred, ..ContextRefreshStats::default() };
            for batch in mutations.chunks(WORKSPACE_APPLY_BATCH_ROWS) {
                let outcome = Self::fenced_checkpointed_value(apply, |checkpoint| {
                    lifecycle::with_reason(Reason::ContextChanged, || {
                    self.store.apply_context_refresh_batch_with_token_layout(
                        batch,
                        self.embedder.as_ref().and_then(Embedder::token_layout_claim),
                        checkpoint,
                    )
                    })
                })?;
                match outcome {
                    FenceOutcome::Applied((marked, updated, cleared)) => {
                        if updated > 0 {
                            self.invalidate_semantic_coverage();
                        }
                        stats.paths_marked += marked;
                        stats.paths_cleared += cleared;
                        stats.chunks_updated += updated;
                        stats.cleared_embeddings += updated;
                    }
                    FenceOutcome::TransientRefusal => {
                        return Ok((stats, FenceOutcome::TransientRefusal));
                    }
                    FenceOutcome::Superseded => return Ok((stats, FenceOutcome::Superseded)),
                    FenceOutcome::Released => return Ok((stats, FenceOutcome::Released)),
                }
            }
            if let Some(token_claim) = token_claim.as_deref() {
                for (key, hash, chunks, contexts, spans) in token_replacements {
                    let (model_id, dimension) = self
                        .embedder
                        .as_ref()
                        .map(|embedder| (embedder.model_id().to_owned(), embedder.dim()))
                        .expect("claim requires embedder");
                    let outcome = Self::fenced_checkpointed_value(apply, |checkpoint| {
                        let reindex = lifecycle::with_reason(Reason::ContextChanged, || {
                            self.store.reindex_file_in_collection_checkpointed_with_source_spans(
                                &key.root_id,
                                &key.path,
                                &hash,
                                "code",
                                &chunks,
                                None,
                                Some(&contexts),
                                Some((&model_id, dimension)),
                                Some(token_claim),
                                &spans,
                                checkpoint,
                            )
                        });
                        match reindex {
                            Err(error) => ControlFlow::Continue(Err(error)),
                            Ok(ControlFlow::Break(())) => ControlFlow::Break(()),
                            Ok(ControlFlow::Continue(_)) => {
                                let clear = [ContextRefreshMutation::Clear {
                                    key: key.clone(),
                                    seq_bound,
                                }];
                                match self.store.apply_context_refresh_batch_with_token_layout(
                                    &clear,
                                    Some(token_claim),
                                    checkpoint,
                                ) {
                                    ControlFlow::Break(()) => ControlFlow::Break(()),
                                    ControlFlow::Continue(Err(error)) => {
                                        ControlFlow::Continue(Err(error))
                                    }
                                    ControlFlow::Continue(Ok(_)) => {
                                        ControlFlow::Continue(Ok(()))
                                    }
                                }
                            }
                        }
                    })?;
                    match outcome {
                        FenceOutcome::Applied(()) => {
                            self.invalidate_semantic_coverage();
                            stats.paths_cleared += 1;
                            stats.chunks_updated += chunks.len();
                            stats.cleared_embeddings += chunks.len();
                        }
                        FenceOutcome::TransientRefusal => {
                            return Ok((stats, FenceOutcome::TransientRefusal));
                        }
                        FenceOutcome::Superseded => {
                            return Ok((stats, FenceOutcome::Superseded));
                        }
                        FenceOutcome::Released => {
                            return Ok((stats, FenceOutcome::Released));
                        }
                    }
                }
            }
            let mut evidence = self.semantic_qualification.get();
            evidence.context_pending = retained_context
                || self.store.has_context_dirty_after("code", seq_bound)?;
            self.semantic_qualification.set(evidence);
            Ok((stats, FenceOutcome::Applied(())))
        });
        let lifecycle_outcome = match &lifecycle_result {
            Ok((_, FenceOutcome::Applied(()))) => Outcome::Completed,
            Ok((_, FenceOutcome::TransientRefusal)) => Outcome::Refused,
            Ok((_, FenceOutcome::Superseded | FenceOutcome::Released)) => Outcome::Interrupted,
            Err(_) => Outcome::Failed,
        };
        lifecycle_batch.finish(lifecycle_outcome);
        lifecycle_result
    }
}
