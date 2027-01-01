use super::*;

impl SearchEngine {
    /// Run the fused embedding pass against a database without holding a live
    /// [`SearchEngine`]: opens its own connection (WAL — concurrent readers, single
    /// writer) so the engine's outer mutex stays free for lexical search during the
    /// long HTTP-bound embed. Returns the freshly built [`VectorIndex`] for the caller
    /// to swap into the live engine via [`Self::set_vector_index`].
    pub fn embed_pending_chunks_standalone(
        db_path: &Path,
        config: &SearchConfig,
        progress: Option<&Arc<IndexProgress>>,
        should_continue: Option<&(dyn Fn() -> bool + Sync)>,
    ) -> Result<VectorIndex, SearchError> {
        let store = Store::open(db_path)?;
        let (index, _) = Self::embed_pending_chunks_with_fence(
            &store,
            config,
            progress,
            should_continue,
            |operation| FenceOutcome::Applied(operation()),
            None,
        )?;
        Ok(index)
    }

    pub fn embed_pending_chunks_fenced<F>(
        db_path: &Path,
        config: &SearchConfig,
        progress: Option<&Arc<IndexProgress>>,
        should_continue: Option<&(dyn Fn() -> bool + Sync)>,
        apply: F,
    ) -> Result<FenceOutcome<VectorIndex>, SearchError>
    where
        F: FnMut(
            &mut dyn FnMut() -> Result<(), SearchError>,
        ) -> FenceOutcome<Result<(), SearchError>>,
    {
        Self::embed_pending_chunks_fenced_retrying(
            db_path,
            config,
            progress,
            should_continue,
            apply,
            || false,
        )
    }

    /// Workspace-fenced embedding with host-owned transient retry policy. A paid network batch
    /// stays in memory while only its SQLite commit is retried.
    pub fn embed_pending_chunks_fenced_retrying<F, R>(
        db_path: &Path,
        config: &SearchConfig,
        progress: Option<&Arc<IndexProgress>>,
        should_continue: Option<&(dyn Fn() -> bool + Sync)>,
        apply: F,
        retry_transient: R,
    ) -> Result<FenceOutcome<VectorIndex>, SearchError>
    where
        F: FnMut(
            &mut dyn FnMut() -> Result<(), SearchError>,
        ) -> FenceOutcome<Result<(), SearchError>>,
        R: FnMut() -> bool,
    {
        let mut pass = progress.map(IndexProgress::begin_pass);
        let token = pass.as_ref().map(ActivePass::token);
        let result = Self::embed_pending_chunks_fenced_retrying_owned(
            db_path,
            config,
            token.as_ref(),
            should_continue,
            apply,
            retry_transient,
        );
        if let Some(pass) = pass.as_mut() {
            pass.finish(match &result {
                Ok(FenceOutcome::Applied(_)) => IndexPassState::Ready,
                Ok(FenceOutcome::Superseded) => IndexPassState::Superseded,
                Ok(FenceOutcome::Released) => IndexPassState::Cancelled,
                _ => IndexPassState::Failed,
            });
        }
        result
    }

    pub fn embed_pending_chunks_fenced_retrying_owned<F, R>(
        db_path: &Path,
        config: &SearchConfig,
        progress: Option<&IndexPassToken>,
        should_continue: Option<&(dyn Fn() -> bool + Sync)>,
        mut apply: F,
        mut retry_transient: R,
    ) -> Result<FenceOutcome<VectorIndex>, SearchError>
    where
        F: FnMut(
            &mut dyn FnMut() -> Result<(), SearchError>,
        ) -> FenceOutcome<Result<(), SearchError>>,
        R: FnMut() -> bool,
    {
        let store = Store::open_existing(db_path)?;
        let embedder = Embedder::new(config.embedder.clone());
        let dim = match Self::resolve_pass_dimension(
            &store,
            &embedder,
            should_continue,
            &mut apply,
            Some(&mut retry_transient),
        )? {
            FenceOutcome::Applied(dim) => dim,
            FenceOutcome::TransientRefusal => return Ok(FenceOutcome::TransientRefusal),
            FenceOutcome::Superseded => return Ok(FenceOutcome::Superseded),
            FenceOutcome::Released => return Ok(FenceOutcome::Released),
        };
        let (index, completed) = Self::run_embedding_pass_owned(
            &store,
            &embedder,
            dim,
            config.execution.batch_size(),
            config.execution.concurrency(),
            progress,
            should_continue,
            &mut apply,
            Some(&mut retry_transient),
        )?;
        Ok(match completed {
            FenceOutcome::Applied(()) => FenceOutcome::Applied(index),
            FenceOutcome::TransientRefusal => FenceOutcome::TransientRefusal,
            FenceOutcome::Superseded => FenceOutcome::Superseded,
            FenceOutcome::Released => FenceOutcome::Released,
        })
    }

