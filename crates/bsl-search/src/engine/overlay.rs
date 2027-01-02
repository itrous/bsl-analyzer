use super::*;

/// Phase-C value bundle retained across transient ownership refusals.
pub struct ValidatedWorkspaceOverlayPublication {
    staging: Option<OverlayPublicationStaging>,
    expected: PublicationBaseline,
    embedding_identity: Option<(String, usize)>,
}

impl SearchEngine {
    /// Declare whether this engine serves an external (remote) baseline. `false`
    /// additionally clears the persisted overlay fingerprint rows: a row claims "verified
    /// against the manifest", and the raw local mode can neither re-verify nor honour that
    /// claim — a file changed at the same stat during the local period would be suppressed by
    /// the inherited row after a switch back. Rows live only under the mode that wrote them.
    pub fn set_serves_external_baseline(&mut self, serves: bool) -> Result<(), SearchError> {
        let mut checkpoint = || ControlFlow::Continue(());
        match self.set_serves_external_baseline_checkpointed(serves, &mut checkpoint) {
            ControlFlow::Continue(result) => result,
            ControlFlow::Break(()) => unreachable!("permit-all checkpoint cannot cancel"),
        }
    }

    pub fn set_serves_external_baseline_checkpointed(
        &mut self,
        serves: bool,
        checkpoint: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> ControlFlow<(), Result<(), SearchError>> {
        let mut observation =
            lifecycle::Record::new(self.store.db_path(), "mode_transition", Reason::ModeTransition);
        observation.snapshot = Some(lifecycle::Snapshot {
            state: "configured",
            mode: Some(if serves { "external_baseline" } else { "local" }.to_owned()),
            ..lifecycle::Snapshot::default()
        });
        observation.emit(false);
        let result = (|| {
            if serves && self.serves_external_baseline {
                return ControlFlow::Continue(Ok(()));
            }
            if !serves {
                match self.store.clear_overlay_fingerprint_cache_checkpointed(checkpoint) {
                    Ok(ControlFlow::Continue(())) => {}
                    Ok(ControlFlow::Break(())) => return ControlFlow::Break(()),
                    Err(error) => return ControlFlow::Continue(Err(error)),
                }
            } else if checkpoint().is_break() {
                return ControlFlow::Break(());
            }
            if self.serves_external_baseline != serves {
                self.invalidate_semantic_coverage();
            }
            self.serves_external_baseline = serves;
            ControlFlow::Continue(Ok(()))
        })();
        observation.outcome = match &result {
            ControlFlow::Break(()) => Outcome::Cancelled,
            ControlFlow::Continue(Ok(())) => Outcome::Completed,
            ControlFlow::Continue(Err(_)) => Outcome::Failed,
        };
        observation.emit(false);
        result
    }

    /// Whether workspace overlay priming must treat an external manifest as its baseline.
    pub fn serves_external_baseline(&self) -> bool {
        self.serves_external_baseline
    }

    /// Hash representation currently used for local workspace baseline rows.
    pub fn workspace_baseline_hash_mode(&self) -> BaselineHashMode {
        self.workspace_baseline_hash_mode
    }

    /// The manifest fingerprints IF this engine serves an external baseline, `None` otherwise.
    /// Every manifest-vs-raw dispatch goes through here: the persisted manifest is a
    /// warm-cache that survives a mode switch, and dispatching on its presence would pin a
    /// local engine to another mode's baseline.
    pub(super) fn dispatched_manifest_fingerprints(
        &self,
    ) -> Result<Option<HashMap<FileKey, String>>, SearchError> {
        crate::point_refresh::forbidden_under_a_bounded_publication("dispatching the manifest");
        if !self.serves_external_baseline {
            return Ok(None);
        }
        self.store.load_baseline_manifest_fingerprints("code")
    }

    /// How many overlay keys are proven present but unread — the durable retry signal that
    /// outlives the bounded point budget (see `WorkspaceOverlayCache::unread_keys_count`).
    pub fn workspace_overlay_unread_count(&self) -> Result<usize, SearchError> {
        let cache = self
            .workspace_overlay_cache
            .lock()
            .map_err(|e| SearchError::Index(format!("workspace overlay cache lock error: {e}")))?;
        Ok(cache.unread_keys_count())
    }

    /// The retry driver's condition signals, read STRICTLY without side effects: unlike
    /// [`Self::workspace_overlay_stats`], no refresh runs — a condition check that drained
    /// marks or touched the store would itself violate the ownership discipline it serves.
    pub fn workspace_overlay_retry_signals(&self) -> Result<OverlayRetrySignals, SearchError> {
        let cache = self
            .workspace_overlay_cache
            .lock()
            .map_err(|e| SearchError::Index(format!("workspace overlay cache lock error: {e}")))?;
        Ok(OverlayRetrySignals {
            initialized: cache.is_initialized(),
            needs_full_rescan: cache.needs_full_rescan(),
            pending_dirty_paths: cache.dirty_paths_count(),
            unembedded_entries: cache.unembedded_entry_count(),
            unread_keys: cache.unread_keys_count(),
        })
    }

    /// Bounded telemetry only: no engine/overlay wait, clone, scan or lazy refresh.
    pub fn try_workspace_overlay_retry_signals(&self) -> Option<OverlayRetrySignals> {
        let cache = self.workspace_overlay_cache.try_lock().ok()?;
        Some(OverlayRetrySignals {
            initialized: cache.is_initialized(),
            needs_full_rescan: cache.needs_full_rescan(),
            pending_dirty_paths: cache.dirty_paths_count(),
            unembedded_entries: cache.unembedded_entry_count(),
            unread_keys: cache.unread_keys_count(),
        })
    }

    /// Identity captured by the published overlay; never reads the Store or refreshes it.
    pub fn try_workspace_overlay_baseline_identity(&self) -> Option<(String, Option<String>)> {
        self.workspace_overlay_cache.try_lock().ok()?.baseline_identity.clone()
    }

    pub fn workspace_overlay_stats(&self) -> Result<Option<WorkspaceOverlayStats>, SearchError> {
        let Some(roots) = &self.workspace_roots else {
            return Ok(None);
        };
        let mut cache = self
            .workspace_overlay_cache
            .lock()
            .map_err(|e| SearchError::Index(format!("workspace overlay cache lock error: {e}")))?;
        // `search status` is a read-only display; it must never trigger the cold full-tree scan,
        // so it uses the same non-cold-scan path as interactive queries.
        if let Some(manifest_fingerprints) = self.dispatched_manifest_fingerprints()? {
            cache.refresh_with_manifest(
                &manifest_fingerprints,
                roots,
                None,
                self.batch_size,
                &self.store,
                false,
            )?;
        } else {
            cache.refresh(
                &self.store,
                roots,
                None,
                self.batch_size,
                self.workspace_baseline_hash_mode,
                false,
            )?;
        }
        Ok(Some(cache.stats()))
    }

    /// Snapshot status counters without consuming dirty marks, refreshing fingerprints, or
    /// touching the Store. MCP status is observational even after workspace supersession.
    pub fn workspace_overlay_stats_read_only(
        &self,
    ) -> Result<Option<WorkspaceOverlayStats>, SearchError> {
        if self.workspace_roots.is_none() {
            return Ok(None);
        }
        let cache = self
            .workspace_overlay_cache
            .lock()
            .map_err(|e| SearchError::Index(format!("workspace overlay cache lock error: {e}")))?;
        Ok(Some(cache.stats()))
    }

    /// Whether the overlay's last full publication ran over an incomplete scan and withheld its
    /// removals, so only a future clean full scan can catch up. Read-only: takes the cache lock,
    /// refreshes nothing.
    pub fn workspace_overlay_needs_full_rescan(&self) -> Result<bool, SearchError> {
        let cache = self
            .workspace_overlay_cache
            .lock()
            .map_err(|e| SearchError::Index(format!("workspace overlay cache lock error: {e}")))?;
        Ok(cache.needs_full_rescan())
    }

    /// What the workspace overlay still owes a reader, read under ONE lock.
    ///
    /// `initialized` is its own fact, never a conclusion drawn from the counts: an overlay that
    /// has never run a full pass owes marks it cannot even count yet, so both counts read zero
    /// there — the same zero a fully caught-up overlay shows. A caller that reads only the
    /// counts calls that answer complete, and in a profile with no embedder it says so for the
    /// whole life of the daemon.
    pub fn workspace_overlay_debt(&self) -> Result<WorkspaceOverlayDebt, SearchError> {
        let cache = self
            .workspace_overlay_cache
            .lock()
            .map_err(|e| SearchError::Index(format!("workspace overlay cache lock error: {e}")))?;
        Ok(WorkspaceOverlayDebt {
            initialized: cache.is_initialized(),
            pending: cache.point_backlog(),
            unread: cache.unread_keys_count(),
        })
    }

    /// How many dirty marks a point refresh could answer now: none before the overlay is
    /// initialized, whose first full refresh answers them instead. O(1).
    pub fn workspace_overlay_point_backlog(&self) -> Result<usize, SearchError> {
        let cache = self
            .workspace_overlay_cache
            .lock()
            .map_err(|e| SearchError::Index(format!("workspace overlay cache lock error: {e}")))?;
        Ok(cache.point_backlog())
    }

    /// Phase A of a point refresh (see [`crate::point_refresh`]): up to `limit` dirty keys, the
    /// oldest marks first, with the fences phase C re-checks and the inputs phase B needs. A
    /// moment under the caller's engine lock; `None` when the overlay has nothing to answer.
    pub fn capture_point_refresh(
        &self,
        limit: usize,
    ) -> Result<Option<crate::point_refresh::PointCapture>, SearchError> {
        let Some(roots) = self.workspace_roots.clone() else {
            return Ok(None);
        };
        let (keys, fence, wholesale_seq, provider) = {
            let cache = self.workspace_overlay_cache.lock().map_err(|e| {
                SearchError::Index(format!("workspace overlay cache lock error: {e}"))
            })?;
            let keys = cache.capture_point_keys(limit);
            let (fence, wholesale_seq) = cache.point_fences();
            (keys, fence, wholesale_seq, cache.graph_context_provider_handle())
        };
        if keys.is_empty() {
            return Ok(None);
        }
        Ok(Some(crate::point_refresh::PointCapture {
            keys,
            fence,
            wholesale_seq,
            roots_epoch: self.workspace_roots_epoch,
            baseline_version: self.store.baseline_version()?,
            roots,
            hash_mode: self.workspace_baseline_hash_mode,
            serves_external_baseline: self.serves_external_baseline,
            provider,
            source: self.module_snapshot_source.clone(),
            batch_size: self.batch_size,
            db_path: self.store.db_path().to_path_buf(),
        }))
    }

    /// Phase C of a point refresh: settle what `batch` prepared, unless the state it was
    /// prepared against moved. Runs under the caller's engine lock and ownership fence, and
    /// does only bounded work there — anything that would load a whole baseline or read a
    /// file panics in a debug build (see [`crate::point_refresh::BoundedPublication`]). On
    /// [`crate::PointPublish::Busy`] the batch is untouched and may be published again.
    pub fn publish_point_refresh(
        &self,
        batch: &mut crate::point_refresh::PreparedPointBatch,
    ) -> Result<crate::point_refresh::PointPublish, SearchError> {
        use crate::point_refresh::PointPublish;
        let _bounded = crate::point_refresh::BoundedPublication::enter();
        if self.workspace_roots_epoch != batch.roots_epoch {
            return Ok(PointPublish::Discarded);
        }
        // The baseline mode is a fence of its own: `set_serves_external_baseline` moves neither
        // `roots_epoch` nor `wholesale_seq` nor `baseline_version`, so without this check a
        // batch classified in one mode could settle in the other. The roots plan already treats
        // a mode change as superseding; the point path was reading a classification made under
        // rules that no longer hold. An in-memory flag, so nothing here reads a file.
        if self.serves_external_baseline != batch.serves_external_baseline {
            return Ok(PointPublish::Discarded);
        }
        let mut cache = self
            .workspace_overlay_cache
            .lock()
            .map_err(|e| SearchError::Index(format!("workspace overlay cache lock error: {e}")))?;
        if !cache.point_batch_stands(batch) {
            return Ok(PointPublish::Discarded);
        }
        let applicable = cache.applicable_point_keys(batch);
        let retract: Vec<FileKey> = batch
            .keys
            .iter()
            .zip(&applicable)
            .filter(|(prepared, applies)| **applies && prepared.retract)
            .map(|(prepared, _)| prepared.captured.key.clone())
            .collect();
        match self.store.commit_point_refresh(
            batch.baseline_version,
            &retract,
            crate::point_refresh::C_BUSY_TIMEOUT,
        )? {
            crate::store::PointCommit::Busy => return Ok(PointPublish::Busy),
            crate::store::PointCommit::VersionMoved => return Ok(PointPublish::Discarded),
            crate::store::PointCommit::Committed => {}
        }
        let stale = applicable.iter().filter(|applies| !**applies).count();
        let (settled, cleared) = cache.settle_point_batch(batch, &applicable);
        Ok(PointPublish::Applied { settled, cleared, stale, remaining: cache.point_backlog() })
    }

    /// In-engine overlay prime that may embed inline (holds the engine lock for its duration).
    /// Reserved for the no-baseline / local paths and tests; the PostgreSQL overlay warmup must
    /// NOT use this (it would serialize all search behind a multi-minute embed) and instead drives
    /// the lock-free [`Self::plan_workspace_overlay_standalone`] +
    /// [`Self::stage_workspace_overlay_lexical_publication`] /
    /// [`Self::apply_staged_workspace_overlay_lexical_publication`] for the lexical half and
    /// [`Self::embed_workspace_overlay_standalone`] for the vectors.
    pub fn prime_workspace_overlay(&self) -> Result<(), SearchError> {
        self.refresh_workspace_overlay_snapshot(true)?;
        Ok(())
    }

    /// Prepare the cold overlay refresh off the caller's publication barrier, then swap the
    /// completed in-memory cache while that barrier is held. `Prime` is a local-baseline path;
    /// its clone refresh reads/scans/embeds but writes no shared Store rows.
    ///
    /// An embedding failure does not withhold the overlay: the refresh reached its tail, so the
    /// cache is installed and the typed failure is returned only once the barrier applied it.
    /// The refused keys keep a dirty mark for the next refresh.
    pub fn prime_workspace_overlay_fenced<F>(
        &self,
        mut apply: F,
    ) -> Result<FenceOutcome<()>, SearchError>
    where
        F: FnMut(
            &mut dyn FnMut() -> Result<(), SearchError>,
        ) -> FenceOutcome<Result<(), SearchError>>,
    {
        if self.workspace_roots.is_none() {
            return Ok(FenceOutcome::Applied(()));
        }
        let roots = self.workspace_roots.as_ref().expect("checked above");
        let mut prepared = self
            .workspace_overlay_cache
            .lock()
            .map_err(|e| SearchError::Index(format!("workspace overlay cache lock error: {e}")))?
            .clone();
        let embedding_failure = match prepared.refresh(
            &self.store,
            roots,
            self.embedder.as_ref(),
            self.batch_size,
            self.workspace_baseline_hash_mode,
            true,
        ) {
            Ok(()) => None,
            Err(error) => Some(error.embedding_failure().ok_or(error)?),
        };
        let outcome = Self::fenced_value(&mut apply, || {
            *self.workspace_overlay_cache.lock().map_err(|e| {
                SearchError::Index(format!("workspace overlay cache lock error: {e}"))
            })? = prepared;
            Ok(())
        })?;
        match (outcome, embedding_failure) {
            (FenceOutcome::Applied(()), Some(failure)) => Err(failure.into()),
            (outcome, _) => Ok(outcome),
        }
    }

    /// Mark the workspace overlay initialized with zero entries, WITHOUT a disk scan. The caller
    /// must have proven the SQLite store was just reconciled with disk at boot (a fused parse
    /// ingest, or an `index_directory_deferred`/`index_directory_fts` walk+hash re-ingest), so the
    /// overlay baseline already equals the working tree and a prime would find no diffs. Zero cost,
    /// zero RAM — and, unlike a prime, robust to how the boot hashed files, because it asserts the
    /// reconciled invariant directly rather than re-deriving it. Flips the same `initialized` flag a
    /// prime would, so the resident-fed incremental reindex (inert until initialized) goes live.
    pub fn initialize_workspace_overlay_clean(&self) -> Result<(), SearchError> {
        self.initialize_workspace_overlay_clean_with_unread(std::iter::empty())
    }

    /// Like [`Self::initialize_workspace_overlay_clean`], recording the exact unreadable file
    /// keys captured during boot ingest so the first answer distinguishes "not found" from
    /// "not read" without rescanning disk.
    pub fn initialize_workspace_overlay_clean_with_unread(
        &self,
        unread: impl IntoIterator<Item = FileKey>,
    ) -> Result<(), SearchError> {
        if self.workspace_roots.is_none() {
            return Ok(());
        }
        // An unreadable manifest leaves the identity unknown, which only withholds readiness.
        let identity = if self.serves_external_baseline {
            self.store
                .load_baseline_manifest()
                .ok()
                .flatten()
                .map(|r| (r.snapshot_id, r.fingerprint))
        } else {
            None
        };
        let mut cache = self
            .workspace_overlay_cache
            .lock()
            .map_err(|e| SearchError::Index(format!("workspace overlay cache lock error: {e}")))?;
        cache.mark_initialized_clean_with_unread(unread);
        cache.baseline_identity = identity;
        Ok(())
    }

    /// A read-only clone of the overlay embedding cache, for the warmup's lock-free Phase B start.
    pub fn workspace_overlay_embedding_cache_snapshot(
        &self,
    ) -> Result<HashMap<String, Vec<f32>>, SearchError> {
        let cache = self
            .workspace_overlay_cache
            .lock()
            .map_err(|e| SearchError::Index(format!("workspace overlay cache lock error: {e}")))?;
        Ok(cache.embedding_cache_snapshot())
    }

    /// Phase A of the lock-free overlay pass: plan the refresh against a freshly reopened
    /// standalone [`Store`] with NO HTTP, so the lexical half can be published whatever the
    /// embedder is doing.
    ///
    /// `Store` is `!Sync`, so this opens its own connection from `db_path` rather than borrowing
    /// the live engine's store. The returned [`crate::OverlayPlan`] carries the plan, the vectors already
    /// paid for (live cache wins over the persisted one, and a blob whose length disagrees with the
    /// profile is no hit) and the per-file semantic shortfall, which never withholds the plan.
    #[allow(
        clippy::too_many_arguments,
        reason = "the standalone pass's inputs are independent scan/embed inputs; a one-use wrapper would only rename them"
    )]
    pub fn plan_workspace_overlay_standalone(
        db_path: &Path,
        embedder_config: Option<EmbedderConfig>,
        roots: &WorkspaceRoots,
        serves_external_baseline: bool,
        baseline_hash_mode: BaselineHashMode,
        warm_embeddings: HashMap<String, Vec<f32>>,
        graph_provider: Option<Arc<dyn crate::ports::GraphContextProvider>>,
        distrusted: &HashSet<FileKey>,
    ) -> Result<crate::workspace_overlay::OverlayPlan, SearchError> {
        // `open_existing`, not `open`: this standalone pass runs while another daemon may own
        // the workspace, and the migrating constructor could wipe and recreate the owner's
        // tables on a schema mismatch. A pass has no business migrating anything.
        let store = Store::open_existing(db_path)?;
        let embedder = match embedder_config {
            Some(config) => {
                config.validate()?;
                let embedder = Embedder::new(config);
                Self::ensure_store_token_layout_claim(&store, &embedder)?;
                embedder.seed_stored_dimension_no_http(&store)?;
                Some(embedder)
            }
            None => None,
        };

        // Merge the persisted overlay embedding cache into the warm cache on every pass so a
        // restart reuses vectors already paid for instead of re-embedding them. A non-empty
        // live cache may hold only part of the persisted keys, so it cannot stand in for the
        // disk; its values win on a shared key.
        let mut warm_embeddings = warm_embeddings;
        if let Some(embedder) = &embedder {
            match store.load_overlay_embedding_cache(embedder.model_id(), embedder.dim()) {
                Ok(cached) if !cached.is_empty() => {
                    info!(
                        model_id = embedder.model_id(),
                        dim = embedder.dim(),
                        cached_embeddings = cached.len(),
                        "loaded persisted overlay embedding cache for standalone prime"
                    );
                    // The store filters rows by the profile's dimension column, not by the
                    // decoded length, so a row whose blob disagrees with it must be embedded
                    // again.
                    for (key, embedding) in cached {
                        if embedding.len() == embedder.dim() {
                            warm_embeddings.entry(key).or_insert(embedding);
                        }
                    }
                }
                _ => {}
            }
        }

        match serves_external_baseline {
            true => {
                let manifest_fingerprints =
                    store.load_baseline_manifest_fingerprints("code")?.unwrap_or_default();
                WorkspaceOverlayCache::plan_full_refresh_from_manifest_lexical_first(
                    &manifest_fingerprints,
                    roots,
                    &store,
                    &warm_embeddings,
                    graph_provider.as_deref(),
                    distrusted,
                    embedder.as_ref(),
                )
            }
            false => {
                let baseline_files =
                    store.all_files_in_collection("code")?.into_iter().collect::<HashMap<_, _>>();
                let plan = WorkspaceOverlayCache::plan_full_refresh_from_local_with_embedder(
                    &baseline_files,
                    roots,
                    &store,
                    &warm_embeddings,
                    graph_provider.as_deref(),
                    distrusted,
                    embedder.as_ref(),
                    baseline_hash_mode,
                )?;
                let mut cached_vectors = plan.cached_vectors(&warm_embeddings);
                for (embedding_key, embedding) in plan.reused_embeddings() {
                    cached_vectors
                        .entry(embedding_key.clone())
                        .or_insert_with(|| embedding.clone());
                }
                Ok(crate::workspace_overlay::OverlayPlan {
                    plan,
                    cached_vectors,
                    semantic_failure: None,
                })
            }
        }
    }

    /// Stage the lexical half of a Phase-A plan with the vectors already paid for. The staged
    /// bundle holds the next cache and the fingerprint rows; no semantic evidence is touched.
    pub fn stage_workspace_overlay_lexical_publication(
        &self,
        plan: RefreshPlan,
        cached_vectors: HashMap<String, Vec<f32>>,
        baseline: &PublicationBaseline,
    ) -> Result<ValidatedWorkspaceOverlayPublication, SearchError> {
        let cache = self
            .workspace_overlay_cache
            .lock()
            .map_err(|e| SearchError::Index(format!("workspace overlay cache lock error: {e}")))?;
        let staging = cache.stage_plan(plan, cached_vectors, baseline)?;
        Ok(ValidatedWorkspaceOverlayPublication {
            staging: Some(staging),
            expected: cache.publication_baseline(),
            embedding_identity: None,
        })
    }

    /// Commit one staged lexical publication: the overlay cache swaps only after the
    /// fingerprint rows land, and the semantic claim and vector table are never written. The
    /// lexical overlay therefore publishes over a store whose token layout belongs to somebody
    /// else, without adopting or clearing it.
    pub fn apply_staged_workspace_overlay_lexical_publication(
        &self,
        publication: &mut ValidatedWorkspaceOverlayPublication,
        checkpoint: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> ControlFlow<(), Result<PublishOutcome, SearchError>> {
        let mut cache = match self.workspace_overlay_cache.lock() {
            Ok(cache) => cache,
            Err(error) => {
                return ControlFlow::Continue(Err(SearchError::Index(format!(
                    "workspace overlay cache lock error: {error}"
                ))));
            }
        };
        if cache.publication_baseline() != publication.expected {
            return ControlFlow::Continue(Ok(PublishOutcome::Superseded));
        }
        let Some(staging) = publication.staging.as_ref() else {
            return ControlFlow::Continue(Err(SearchError::Index(
                "workspace overlay publication was already consumed".to_owned(),
            )));
        };
        if let Some((snapshot_id, rows)) = staging.fingerprints.as_ref() {
            match self.store.apply_overlay_fingerprint_publication_checkpointed(
                snapshot_id,
                rows,
                checkpoint,
            ) {
                Ok(ControlFlow::Break(())) => return ControlFlow::Break(()),
                Err(error) => return ControlFlow::Continue(Err(error)),
                Ok(ControlFlow::Continue(())) => {}
            }
        }
        let staging =
            publication.staging.take().expect("staging checked immediately before the transaction");
        *cache = staging.next_cache;
        ControlFlow::Continue(Ok(staging.outcome))
    }

    /// The Phase-B inputs the CURRENT overlay still owes: the planner's prepared inputs that a
    /// serving entry still carries and that lack a vector. Taken under one cache lock, with the
    /// plan's fence, so a point settlement newer than the plan and a carried tokenless entry stay
    /// out of the embedding batch (they keep their debt and are re-planned instead).
    pub fn workspace_overlay_missing_embedding_inputs(
        &self,
        planned: &HashMap<String, String>,
        fence: u64,
    ) -> Result<HashMap<String, String>, SearchError> {
        let cache = self
            .workspace_overlay_cache
            .lock()
            .map_err(|e| SearchError::Index(format!("workspace overlay cache lock error: {e}")))?;
        Ok(cache.missing_embedding_inputs(planned, fence))
    }

    /// Phase C for one persisted batch: attach these vectors to the entries serving NOW, changing
    /// nothing lexical. Returns how many entries still lack a vector afterwards.
    pub fn attach_workspace_overlay_embeddings(
        &self,
        model_id: &str,
        dim: usize,
        batch: &HashMap<String, Vec<f32>>,
    ) -> Result<usize, SearchError> {
        let Some(embedder) = &self.embedder else {
            return Err(SearchError::Index(
                "overlay vectors cannot be attached without an embedder".to_owned(),
            ));
        };
        if embedder.model_id() != model_id || embedder.dim() != dim {
            return Err(SearchError::Index(format!(
                "overlay vectors were embedded by '{model_id}' ({dim}), not '{}' ({})",
                embedder.model_id(),
                embedder.dim()
            )));
        }
        let mut cache = self
            .workspace_overlay_cache
            .lock()
            .map_err(|e| SearchError::Index(format!("workspace overlay cache lock error: {e}")))?;
        cache.attach_embeddings(batch)?;
        Ok(cache.unembedded_entry_count())
    }

    /// Phase B over the inputs Phase A planned and the published overlay still owes. Each batch is
    /// persisted to the standalone store as it lands and handed to `on_batch` immediately, so the
    /// semantic half fills in progressively instead of waiting for one final publication.
    pub fn embed_workspace_overlay_standalone<F, C>(
        db_path: &Path,
        embedder_config: EmbedderConfig,
        missing: &HashMap<String, String>,
        should_continue: &dyn Fn() -> bool,
        mut apply: F,
        retry_transient: &mut dyn FnMut() -> bool,
        on_batch: C,
    ) -> Result<FenceOutcome<usize>, SearchError>
    where
        F: FnMut(
            &mut dyn FnMut() -> Result<(), SearchError>,
        ) -> FenceOutcome<Result<(), SearchError>>,
        C: FnMut(&HashMap<String, Vec<f32>>) -> Result<(), SearchError>,
    {
        let store = Store::open_existing(db_path)?;
        let embedder = Embedder::new(embedder_config);
        let batch_size = EmbeddingExecutionPolicy::default().batch_size();
        Self::embed_missing_overlay_chunks(
            &store,
            &embedder,
            missing,
            batch_size,
            should_continue,
            &mut apply,
            retry_transient,
            on_batch,
        )
    }
    /// Phase B: embed the plan's missing `embedding_key -> input` pairs in batches off any lock,
    /// persisting each batch's vectors to the standalone `store` as it lands — and handing that
    /// exact batch to `on_batch` (Phase C) immediately — so a mid-pass crash keeps the progress
    /// already paid for and the semantic half fills in as it arrives rather than all at the end.
    #[allow(
        clippy::too_many_arguments,
        reason = "the batch pass takes the plan's inputs, the store it persists to, its fences and the Phase-C sink; a one-use struct would only rename them"
    )]
    pub(super) fn embed_missing_overlay_chunks<F, C>(
        store: &Store,
        embedder: &Embedder,
        missing: &HashMap<String, String>,
        batch_size: usize,
        should_continue: &dyn Fn() -> bool,
        apply: &mut F,
        retry_transient: &mut dyn FnMut() -> bool,
        mut on_batch: C,
    ) -> Result<FenceOutcome<usize>, SearchError>
    where
        F: FnMut(
            &mut dyn FnMut() -> Result<(), SearchError>,
        ) -> FenceOutcome<Result<(), SearchError>>,
        C: FnMut(&HashMap<String, Vec<f32>>) -> Result<(), SearchError>,
    {
        if missing.is_empty() {
            return Ok(FenceOutcome::Applied(0));
        }

        let pairs: Vec<(&String, &String)> = missing.iter().collect();
        let inputs: Vec<&str> = pairs.iter().map(|(_, input)| input.as_str()).collect();
        let ranges = embedder.batch_ranges(&inputs, batch_size)?;
        let mut embedded = 0usize;

        for range in ranges {
            let batch = &pairs[range.clone()];
            // Checked between batches, like the collection embed pass: each batch persists
            // vectors to the shared store, and a caller that lost the workspace lease must
            // stop writing over the new owner's rows.
            if !should_continue() {
                return Ok(FenceOutcome::Released);
            }
            match Self::fenced_value_retrying(apply, || Ok(()), retry_transient)? {
                FenceOutcome::Applied(()) => {}
                FenceOutcome::TransientRefusal => return Ok(FenceOutcome::TransientRefusal),
                FenceOutcome::Superseded => return Ok(FenceOutcome::Superseded),
                FenceOutcome::Released => return Ok(FenceOutcome::Released),
            }
            let result = embedder.embed_batch_background(&inputs[range]);
            if !should_continue() {
                return Ok(FenceOutcome::Released);
            }
            let embeddings = match result {
                Ok(embeddings) => embeddings,
                Err(error) => {
                    return match Self::fenced_value_retrying(apply, || Ok(()), retry_transient)? {
                        FenceOutcome::Applied(()) => Err(error),
                        FenceOutcome::Released => Ok(FenceOutcome::Released),
                        FenceOutcome::Superseded => Ok(FenceOutcome::Superseded),
                        FenceOutcome::TransientRefusal => Ok(FenceOutcome::TransientRefusal),
                    };
                }
            };

            let mut batch_persist = HashMap::with_capacity(batch.len());
            for ((embedding_key, _), embedding) in batch.iter().zip(embeddings) {
                batch_persist.insert((*embedding_key).clone(), embedding);
            }
            // Re-checked AFTER the embed round-trip too: the stop signal may have changed while
            // the request was in flight. The actual SQLite save is separately fenced below.
            if !should_continue() {
                return Ok(FenceOutcome::Released);
            }
            // Persist to the standalone store (NOT the live engine) so partial progress survives
            // a mid-pass failure. The callback holds the host ownership barrier for this one
            // atomic SQLite batch; a refusal stops before touching the shared store.
            let admitted = Self::fenced_value_retrying(
                apply,
                || {
                    store.save_overlay_embedding_cache(
                        embedder.model_id(),
                        embedder.dim(),
                        &batch_persist,
                    )?;
                    Ok(())
                },
                retry_transient,
            )?;
            match admitted {
                FenceOutcome::Applied(()) => {}
                FenceOutcome::TransientRefusal => return Ok(FenceOutcome::TransientRefusal),
                FenceOutcome::Superseded => return Ok(FenceOutcome::Superseded),
                FenceOutcome::Released => return Ok(FenceOutcome::Released),
            }
            // This batch is the one that just landed on disk; Phase C attaches exactly it to the
            // entries serving now. A failed attach leaves the paid vectors in the cache for the
            // next pass, so it is not retried here.
            embedded += batch_persist.len();
            on_batch(&batch_persist)?;
        }

        Ok(FenceOutcome::Applied(embedded))
    }

    /// Phase C: merge the plan and Phase-B embeddings into the live overlay cache under a brief
    /// inner-cache lock, swapping the entry/hidden-path set atomically so a concurrent reader
    /// never sees a half-embedded file. Never holds the lock across an embed.
    /// Returns how many marked keys the plan's gate skipped unread — see
    /// [`WorkspaceOverlayCache::publish_plan`].
    pub fn publish_workspace_overlay(
        &self,
        plan: RefreshPlan,
        new_embeddings: HashMap<String, Vec<f32>>,
        baseline: &PublicationBaseline,
    ) -> Result<PublishOutcome, SearchError> {
        let mut cache = self
            .workspace_overlay_cache
            .lock()
            .map_err(|e| SearchError::Index(format!("workspace overlay cache lock error: {e}")))?;
        cache.publish_plan(plan, new_embeddings, baseline, self.embedder.as_ref(), &self.store)
    }

    /// Build the complete Phase-C map and persistence bundle outside the ownership fence.
    pub fn stage_workspace_overlay_publication(
        &self,
        plan: RefreshPlan,
        new_embeddings: HashMap<String, Vec<f32>>,
        baseline: &PublicationBaseline,
    ) -> Result<ValidatedWorkspaceOverlayPublication, SearchError> {
        let cache = self
            .workspace_overlay_cache
            .lock()
            .map_err(|e| SearchError::Index(format!("workspace overlay cache lock error: {e}")))?;
        let staging = cache.stage_plan(plan, new_embeddings, baseline)?;
        Ok(ValidatedWorkspaceOverlayPublication {
            staging: Some(staging),
            expected: cache.publication_baseline(),
            embedding_identity: self
                .embedder
                .as_ref()
                .map(|embedder| (embedder.model_id().to_owned(), embedder.dim())),
        })
    }

    /// Commit one staged Phase-C bundle and swap its map only after the Store transaction lands.
    pub fn apply_staged_workspace_overlay_publication(
        &self,
        publication: &mut ValidatedWorkspaceOverlayPublication,
        checkpoint: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> ControlFlow<(), Result<PublishOutcome, SearchError>> {
        let mut cache = match self.workspace_overlay_cache.lock() {
            Ok(cache) => cache,
            Err(error) => {
                return ControlFlow::Continue(Err(SearchError::Index(format!(
                    "workspace overlay cache lock error: {error}"
                ))));
            }
        };
        if cache.publication_baseline() != publication.expected {
            return ControlFlow::Continue(Ok(PublishOutcome::Superseded));
        }
        let Some(staging) = publication.staging.as_ref() else {
            return ControlFlow::Continue(Err(SearchError::Index(
                "workspace overlay publication was already consumed".to_owned(),
            )));
        };
        let embedding_cache = staging.next_cache.embedding_cache_snapshot();
        let embedding = publication
            .embedding_identity
            .as_ref()
            .map(|(model, dim)| (model.as_str(), *dim, &embedding_cache));
        match self.store.apply_overlay_publication_with_token_layout(
            staging.fingerprints.as_ref().map(|(id, rows)| (id.as_str(), rows)),
            embedding,
            self.embedder.as_ref().and_then(Embedder::token_layout_claim),
            checkpoint,
        ) {
            Ok(ControlFlow::Break(())) => return ControlFlow::Break(()),
            Err(error) => return ControlFlow::Continue(Err(error)),
            Ok(ControlFlow::Continue(())) => {}
        }
        let staging =
            publication.staging.take().expect("staging checked immediately before the transaction");
        *cache = staging.next_cache;
        ControlFlow::Continue(Ok(staging.outcome))
    }

    /// The atomic pre-plan snapshot (live marks + freshness fence) a planned publication is
    /// judged against; captured under the cache lock before the lock-free Phase A/B.
    pub fn workspace_overlay_publication_baseline(
        &self,
    ) -> Result<PublicationBaseline, SearchError> {
        let cache = self
            .workspace_overlay_cache
            .lock()
            .map_err(|e| SearchError::Index(format!("workspace overlay cache lock error: {e}")))?;
        Ok(cache.publication_baseline())
    }

    /// Snapshot the overlay dirty-path set (path -> mark sequence). Taken under the cache lock
    /// before the warmup's lock-free embed pass so [`Self::publish_workspace_overlay`] clears only
    /// the flags that pass supersedes, never one the watcher re-marked while the embed was in flight.
    pub fn workspace_overlay_dirty_paths_snapshot(
        &self,
    ) -> Result<HashMap<FileKey, u64>, SearchError> {
        let cache = self
            .workspace_overlay_cache
            .lock()
            .map_err(|e| SearchError::Index(format!("workspace overlay cache lock error: {e}")))?;
        Ok(cache.dirty_paths_snapshot())
    }
}
