use super::*;

impl SearchEngine {
    pub fn new(db_path: &Path, config: SearchConfig) -> Result<Self, SearchError> {
        match Self::new_fenced(db_path, config, Self::permit_checkpointed_apply)? {
            FenceOutcome::Applied(engine) => Ok(engine),
            FenceOutcome::TransientRefusal | FenceOutcome::Superseded | FenceOutcome::Released => {
                unreachable!("the permit-all constructor fence cannot refuse")
            }
        }
    }

    /// [`Self::new`] with each shared-store mutation delegated to `apply`.
    ///
    /// Opening/migrating the store, persisting a newly built sidecar and rebuilding FTS are
    /// separate groups; loading or building the HNSW remains outside the callback.
    pub fn new_fenced<F>(
        db_path: &Path,
        config: SearchConfig,
        mut apply: F,
    ) -> Result<FenceOutcome<Self>, SearchError>
    where
        F: FnMut(
            &mut dyn FnMut(
                &mut dyn FnMut() -> ControlFlow<()>,
            ) -> ControlFlow<(), Result<(), SearchError>>,
        ) -> FenceOutcome<Result<(), SearchError>>,
    {
        let SearchConfig { embedder: embedder_config, execution } = config;
        embedder_config.validate()?;
        let store = match Self::open_store_fenced(db_path, "semantic", &mut apply)? {
            FenceOutcome::Applied(store) => store,
            FenceOutcome::TransientRefusal => return Ok(FenceOutcome::TransientRefusal),
            FenceOutcome::Superseded => return Ok(FenceOutcome::Superseded),
            FenceOutcome::Released => return Ok(FenceOutcome::Released),
        };
        let embedder = Embedder::new(embedder_config);
        let dim = match Self::resolve_open_dimension(&store, &embedder, &mut apply)? {
            FenceOutcome::Applied(Some(dim)) => dim,
            FenceOutcome::Applied(None) => {
                drop(store);
                return Self::fts_only_fenced(db_path, &mut apply);
            }
            FenceOutcome::TransientRefusal => return Ok(FenceOutcome::TransientRefusal),
            FenceOutcome::Superseded => return Ok(FenceOutcome::Superseded),
            FenceOutcome::Released => return Ok(FenceOutcome::Released),
        };
        // The label must describe the loaded index, not a publication racing with the
        // load. Read it on both sides of the load and discard the pair if a peer moved it
        // in between; a later replace then rebuilds the index instead of trusting it.
        let label_before = store.reference_collection_fingerprint("platform")?;
        let (index, built_generation, identity_verified) =
            Self::load_or_build_index_unpublished(&store, dim, Some(&embedder))?;
        let label_after = store.reference_collection_fingerprint("platform")?;
        let loaded_reference_fingerprint =
            if label_before == label_after { label_before } else { None };
        info!(vectors = index.len(), dim, "search index loaded");

        if let Some(generation) = built_generation {
            if let Some(mut prepared) =
                Self::prepare_built(&store, dim, Some(&embedder), &index, generation)
            {
                let persisted = Self::fenced_checkpointed_value(&mut apply, |_| {
                    ControlFlow::Continue(Self::install_prepared_built(&store, &mut prepared))
                })?;
                match persisted {
                    FenceOutcome::Applied(()) => prepared.finish(),
                    FenceOutcome::TransientRefusal => return Ok(FenceOutcome::TransientRefusal),
                    FenceOutcome::Superseded => return Ok(FenceOutcome::Superseded),
                    FenceOutcome::Released => return Ok(FenceOutcome::Released),
                }
            }
        }

        match Self::fenced_checkpointed_value(&mut apply, |checkpoint| {
            Self::ensure_fts_checkpointed(&store, checkpoint)
        })? {
            FenceOutcome::Applied(()) => {}
            FenceOutcome::TransientRefusal => return Ok(FenceOutcome::TransientRefusal),
            FenceOutcome::Superseded => return Ok(FenceOutcome::Superseded),
            FenceOutcome::Released => return Ok(FenceOutcome::Released),
        }

        let context_pending = store.startup_context_pending();
        Ok(FenceOutcome::Applied(Self {
            store,
            embedder: Some(embedder),
            index,
            dim,
            loaded_reference_fingerprint,
            accepted_native_sidecar: built_generation.is_none(),
            semantic_qualification: Cell::new(SemanticIndexQualification {
                identity_verified,
                context_pending,
                ..SemanticIndexQualification::default()
            }),
            batch_size: execution.batch_size(),
            concurrency: execution.concurrency(),
            workspace_roots: None,
            workspace_roots_epoch: 0,
            workspace_overlay_cache: Mutex::new(WorkspaceOverlayCache::default()),
            workspace_baseline_hash_mode: BaselineHashMode::RawFileBytes,
            serves_external_baseline: false,
            graph_context_provider: None,
            module_snapshot_source: None,
        }))
    }