    pub(super) fn embed_pending_chunks_with_fence<F>(
        store: &Store,
        config: &SearchConfig,
        progress: Option<&Arc<IndexProgress>>,
        should_continue: Option<&(dyn Fn() -> bool + Sync)>,
        mut apply: F,
        mut retry_transient: Option<&mut dyn FnMut() -> bool>,
    ) -> Result<(VectorIndex, FenceOutcome<()>), SearchError>
    where
        F: FnMut(
            &mut dyn FnMut() -> Result<(), SearchError>,
        ) -> FenceOutcome<Result<(), SearchError>>,
    {
        let mut pass = progress.map(IndexProgress::begin_pass);
        let token = pass.as_ref().map(ActivePass::token);
        let embedder = Embedder::new(config.embedder.clone());
        let result = match Self::resolve_pass_dimension(
            store,
            &embedder,
            should_continue,
            &mut apply,
            retry_transient.as_mut().map(|retry| &mut **retry as &mut dyn FnMut() -> bool),
        ) {
            Ok(FenceOutcome::Applied(dim)) => Self::run_embedding_pass_owned(
                store,
                &embedder,
                dim,
                config.execution.batch_size(),
                config.execution.concurrency(),
                token.as_ref(),
                should_continue,
                &mut apply,
                retry_transient,
            ),
            Ok(other) => Self::cancelled_pass_index(store, &embedder, other),
            Err(error) => Err(error),
        };
        if let Some(pass) = pass.as_mut() {
            pass.finish(match &result {
                Ok((_, FenceOutcome::Applied(()))) => IndexPassState::Ready,
                Ok((_, FenceOutcome::Superseded)) => IndexPassState::Superseded,
                Ok((_, FenceOutcome::Released)) => IndexPassState::Cancelled,
                _ => IndexPassState::Failed,
            });
        }
        result
    }

    /// Atomically swap the in-memory vector index of a live engine. Brief operation
    /// held under the engine's outer mutex (the same lock semantic queries take while
    /// reading `self.index`), so a concurrent reader sees either the old or the new
    /// index, never a torn one.
    pub fn set_vector_index(&mut self, index: VectorIndex) {
        self.index = index;
        self.observe_live_index("live_index_replaced", Reason::Embedding, Outcome::Completed);
    }

    pub(super) fn observe_live_index(&self, kind: &'static str, reason: Reason, outcome: Outcome) {
        let mut observed = lifecycle::Record::new(self.store.db_path(), kind, reason);
        observed.outcome = outcome;
        observed.emit(kind == "live_index_evicted" && lifecycle::Context::current().is_some());
    }

    #[allow(clippy::too_many_arguments, reason = "independent controls and the publish fence")]
    pub(super) fn run_fenced_embedding_pass(
        store: &Store,
        embedder: &Embedder,
        dim: usize,
        ranges: &[std::ops::Range<usize>],
        items: &[(i64, String, String)],
        progress: Option<&IndexPassToken>,
        should_continue: Option<&(dyn Fn() -> bool + Sync)>,
        apply: &mut impl FnMut(
            &mut dyn FnMut() -> Result<(), SearchError>,
        ) -> FenceOutcome<Result<(), SearchError>>,
        retry_transient: &mut dyn FnMut() -> bool,
    ) -> Result<(VectorIndex, FenceOutcome<()>), SearchError> {
        let mut embedded = 0usize;
        let mut first_error = None;
        for range in ranges {
            let batch = &items[range.clone()];
            if should_continue.is_some_and(|keep_going| !keep_going()) {
                let (_, data) = Self::load_embeddings_for_profile(store, embedder, dim)?;
                return Ok((VectorIndex::build(dim, &data)?, FenceOutcome::Released));
            }
            match Self::fenced_value_retrying(apply, || Ok(()), retry_transient)? {
                FenceOutcome::Applied(()) => {}
                FenceOutcome::TransientRefusal => {
                    let (_, data) = Self::load_embeddings_for_profile(store, embedder, dim)?;
                    return Ok((VectorIndex::build(dim, &data)?, FenceOutcome::TransientRefusal));
                }
                FenceOutcome::Superseded => {
                    let (_, data) = Self::load_embeddings_for_profile(store, embedder, dim)?;
                    return Ok((VectorIndex::build(dim, &data)?, FenceOutcome::Superseded));
                }
                FenceOutcome::Released => {
                    let (_, data) = Self::load_embeddings_for_profile(store, embedder, dim)?;
                    return Ok((VectorIndex::build(dim, &data)?, FenceOutcome::Released));
                }
            }

            let refs: Vec<&str> = batch.iter().map(|(_, text, _)| text.as_str()).collect();
            let embeddings = match embedder.embed_batch(&refs) {
                Ok(embeddings) => embeddings,
                Err(error) => {
                    first_error = Some(error);
                    break;
                }
            };
            if let Some(progress) = progress {
                progress.advance(batch.len(), 1);
            }
            Self::observe_embedding_dimensions(&embeddings, dim, progress);
            let pairs: Vec<_> = batch
                .iter()
                .zip(embeddings)
                .map(|((id, _, key), embedding)| (*id, key.clone(), embedding))
                .collect();
            match Self::fenced_value_retrying(
                apply,
                || {
                    store.set_chunk_payload_embeddings_with_token_layout(
                        &pairs,
                        (embedder.model_id(), dim),
                        embedder.token_layout_claim(),
                    )
                },
                retry_transient,
            )? {
                FenceOutcome::Applied(()) => embedded += pairs.len(),
                FenceOutcome::TransientRefusal => {
                    let (_, data) = Self::load_embeddings_for_profile(store, embedder, dim)?;
                    return Ok((VectorIndex::build(dim, &data)?, FenceOutcome::TransientRefusal));
                }
                FenceOutcome::Superseded => {
                    let (_, data) = Self::load_embeddings_for_profile(store, embedder, dim)?;
                    return Ok((VectorIndex::build(dim, &data)?, FenceOutcome::Superseded));
                }
                FenceOutcome::Released => {
                    let (_, data) = Self::load_embeddings_for_profile(store, embedder, dim)?;
                    return Ok((VectorIndex::build(dim, &data)?, FenceOutcome::Released));
                }
            }
        }

        if let Some(progress) = progress {
            progress.phase(IndexPhase::Persisting);
        }
        let (generation, data) = Self::load_embeddings_for_profile(store, embedder, dim)?;
        let index = VectorIndex::build(dim, &data)?;
        if should_continue.is_some_and(|keep_going| !keep_going()) {
            return Ok((index, FenceOutcome::Released));
        }
        if let Some(error) = first_error {
            let outcome = Self::fenced_value_retrying(apply, || Ok(()), retry_transient)?;
            return if matches!(outcome, FenceOutcome::Applied(())) {
                Err(error)
            } else {
                Ok((index, outcome))
            };
        }
        let persisted = if let Some(mut prepared) = Self::prepare_built_with_progress(
            store,
            dim,
            Some(embedder),
            &index,
            generation,
            progress,
        ) {
            let outcome = Self::fenced_value_retrying(
                apply,
                || Self::install_prepared_built_with_progress(store, &mut prepared, progress),
                retry_transient,
            )?;
            if matches!(outcome, FenceOutcome::Applied(())) {
                prepared.finish();
            }
            outcome
        } else {
            FenceOutcome::Applied(())
        };
        if matches!(persisted, FenceOutcome::Applied(())) {
            info!(embedded, total_vectors = index.len(), "fused embedding complete");
        }
        Ok((index, persisted))
    }