    #[allow(clippy::type_complexity, reason = "the store's checkpointed apply signature")]
    pub(super) fn permit_checkpointed_apply(
        operation: &mut dyn FnMut(
            &mut dyn FnMut() -> ControlFlow<()>,
        ) -> ControlFlow<(), Result<(), SearchError>>,
    ) -> FenceOutcome<Result<(), SearchError>> {
        let mut checkpoint = || ControlFlow::Continue(());
        match operation(&mut checkpoint) {
            ControlFlow::Continue(result) => FenceOutcome::Applied(result),
            ControlFlow::Break(()) => unreachable!("permit-all checkpoint cannot cancel"),
        }
    }

    pub(super) fn open_store_fenced<A>(
        db_path: &Path,
        mode: &str,
        apply: &mut A,
    ) -> Result<FenceOutcome<Store>, SearchError>
    where
        A: FnMut(
            &mut dyn FnMut(
                &mut dyn FnMut() -> ControlFlow<()>,
            ) -> ControlFlow<(), Result<(), SearchError>>,
        ) -> FenceOutcome<Result<(), SearchError>>,
    {
        lifecycle::startup_snapshot(db_path, mode);
        // Opening stays inside the fence so a refused boot leaves no artifact behind: an
        // unadmitted daemon must not create this derived cache. The WAIT does not stay inside
        // it. Two processes may bootstrap the same database, and losing that race costs tens of
        // seconds; holding the fence across the wait would pin the interprocess lock and the
        // lease's own lifecycle mutex for all of it — exactly what splitting work into short
        // admissions exists to prevent, and enough to stall a shutdown or a peer's claim. So
        // every attempt is its own admission and the backoff runs with the fence released; the
        // half-open connection is dropped between attempts rather than carried across a window
        // in which this daemon does not own the workspace.
        enum OpenAttempt {
            Opened,
            Retry(SearchError),
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut store: Option<Store> = None;
        loop {
            let attempt = Self::fenced_checkpointed_value(&mut *apply, |checkpoint| {
                let opened = match Store::prepare_open_with_busy_timeout(
                    db_path,
                    crate::store::FENCED_OPEN_BUSY_TIMEOUT,
                ) {
                    Ok(opened) => opened,
                    Err(error) if crate::store::sqlite_bootstrap_retryable(&error) => {
                        return ControlFlow::Continue(Ok(OpenAttempt::Retry(error)));
                    }
                    Err(error) => return ControlFlow::Continue(Err(error)),
                };
                match opened.finish_open_checkpointed(checkpoint) {
                    Ok(ControlFlow::Continue(())) => {
                        store = Some(opened);
                        ControlFlow::Continue(Ok(OpenAttempt::Opened))
                    }
                    Ok(ControlFlow::Break(())) => ControlFlow::Break(()),
                    Err(error) if crate::store::sqlite_bootstrap_retryable(&error) => {
                        ControlFlow::Continue(Ok(OpenAttempt::Retry(error)))
                    }
                    Err(error) => ControlFlow::Continue(Err(error)),
                }
            })?;
            match attempt {
                FenceOutcome::Applied(OpenAttempt::Opened) => {
                    let opened = store.take().expect("an admitted store open produces the store");
                    opened.restore_operational_busy_timeout()?;
                    return Ok(FenceOutcome::Applied(opened));
                }
                FenceOutcome::Applied(OpenAttempt::Retry(error)) => {
                    if std::time::Instant::now() >= deadline {
                        return Err(error);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                FenceOutcome::TransientRefusal => return Ok(FenceOutcome::TransientRefusal),
                FenceOutcome::Superseded => return Ok(FenceOutcome::Superseded),
                FenceOutcome::Released => return Ok(FenceOutcome::Released),
            }
        }
    }

    /// Run one value-producing operation only when `apply` admits it. The erased callback shape
    /// matches `WorkspaceLease::with_ownership` without making this crate depend on the MCP host.
    pub(super) fn fenced_value<T, F, A>(
        apply: &mut A,
        operation: F,
    ) -> Result<FenceOutcome<T>, SearchError>
    where
        F: FnOnce() -> Result<T, SearchError>,
        A: FnMut(
            &mut dyn FnMut() -> Result<(), SearchError>,
        ) -> FenceOutcome<Result<(), SearchError>>,
    {
        let mut operation = Some(operation);
        let mut value = None;
        let mut erased = || {
            let operation = operation.take().ok_or_else(|| {
                SearchError::Index("fenced apply operation invoked more than once".to_owned())
            })?;
            value = Some(operation()?);
            Ok(())
        };
        match apply(&mut erased) {
            FenceOutcome::TransientRefusal => Ok(FenceOutcome::TransientRefusal),
            FenceOutcome::Superseded => Ok(FenceOutcome::Superseded),
            FenceOutcome::Released => Ok(FenceOutcome::Released),
            FenceOutcome::Applied(Err(error)) => Err(error),
            FenceOutcome::Applied(Ok(())) => value.map(FenceOutcome::Applied).ok_or_else(|| {
                SearchError::Index(
                    "fenced apply callback admitted without invoking the operation".to_owned(),
                )
            }),
        }
    }

    pub(super) fn fenced_value_retrying<T, F, A, R>(
        apply: &mut A,
        mut operation: F,
        retry_transient: &mut R,
    ) -> Result<FenceOutcome<T>, SearchError>
    where
        F: FnMut() -> Result<T, SearchError>,
        A: FnMut(
            &mut dyn FnMut() -> Result<(), SearchError>,
        ) -> FenceOutcome<Result<(), SearchError>>,
        R: FnMut() -> bool + ?Sized,
    {
        loop {
            match Self::fenced_value(apply, &mut operation)? {
                FenceOutcome::TransientRefusal if retry_transient() => {}
                outcome => return Ok(outcome),
            }
        }
    }

    /// Erased host adapter for one atomic transaction that must remain fenced but can refresh
    /// the lease heartbeat and observe terminal shutdown at bounded row boundaries.
    ///
    /// `operation` is `FnMut`, not `FnOnce`: a checkpoint releases and re-takes the
    /// interprocess lock, so a refusal can arrive AFTER the callback was admitted. The host
    /// answers that by rolling the transaction back and running the whole thing again, and an
    /// adapter that had handed its operation away would meet the retry with nothing to run.
    pub(super) fn fenced_checkpointed_value<T, F, A>(
        apply: &mut A,
        mut operation: F,
    ) -> Result<FenceOutcome<T>, SearchError>
    where
        F: FnMut(&mut dyn FnMut() -> ControlFlow<()>) -> ControlFlow<(), Result<T, SearchError>>,
        A: FnMut(
            &mut dyn FnMut(
                &mut dyn FnMut() -> ControlFlow<()>,
            ) -> ControlFlow<(), Result<(), SearchError>>,
        ) -> FenceOutcome<Result<(), SearchError>>,
    {
        let mut value = None;
        let mut erased = |checkpoint: &mut dyn FnMut() -> ControlFlow<()>| {
            // Each attempt starts from nothing: a value left by a rolled-back attempt would
            // otherwise be reported as this one's result.
            value = None;
            match operation(checkpoint) {
                ControlFlow::Break(()) => ControlFlow::Break(()),
                ControlFlow::Continue(Err(error)) => ControlFlow::Continue(Err(error)),
                ControlFlow::Continue(Ok(result)) => {
                    value = Some(result);
                    ControlFlow::Continue(Ok(()))
                }
            }
        };
        match apply(&mut erased) {
            FenceOutcome::TransientRefusal => Ok(FenceOutcome::TransientRefusal),
            FenceOutcome::Superseded => Ok(FenceOutcome::Superseded),
            FenceOutcome::Released => Ok(FenceOutcome::Released),
            FenceOutcome::Applied(Err(error)) => Err(error),
            FenceOutcome::Applied(Ok(())) => value.map(FenceOutcome::Applied).ok_or_else(|| {
                SearchError::Index(
                    "checkpointed fenced apply callback admitted without completing the operation"
                        .to_owned(),
                )
            }),
        }
    }

    /// Load a persisted vector index when it still matches the current embeddings, otherwise
    /// build it from SQLite and persist the result. Rebuilding the HNSW is the dominant cold-
    /// start cost; loading a prebuilt one is ~40x faster (see `examples/bench_vector_index.rs`).
    /// Only a real, model-backed, file-backed engine persists — in-memory and embedder-less
    /// (FTS-only / overlay) engines fall back to a plain build with no sidecar.
    /// Load or build an index without publishing the built sidecar. The fenced workspace
    /// constructor publishes that sidecar in its own apply group.
    pub(super) fn load_or_build_index_unpublished(
        store: &Store,
        dim: usize,
        embedder: Option<&Embedder>,
    ) -> Result<(VectorIndex, Option<i64>, bool), SearchError> {
        if let Some(key) = Self::persist_key(store, dim, embedder) {
            if let Some(index) = crate::vector_persist::try_load(store, &key) {
                info!(vectors = index.len(), "loaded persisted vector index");
                return Ok((index, None, true));
            }
        }
        let (generation, data, stored) = Self::load_index_snapshot(store, dim, embedder)?;
        #[cfg(test)]
        CONSTRUCTOR_APPLY_ACTIVE.with(|active| {
            assert!(!active.get(), "HNSW build ran inside the constructor apply callback")
        });
        let index = VectorIndex::build(dim, &data)?;
        let mut observed =
            lifecycle::Record::new(store.db_path(), "artifact_rebuilt", Reason::ExplicitRebuild);
        observed.outcome = Outcome::Completed;
        observed.emit(false);
        Ok((index, Some(generation), stored == 0))
    }

    pub(super) fn load_index_snapshot(
        store: &Store,
        dim: usize,
        embedder: Option<&Embedder>,
    ) -> Result<crate::store::IndexEmbeddingSnapshot, SearchError> {
        let Some(embedder) = embedder else {
            return store.load_index_embedding_snapshot(dim);
        };
        match store.load_index_embedding_snapshot_for_profile_with_token_layout(
            embedder.model_id(),
            dim,
            embedder.token_layout_claim(),
        ) {
            Ok(snapshot) => Ok(snapshot),
            Err(SearchError::Index(message)) if message == "embedding profile mismatch" => {
                tracing::warn!(
                    "semantic vectors are unavailable for the current embedding profile"
                );
                Ok((
                    store.embedding_generation()?,
                    Vec::new(),
                    store.stored_embedding_count()?.max(1),
                ))
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn load_embeddings_for_profile(
        store: &Store,
        embedder: &Embedder,
        dim: usize,
    ) -> Result<crate::store::EmbeddingsSnapshot, SearchError> {
        if store.embedding_profile_matches(embedder.model_id(), dim)? {
            store.load_all_embeddings_with_profile_and_token_layout(
                embedder.model_id(),
                dim,
                embedder.token_layout_claim(),
            )
        } else {
            Err(SearchError::Index("embedding profile mismatch".to_owned()))
        }
    }

    /// Build the vector index from SQLite and persist it (best-effort) when persistence applies.
    /// The persisted fingerprint is taken from the SAME `data` snapshot the index is built from —
    /// never a fresh DB read — so the sidecar can never describe a different state than the saved
    /// index. An empty index is not persisted (e.g. before the deferred embedding pass runs).
    pub(super) fn build_persisted_index(
        store: &Store,
        dim: usize,
        embedder: Option<&Embedder>,
    ) -> Result<VectorIndex, SearchError> {
        Self::build_persisted_index_with_progress(store, dim, embedder, None)
    }

    pub(super) fn prepare_built(
        store: &Store,
        dim: usize,
        embedder: Option<&Embedder>,
        index: &VectorIndex,
        generation: i64,
    ) -> Option<crate::vector_persist::PreparedPersist> {
        Self::prepare_built_with_progress(store, dim, embedder, index, generation, None)
    }

    pub(super) fn prepare_built_with_progress(
        store: &Store,
        dim: usize,
        embedder: Option<&Embedder>,
        index: &VectorIndex,
        generation: i64,
        progress: Option<&IndexPassToken>,
    ) -> Option<crate::vector_persist::PreparedPersist> {
        if index.is_empty() {
            return None;
        }
        let key = Self::persist_key(store, dim, embedder)?;
        match crate::vector_persist::prepare(index, &key, generation) {
            Ok(prepared) => Some(prepared),
            Err(error) => {
                if let Some(token) = progress {
                    token.finish(IndexPassState::Failed);
                }
                let mut record = lifecycle::Record::new(
                    store.db_path(),
                    "artifact_prepare",
                    Reason::ExplicitRebuild,
                );
                record.outcome = Outcome::Failed;
                record.emit(false);
                warn!("failed to prepare vector index: {error}");
                None
            }
        }
    }

    pub(super) fn build_persisted_index_with_progress(
        store: &Store,
        dim: usize,
        embedder: Option<&Embedder>,
        progress: Option<&IndexPassToken>,
    ) -> Result<VectorIndex, SearchError> {
        if let Some(token) = progress {
            token.phase(IndexPhase::Persisting);
        }
        let (generation, data) = match embedder {
            Some(embedder) => Self::load_embeddings_for_profile(store, embedder, dim)?,
            None => store.load_all_embeddings_with_generation(dim)?,
        };
        let index = VectorIndex::build(dim, &data)?;
        if let Some(mut prepared) =
            Self::prepare_built_with_progress(store, dim, embedder, &index, generation, progress)
        {
            if let Err(error) =
                Self::install_prepared_built_with_progress(store, &mut prepared, progress)
            {
                if let Some(token) = progress {
                    token.finish(IndexPassState::Failed);
                }
                warn!("failed to publish vector index: {error}");
            }
            prepared.finish();
        }
        let mut observed =
            lifecycle::Record::new(store.db_path(), "artifact_rebuilt", Reason::ExplicitRebuild);
        observed.outcome = Outcome::Completed;
        observed.emit(false);
        Ok(index)
    }

    pub(super) fn install_prepared_built(
        store: &Store,
        prepared: &mut crate::vector_persist::PreparedPersist,
    ) -> Result<(), SearchError> {
        Self::install_prepared_built_with_progress(store, prepared, None)
    }

    pub(super) fn install_prepared_built_with_progress(
        store: &Store,
        prepared: &mut crate::vector_persist::PreparedPersist,
        progress: Option<&IndexPassToken>,
    ) -> Result<(), SearchError> {
        let generation = store.embedding_generation().inspect_err(|_| {
            let mut record =
                lifecycle::Record::new(store.db_path(), "artifact_publish", Reason::ReadError);
            record.outcome = Outcome::Failed;
            record.examples.push("generation_read".to_owned());
            record.emit(false);
        })?;
        if generation != prepared.generation() {
            let mut record =
                lifecycle::Record::new(store.db_path(), "artifact_publish", Reason::ArtifactStale);
            record.outcome = Outcome::Refused;
            record.examples.push("generation_mismatch".to_owned());
            record.emit(false);
            return Err(SearchError::Index(
                "vector index changed while its sidecar was prepared".to_owned(),
            ));
        }
        if let Err(error) = prepared.install() {
            if let Some(token) = progress {
                token.finish(IndexPassState::Failed);
            }
            warn!("failed to persist vector index: {error}");
        }
        Ok(())
    }

    /// The persistence identity for this engine's index, or `None` when persistence does not
    /// apply (no embedder, or an in-memory database).
    pub(super) fn persist_key<'a>(
        store: &'a Store,
        dim: usize,
        embedder: Option<&'a Embedder>,
    ) -> Option<crate::vector_persist::PersistKey<'a>> {
        let model_id = embedder?.model_id();
        if store.db_path() == Path::new(":memory:") {
            return None;
        }
        Some(crate::vector_persist::PersistKey { db_path: store.db_path(), model_id, dim })
    }

    pub fn fts_only(db_path: &Path) -> Result<Self, SearchError> {
        match Self::fts_only_fenced(db_path, Self::permit_checkpointed_apply)? {
            FenceOutcome::Applied(engine) => Ok(engine),
            FenceOutcome::TransientRefusal | FenceOutcome::Superseded | FenceOutcome::Released => {
                unreachable!("the permit-all constructor fence cannot refuse")
            }
        }
    }

    /// [`Self::fts_only`] with store open/migration and FTS rebuild fenced separately.
    pub fn fts_only_fenced<F>(
        db_path: &Path,
        mut apply: F,
    ) -> Result<FenceOutcome<Self>, SearchError>
    where
        F: FnMut(
            &mut dyn FnMut(
                &mut dyn FnMut() -> ControlFlow<()>,
            ) -> ControlFlow<(), Result<(), SearchError>>,
        ) -> FenceOutcome<Result<(), SearchError>>,
    {
        let store = match Self::open_store_fenced(db_path, "fts", &mut apply)? {
            FenceOutcome::Applied(store) => store,
            FenceOutcome::TransientRefusal => return Ok(FenceOutcome::TransientRefusal),
            FenceOutcome::Superseded => return Ok(FenceOutcome::Superseded),
            FenceOutcome::Released => return Ok(FenceOutcome::Released),
        };
        let dim = 1024;
        let index = VectorIndex::new(dim)?;
        let loaded_reference_fingerprint = store.reference_collection_fingerprint("platform")?;

        match Self::fenced_checkpointed_value(&mut apply, |checkpoint| {
            Self::ensure_fts_checkpointed(&store, checkpoint)
        })? {
            FenceOutcome::Applied(()) => {}
            FenceOutcome::TransientRefusal => return Ok(FenceOutcome::TransientRefusal),
            FenceOutcome::Superseded => return Ok(FenceOutcome::Superseded),
            FenceOutcome::Released => return Ok(FenceOutcome::Released),
        }

        Ok(FenceOutcome::Applied(Self {
            store,
            embedder: None,
            index,
            dim,
            loaded_reference_fingerprint,
            accepted_native_sidecar: false,
            semantic_qualification: Cell::new(SemanticIndexQualification::default()),
            batch_size: EmbeddingExecutionPolicy::default().batch_size(),
            concurrency: EmbeddingExecutionPolicy::default().concurrency(),
            workspace_roots: None,
            workspace_roots_epoch: 0,
            workspace_overlay_cache: Mutex::new(WorkspaceOverlayCache::default()),
            workspace_baseline_hash_mode: BaselineHashMode::RawFileBytes,
            serves_external_baseline: false,
            graph_context_provider: None,
            module_snapshot_source: None,
        }))
    }

    pub fn semantic_overlay_only(
        db_path: &Path,
        config: SearchConfig,
    ) -> Result<Self, SearchError> {
        match Self::semantic_overlay_only_fenced(db_path, config, |apply| {
            Self::permit_checkpointed_apply(apply)
        })? {
            FenceOutcome::Applied(engine) => Ok(engine),
            FenceOutcome::TransientRefusal | FenceOutcome::Superseded | FenceOutcome::Released => {
                unreachable!("the permit-all constructor fence cannot refuse")
            }
        }
    }

    /// [`Self::semantic_overlay_only`] with store open/migration and FTS rebuild fenced separately.
    pub fn semantic_overlay_only_fenced<F>(
        db_path: &Path,
        config: SearchConfig,
        mut apply: F,
    ) -> Result<FenceOutcome<Self>, SearchError>
    where
        F: FnMut(
            &mut dyn FnMut(
                &mut dyn FnMut() -> ControlFlow<()>,
            ) -> ControlFlow<(), Result<(), SearchError>>,
        ) -> FenceOutcome<Result<(), SearchError>>,
    {
        let SearchConfig { embedder: embedder_config, execution } = config;
        embedder_config.validate()?;
        let store = match Self::open_store_fenced(db_path, "semantic_overlay", &mut apply)? {
            FenceOutcome::Applied(store) => store,
            FenceOutcome::TransientRefusal => return Ok(FenceOutcome::TransientRefusal),
            FenceOutcome::Superseded => return Ok(FenceOutcome::Superseded),
            FenceOutcome::Released => return Ok(FenceOutcome::Released),
        };
        let embedder = Embedder::new(embedder_config);
        let dim = match Self::resolve_open_dimension(&store, &embedder, &mut apply)? {
            FenceOutcome::Applied(Some(dim)) => dim,
            FenceOutcome::Applied(None) => {
                drop(store);
                return Self::fts_only_fenced(db_path, &mut apply);
            }
            FenceOutcome::TransientRefusal => return Ok(FenceOutcome::TransientRefusal),
            FenceOutcome::Superseded => return Ok(FenceOutcome::Superseded),
            FenceOutcome::Released => return Ok(FenceOutcome::Released),
        };
        let index = VectorIndex::new(dim)?;
        let loaded_reference_fingerprint = store.reference_collection_fingerprint("platform")?;

        match Self::fenced_checkpointed_value(&mut apply, |checkpoint| {
            Self::ensure_fts_checkpointed(&store, checkpoint)
        })? {
            FenceOutcome::Applied(()) => {}
            FenceOutcome::TransientRefusal => return Ok(FenceOutcome::TransientRefusal),
            FenceOutcome::Superseded => return Ok(FenceOutcome::Superseded),
            FenceOutcome::Released => return Ok(FenceOutcome::Released),
        }

        Ok(FenceOutcome::Applied(Self {
            store,
            embedder: Some(embedder),
            index,
            dim,
            loaded_reference_fingerprint,
            accepted_native_sidecar: false,
            semantic_qualification: Cell::new(SemanticIndexQualification::default()),
            batch_size: execution.batch_size(),
            concurrency: execution.concurrency(),
            workspace_roots: None,
            workspace_roots_epoch: 0,
            workspace_overlay_cache: Mutex::new(WorkspaceOverlayCache::default()),
            workspace_baseline_hash_mode: BaselineHashMode::RawFileBytes,
            serves_external_baseline: false,
            graph_context_provider: None,
            module_snapshot_source: None,
        }))
    }

    pub(super) fn ensure_fts_checkpointed(
        store: &Store,
        checkpoint: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> ControlFlow<(), Result<(), SearchError>> {
        let chunk_count = match store.chunk_count() {
            Ok(count) => count,
            Err(error) => return ControlFlow::Continue(Err(error)),
        };
        let fts_count = match store.fts_count() {
            Ok(count) => count,
            Err(error) => return ControlFlow::Continue(Err(error)),
        };
        if chunk_count > 0 && fts_count == 0 {
            info!(chunks = chunk_count, "populating FTS index from existing data");
            match store.rebuild_fts_checkpointed(checkpoint) {
                Ok(ControlFlow::Continue(())) => {}
                Ok(ControlFlow::Break(())) => return ControlFlow::Break(()),
                Err(error) => return ControlFlow::Continue(Err(error)),
            }
        }
        ControlFlow::Continue(Ok(()))
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Check the persisted profile before paying for a shared question vector.
    pub fn worktree_semantic_ready(&self) -> Result<bool, SearchError> {
        match self.embedder.as_ref() {
            Some(embedder) if self.vector_count() > 0 => {
                self.store.worktree_profile_matches(embedder)
            }
            _ => Ok(false),
        }
    }

    /// Fetch candidates from persisted rows and qualify each with the file hash from the same
    /// SQLite snapshot. Callers project root ids and match the saved generation's source hash.
    pub fn worktree_persisted_hits(
        &self,
        query: crate::worktree::WorktreeQuery<'_>,
        limit: usize,
        candidate_limit: usize,
        include: impl FnMut(&FileKey, &[u8]) -> bool,
    ) -> Result<crate::worktree::WorktreeSharedHits, SearchError> {
        self.store.worktree_persisted_hits(
            query,
            self.embedder.as_ref().map(|embedder| (embedder, &self.index)),
            limit,
            candidate_limit,
            include,
        )
    }

    /// Inject the graph-context provider (dependency-inverted). Once set, code chunks
    /// indexed afterwards are enriched with their outbound graph context before
    /// embedding. Idempotent; pass-through to the indexing paths.
    pub fn set_graph_context_provider(
        &mut self,
        provider: Arc<dyn crate::ports::GraphContextProvider>,
    ) {
        if let Ok(mut cache) = self.workspace_overlay_cache.lock() {
            cache.set_graph_context_provider(provider.clone());
        }
        self.graph_context_provider = Some(provider);
    }

    /// Install the provider of an already-verified graph publication without invalidating stable
    /// lexical overlay entries. The cache raises its wholesale fence so plans prepared with the
    /// previous semantic source cannot publish; keeping both pointers together ensures later
    /// watcher point refreshes do not render against the graph file current at daemon boot.
    pub fn replace_published_graph_context_provider(
        &mut self,
        provider: Arc<dyn crate::ports::GraphContextProvider>,
    ) -> Result<(), SearchError> {
        self.workspace_overlay_cache
            .lock()
            .map_err(|error| {
                SearchError::Index(format!("workspace overlay cache lock error: {error}"))
            })?
            .replace_graph_context_provider(provider.clone());
        self.graph_context_provider = Some(provider);
        Ok(())
    }

    /// Inject the resident-host snapshot source (dependency-inverted). Once set, the overlay's
    /// incremental reindex prefers the resident's shared parse. Does not touch cached entries:
    /// the source changes only HOW a file is read+parsed, never the chunk output.
    pub fn set_module_snapshot_source(&mut self, source: Arc<dyn ModuleSnapshotSource>) {
        self.module_snapshot_source = Some(source);
    }

    /// The injected resident-host snapshot source, cloned so the orchestrator can prefetch
    /// snapshots OFF the engine lock (the resident read must never overlap the engine lock).
    pub fn module_snapshot_source(&self) -> Option<Arc<dyn ModuleSnapshotSource>> {
        self.module_snapshot_source.clone()
    }

    /// The overlay paths currently marked dirty, awaiting a point refresh.
    pub fn workspace_overlay_dirty_paths(&self) -> Result<Vec<FileKey>, SearchError> {
        let cache = self
            .workspace_overlay_cache
            .lock()
            .map_err(|e| SearchError::Index(format!("workspace overlay cache lock error: {e}")))?;
        Ok(cache.dirty_paths_list())
    }

    /// How many overlay entries have been built from a resident-provided shared parse since the
    /// engine's workspace root was set. Observability for the resident-fed reindex (proves the
    /// shared-parse path fired, e.g. in a regression test).
    pub fn workspace_overlay_resident_fed_count(&self) -> Result<usize, SearchError> {
        let cache = self
            .workspace_overlay_cache
            .lock()
            .map_err(|e| SearchError::Index(format!("workspace overlay cache lock error: {e}")))?;
        Ok(cache.resident_fed_count())
    }
}