    /// Core of the fused embedding phase, free of any borrow on a live engine so it can
    /// run against either `self.store` or a standalone connection. Reads the `code`
    /// chunks still missing an embedding, embeds their semantic text concurrently,
    /// updates each row, then builds and returns the vector index.
    #[cfg(test)]
    #[allow(
        clippy::too_many_arguments,
        reason = "the pass takes distinct execution controls plus the publish fence; bundling them only renames the same call contract"
    )]
    pub(super) fn run_embedding_pass(
        store: &Store,
        embedder: &Embedder,
        dim: usize,
        batch_size: usize,
        concurrency: usize,
        progress: Option<&Arc<IndexProgress>>,
        should_continue: Option<&(dyn Fn() -> bool + Sync)>,
        apply: &mut impl FnMut(
            &mut dyn FnMut() -> Result<(), SearchError>,
        ) -> FenceOutcome<Result<(), SearchError>>,
        retry_transient: Option<&mut dyn FnMut() -> bool>,
    ) -> Result<(VectorIndex, FenceOutcome<()>), SearchError> {
        let mut pass = progress.map(IndexProgress::begin_pass);
        let token = pass.as_ref().map(ActivePass::token);
        let result = Self::run_embedding_pass_owned(
            store,
            embedder,
            dim,
            batch_size,
            concurrency,
            token.as_ref(),
            should_continue,
            apply,
            retry_transient,
        );
        if let Some(pass) = pass.as_mut() {
            pass.finish(match &result {
                Ok((_, FenceOutcome::Applied(()))) => IndexPassState::Ready,
                Ok((_, FenceOutcome::Superseded)) => IndexPassState::Superseded,
                Ok((_, FenceOutcome::Released)) => IndexPassState::Cancelled,
                _ => IndexPassState::Failed,
            });
        }
        result
    }

    #[allow(clippy::too_many_arguments, reason = "independent controls and the publish fence")]
    pub(super) fn run_embedding_pass_owned(
        store: &Store,
        embedder: &Embedder,
        dim: usize,
        batch_size: usize,
        concurrency: usize,
        progress: Option<&IndexPassToken>,
        should_continue: Option<&(dyn Fn() -> bool + Sync)>,
        apply: &mut impl FnMut(
            &mut dyn FnMut() -> Result<(), SearchError>,
        ) -> FenceOutcome<Result<(), SearchError>>,
        mut retry_transient: Option<&mut dyn FnMut() -> bool>,
    ) -> Result<(VectorIndex, FenceOutcome<()>), SearchError> {
        let lifecycle_batch = Batch::new(store.db_path(), Reason::Embedding);
        let mut embedding_skipped = false;
        let lifecycle_result = lifecycle_batch.context().in_scope(|| {
            embedder.config().validate()?;
            Self::ensure_store_token_layout_claim(store, embedder)?;
            if !store.embedding_profile_matches(embedder.model_id(), dim)? {
                return Err(SearchError::Index("embedding profile mismatch".to_owned()));
            }
            let pending = store.load_pending_embedding_documents("code")?;
            lifecycle_batch.pending(pending.len() as u64);
            lifecycle_batch.requested(pending.len() as u64);
            if pending.is_empty() {
                if let Some(p) = progress {
                    p.phase(IndexPhase::Persisting);
                }
                embedding_skipped = true;
                let (generation, data) = Self::load_embeddings_for_profile(store, embedder, dim)?;
                let index = VectorIndex::build(dim, &data)?;
                // The sidecar is a shared artifact like any other; a caller that may no longer
                // write leaves it to whoever may.
                if should_continue.is_some_and(|keep_going| !keep_going()) {
                    return Ok((index, FenceOutcome::Released));
                }
                let persisted = if let Some(mut prepared) = Self::prepare_built_with_progress(
                    store,
                    dim,
                    Some(embedder),
                    &index,
                    generation,
                    progress,
                ) {
                    let mut persist = || {
                        Self::install_prepared_built_with_progress(store, &mut prepared, progress)
                    };
                    let outcome = match retry_transient.as_deref_mut() {
                        Some(retry) => Self::fenced_value_retrying(apply, &mut persist, retry)?,
                        None => Self::fenced_value(apply, persist)?,
                    };
                    if matches!(outcome, FenceOutcome::Applied(())) {
                        prepared.finish();
                    }
                    outcome
                } else {
                    FenceOutcome::Applied(())
                };
                return Ok((index, persisted));
            }

            let items: Vec<(i64, String, String)> = pending
                .into_iter()
                .map(|(id, doc)| {
                    (
                        id,
                        crate::document::semantic_text_for_indexed_document(&doc),
                        crate::document::semantic_key_for_indexed_document(&doc),
                    )
                })
                .collect();
            let total = items.len();

            let texts: Vec<&str> = items.iter().map(|(_, text, _)| text.as_str()).collect();
            let ranges = embedder.batch_ranges(&texts, batch_size)?;
            let total_batches = ranges.len();

            if let Some(p) = &progress {
                p.set_totals(0, total, total_batches);
            }

            let concurrency = concurrency.min(total_batches.max(1));
            info!(chunks = total, batches = total_batches, concurrency, "embedding fused chunks");

            if let Some(retry_transient) = retry_transient {
                return Self::run_fenced_embedding_pass(
                    store,
                    embedder,
                    dim,
                    &ranges,
                    &items,
                    progress,
                    should_continue,
                    apply,
                    retry_transient,
                );
            }

            // Fan batches of (chunk_id, text) out to embedder workers; the main thread
            // applies each batch's vectors (SQLite is single-writer). Nothing larger than
            // one batch is held per worker, so peak RAM stays bounded by the batch size.
            let (task_tx, task_rx) =
                crossbeam_channel::bounded::<Vec<(i64, String, String)>>(concurrency * 2);
            let (result_tx, result_rx) = crossbeam_channel::bounded::<
                Result<Vec<(i64, String, Vec<f32>)>, SearchError>,
            >(concurrency * 2);

            let workers: Vec<std::thread::JoinHandle<()>> = (0..concurrency)
                .map(|_| {
                    let rx = task_rx.clone();
                    let tx = result_tx.clone();
                    let emb = embedder.clone();
                    let prog = progress.cloned();
                    let context = lifecycle_batch.context();
                    std::thread::spawn(move || {
                        context.in_scope(|| {
                            while let Ok(batch) = rx.recv() {
                                let refs: Vec<&str> =
                                    batch.iter().map(|(_, t, _)| t.as_str()).collect();
                                let out = match emb.embed_batch(&refs) {
                                    Ok(embs) => {
                                        Self::observe_embedding_dimensions(
                                            &embs,
                                            dim,
                                            prog.as_ref(),
                                        );
                                        if let Some(p) = &prog {
                                            p.advance(batch.len(), 1);
                                        }
                                        Ok(batch
                                            .iter()
                                            .map(|(id, _, key)| (*id, key.clone()))
                                            .zip(embs)
                                            .map(|((id, key), embedding)| (id, key, embedding))
                                            .collect())
                                    }
                                    Err(e) => Err(e),
                                };
                                if tx.send(out).is_err() {
                                    break;
                                }
                            }
                        })
                    })
                })
                .collect();

            drop(task_rx);
            drop(result_tx);

            let producer = {
                std::thread::spawn(move || {
                    for range in ranges {
                        if task_tx.send(items[range].to_vec()).is_err() {
                            break;
                        }
                    }
                })
            };

            let mut embedded = 0usize;
            let mut errors = 0usize;
            let mut first_error = None;
            let mut stopped = None;
            while let Ok(result) = result_rx.recv() {
                // Asked between batches, never inside one: a pass over a large configuration runs
                // for hours, and the caller's right to write may not outlive it.
                if should_continue.is_some_and(|keep_going| !keep_going()) {
                    stopped = Some(FenceOutcome::Released);
                    break;
                }
                match result {
                    Ok(pairs) => {
                        let batch_len = pairs.len();
                        let outcome = match Self::fenced_value(apply, || {
                            store.set_chunk_payload_embeddings_with_token_layout(
                                &pairs,
                                (embedder.model_id(), dim),
                                embedder.token_layout_claim(),
                            )
                        }) {
                            Ok(outcome) => outcome,
                            Err(error) => {
                                first_error.get_or_insert(error);
                                break;
                            }
                        };
                        match outcome {
                            FenceOutcome::Applied(()) => {}
                            FenceOutcome::TransientRefusal => {
                                stopped = Some(FenceOutcome::TransientRefusal);
                                break;
                            }
                            FenceOutcome::Superseded => {
                                stopped = Some(FenceOutcome::Superseded);
                                break;
                            }
                            FenceOutcome::Released => {
                                stopped = Some(FenceOutcome::Released);
                                break;
                            }
                        }
                        embedded += batch_len;
                    }
                    Err(e) => {
                        warn!("embedding batch failed after retries: {e}");
                        errors += 1;
                        first_error.get_or_insert(e);
                    }
                }
            }
            // Closed before the joins in every path: a worker parked on a send into a channel
            // nobody reads any more would never finish, and the stop path leaves exactly that.
            drop(result_rx);

            if producer.join().is_err() {
                first_error.get_or_insert_with(|| {
                    crate::EmbeddingFailure::new(crate::EmbeddingFailureCode::EmbeddingFailed)
                        .into()
                });
            }
            for w in workers {
                if w.join().is_err() {
                    first_error.get_or_insert_with(|| {
                        crate::EmbeddingFailure::new(crate::EmbeddingFailureCode::EmbeddingFailed)
                            .into()
                    });
                }
            }
            if let Some(p) = &progress {
                p.phase(IndexPhase::Persisting);
            }

            let (generation, data) = Self::load_embeddings_for_profile(store, embedder, dim)?;
            let index = VectorIndex::build(dim, &data)?;
            // Asked once more before the sidecar: a takeover landing after the last batch would
            // otherwise still leave this pass's index description behind for the new owner.
            let stopped = stopped.or_else(|| {
                should_continue
                    .is_some_and(|keep_going| !keep_going())
                    .then_some(FenceOutcome::Released)
            });
            if let Some(outcome) = stopped {
                // The vectors already written stay — they were written while the caller still had
                // the right to. What is skipped is the persisted sidecar, the one artifact a
                // stopped pass would leave behind for whoever writes this database next; the index
                // itself is still returned, so this process keeps answering semantic queries from
                // what it has.
                warn!(embedded, errors, "embedding pass stopped early; sidecar not persisted");
                return Ok((index, outcome));
            }
            if let Some(error) = first_error {
                let outcome = Self::fenced_value(apply, || Ok(()))?;
                return if matches!(outcome, FenceOutcome::Applied(())) {
                    Err(error)
                } else {
                    Ok((index, outcome))
                };
            }
            let persisted = if let Some(mut prepared) = Self::prepare_built_with_progress(
                store,
                dim,
                Some(embedder),
                &index,
                generation,
                progress,
            ) {
                let outcome = Self::fenced_value(apply, || {
                    Self::install_prepared_built_with_progress(store, &mut prepared, progress)
                })?;
                if matches!(outcome, FenceOutcome::Applied(())) {
                    prepared.finish();
                }
                outcome
            } else {
                FenceOutcome::Applied(())
            };
            match persisted {
                FenceOutcome::Applied(()) => {}
                FenceOutcome::TransientRefusal => {
                    return Ok((index, FenceOutcome::TransientRefusal));
                }
                FenceOutcome::Superseded => return Ok((index, FenceOutcome::Superseded)),
                FenceOutcome::Released => return Ok((index, FenceOutcome::Released)),
            }

            info!(embedded, errors, total_vectors = index.len(), "fused embedding complete");
            Ok((index, FenceOutcome::Applied(())))
        });
        if let Ok(pending_after) = store.pending_embedding_count("code") {
            lifecycle_batch.pending_after(pending_after);
        }
        let lifecycle_outcome = match &lifecycle_result {
            Ok((_, FenceOutcome::Applied(()))) if embedding_skipped => Outcome::Skipped,
            Ok((_, FenceOutcome::Applied(()))) => Outcome::Completed,
            Ok((_, FenceOutcome::TransientRefusal)) => Outcome::Refused,
            Ok((_, FenceOutcome::Superseded | FenceOutcome::Released)) => Outcome::Interrupted,
            Err(_) => Outcome::Failed,
        };
        if let Some(token) = progress {
            match &lifecycle_result {
                Ok((_, FenceOutcome::Applied(()))) => token.phase(IndexPhase::Persisting),
                Ok((_, FenceOutcome::Superseded)) => token.finish(IndexPassState::Superseded),
                Ok((_, FenceOutcome::Released)) => token.finish(IndexPassState::Cancelled),
                Ok((_, FenceOutcome::TransientRefusal)) => token.phase(IndexPhase::Persisting),
                _ => token.finish(IndexPassState::Failed),
            }
        }
        lifecycle_batch.finish(lifecycle_outcome);
        lifecycle_result
    }
}
