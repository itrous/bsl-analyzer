use super::*;

impl SearchEngine {
    pub fn index_directory(
        &mut self,
        root: &Path,
        progress: Option<&Arc<IndexProgress>>,
    ) -> Result<usize, SearchError> {
        let mut pass = progress.map(IndexProgress::begin_pass);
        let token = pass.as_ref().map(ActivePass::token);
        let progress = token.as_ref();
        let lifecycle_batch = Batch::new(self.store.db_path(), Reason::ExplicitRebuild);
        let lifecycle_result = lifecycle_batch.context().in_scope(|| {
        let bsl_files = self.boot_ingest_files(root);

        info!(total_files = bsl_files.len(), "scanning BSL files");

        let embedder = self.embedder.as_ref().ok_or_else(|| {
            SearchError::Embedder(
                "Cannot generate embeddings: embedder not configured. Set EMBEDDING_URL.".into(),
            )
        })?;
        let model_id = embedder.model_id().to_owned();
        let dimension = embedder.dimension();

        let mut tasks: Vec<FileTask> = Vec::new();
        let mut total_chunks = 0usize;

        for (key, file_path) in &bsl_files {
            let content = match stdx::read_gate::read_to_string(file_path) {
                Ok(c) => c,
                Err(e) => {
                    lifecycle::decision(self.store.db_path(), key, Reason::ReadError, None, None);
                    warn!(?file_path, "failed to read file: {e}");
                    if let Some(p) = progress { p.finish(IndexPassState::Failed); }
                    continue;
                }
            };

            let hash = blake3::hash(content.as_bytes());

            let (_, reason) = self.observed_file_hash(key, hash.as_bytes())?;
            if reason == Reason::Unchanged { continue; }

            let (documents, context_owed) = crate::document::prepare_indexed_documents(
                key,
                &content,
                self.graph_context_provider.as_deref(),
                Some(embedder),
            )?;
            let (chunks, graph_contexts, source_spans) =
                crate::document::chunks_contexts_and_spans(&documents);
            if chunks.is_empty() {
                continue;
            }
            let reuse_plan = self.store.plan_reusable_embeddings_for_documents(
                &key.root_id,
                &key.path,
                "code",
                &documents,
                &model_id,
                dimension,
                embedder.token_layout_claim(),
            )?;
            lifecycle_batch.reuse_misses(reuse_plan.payload_misses, reuse_plan.pending_misses);
            let mut embedding_slots = Vec::new();
            let texts: Vec<String> = documents
                .iter()
                .enumerate()
                .filter_map(|(slot, document)| {
                    if reuse_plan.sources[slot].is_some() {
                        None
                    } else {
                        embedding_slots.push(slot);
                        Some(crate::document::semantic_text_for_indexed_document(document))
                    }
                })
                .collect();

            let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
            let ranges = embedder.batch_ranges(&refs, self.batch_size)?;
            total_chunks += chunks.len();
            tasks.push(FileTask {
                key: key.clone(),
                reason,
                hash: hash.as_bytes().to_vec(),
                chunks,
                texts,
                embedding_slots,
                reuse_candidates: vec![None; documents.len()],
                reuse_plan,
                ranges,
                preparation_error: None,
                graph_contexts,
                context_owed,
                source_spans,
            });
        }

        if tasks.is_empty() {
            info!("no files need reindexing");
            return Ok(0);
        }

        lifecycle_batch.requested(
            tasks.iter().map(|task| task.texts.len() as u64).sum(),
        );

        let dim = self.dim;
        let total_batches: usize = tasks.iter().map(|t| t.ranges.len()).sum();


        if let Some(p) = &progress {
            p.set_totals(tasks.len(), total_chunks, total_batches);
        }

        let concurrency = self.concurrency.min(tasks.len());
        info!(
            files = tasks.len(),
            chunks = total_chunks,
            batches = total_batches,
            concurrency,
            "generating embeddings"
        );

        let (task_tx, task_rx) = crossbeam_channel::bounded::<FileTask>(concurrency * 2);
        let (result_tx, result_rx) = crossbeam_channel::bounded::<FileResult>(concurrency * 2);

        let workers: Vec<std::thread::JoinHandle<()>> = (0..concurrency)
            .map(|_| {
                let rx = task_rx.clone();
                let tx = result_tx.clone();
                let emb = embedder.clone();
                let prog = progress.cloned();

                let context = lifecycle_batch.context();
                std::thread::spawn(move || context.in_scope(|| {
                    while let Ok(task) = rx.recv() {
                        let mut embeddings = task
                            .reuse_candidates
                            .iter()
                            .map(|candidate| candidate.as_ref().map(|candidate| candidate.vector.clone()))
                            .collect::<Vec<_>>();
                        let mut error = task.preparation_error;

                        for range in &task.ranges {
                            if error.is_some() { break; }
                            let batch = &task.texts[range.clone()];
                            let refs: Vec<&str> = batch.iter().map(|s| s.as_str()).collect();
                            match emb.embed_batch(&refs) {
                                Ok(embs) => {
                                    Self::observe_embedding_dimensions(&embs, dim, prog.as_ref());
                                    for (offset, embedding) in embs.into_iter().enumerate() {
                                        let slot = task.embedding_slots[range.start + offset];
                                        embeddings[slot] = Some(embedding);
                                    }
                                    if let Some(p) = &prog {
                                        p.advance(batch.len(), 1);
                                    }
                                }
                                Err(e) => {
                                    error = Some(e);
                                    break;
                                }
                            }
                        }

                        let _ = tx.send(FileResult {
                            key: task.key,
                            reason: task.reason,
                            hash: task.hash,
                            chunks: task.chunks,
                            graph_contexts: task.graph_contexts,
                            context_owed: task.context_owed,
                            source_spans: task.source_spans,
                            reuse_candidates: task.reuse_candidates,
                            embeddings: match error {
                                None => Ok(embeddings
                                    .into_iter()
                                    .map(|embedding| {
                                        embedding.expect("every chunk has a reused or requested vector")
                                    })
                                    .collect()),
                                Some(e) => Err(e),
                            },
                        });
                    }
                }))
            })
            .collect();

        drop(task_rx);
        let producer_result_tx = result_tx.clone();
        drop(result_tx);

        let db_path = self.store.db_path().to_owned();
        let producer_embedder = embedder.clone();
        let producer_progress = progress.cloned();
        let producer_context = lifecycle_batch.context();
        let token_layout_claim = embedder.token_layout_claim().map(str::to_owned);
        let model_id_for_producer = model_id.clone();
        let dimension_for_producer = dimension;
        let batch_size = self.batch_size;
        let producer = std::thread::spawn(move || {
            let reuse_store = match Store::open_existing(&db_path) {
                Ok(store) => store,
                Err(error) => {
                    if let Some(task) = tasks.into_iter().next() {
                        let _ = producer_result_tx.send(FileResult {
                            key: task.key,
                            reason: task.reason,
                            hash: task.hash,
                            chunks: task.chunks,
                            graph_contexts: task.graph_contexts,
                            context_owed: task.context_owed,
                            source_spans: task.source_spans,
                            reuse_candidates: task.reuse_candidates,
                            embeddings: Err(error),
                        });
                    }
                    return;
                }
            };
            for mut task in tasks {
                match reuse_store.hydrate_reusable_embedding_plan(
                    &task.key.root_id,
                    &task.key.path,
                    "code",
                    &task.reuse_plan,
                    &model_id_for_producer,
                    dimension_for_producer,
                    token_layout_claim.as_deref(),
                ) {
                    Ok(hydrated) => {
                        producer_context.reuse_misses(hydrated.payload_misses, 0);
                        let mut fallback_count = 0_u64;
                        task.reuse_candidates = hydrated.candidates;
                        for slot in 0..task.reuse_candidates.len() {
                            if task.reuse_plan.sources[slot].is_some()
                                && task.reuse_candidates[slot].is_none()
                            {
                                let chunk = &task.chunks[slot];
                                task.embedding_slots.push(slot);
                                task.texts.push(crate::document::semantic_text_from_parts(
                                    &task.key.path,
                                    chunk.kind.label(),
                                    &chunk.name,
                                    task.graph_contexts[slot].as_deref().unwrap_or(""),
                                    &chunk.text,
                                ));
                                fallback_count = fallback_count.saturating_add(1);
                            }
                        }
                        if fallback_count > 0 {
                            producer_context.requested(fallback_count);
                            let refs = task.texts.iter().map(String::as_str).collect::<Vec<_>>();
                            match producer_embedder.batch_ranges(&refs, batch_size) {
                                Ok(ranges) => {
                                    let added = ranges.len().saturating_sub(task.ranges.len());
                                    task.ranges = ranges;
                                    if let Some(progress) = &producer_progress {
                                        progress.add_batches(added);
                                    }
                                }
                                Err(error) => task.preparation_error = Some(error),
                            }
                        }
                    }
                    Err(error) => task.preparation_error = Some(error),
                }
                if task_tx.send(task).is_err() {
                    break;
                }
            }
        });

        let mut indexed = 0usize;
        let mut first_error = None;
        while let Ok(result) = result_rx.recv() {
            match result.embeddings {
                Ok(embeddings) => {
                    if let Err(error) = lifecycle::with_reason(result.reason, || self.store.reindex_file_with_identity_reuse_and_source_spans(
                        &result.key.root_id,
                        &result.key.path,
                        &result.hash,
                        &result.chunks,
                        Some(&embeddings),
                        Some(&result.graph_contexts),
                        &model_id,
                        dimension,
                        embedder.token_layout_claim(),
                        &result.source_spans,
                        Some(&result.reuse_candidates),
                    )) {
                        first_error.get_or_insert(error);
                        continue;
                    }
                    if result.context_owed {
                        if let Err(error) = self.owe_graph_contexts([&result.key]) {
                            first_error.get_or_insert(error);
                        }
                    }
                    indexed += 1;
                    debug!(file = %result.key.path, chunks = result.chunks.len(), "file indexed");
                }
                Err(e) => {
                    warn!(file = %result.key.path, "embedding failed after retries: {e}");
                    first_error.get_or_insert(e);
                }
            }
        }

        if producer.join().is_err() {
            first_error.get_or_insert_with(|| crate::EmbeddingFailure::new(crate::EmbeddingFailureCode::EmbeddingFailed).into());
        }
        for w in workers {
            if w.join().is_err() {
                first_error.get_or_insert_with(|| crate::EmbeddingFailure::new(crate::EmbeddingFailureCode::EmbeddingFailed).into());
            }
        }

        if let Some(p) = &progress {
            p.phase(IndexPhase::Persisting);
        }

        if let Some(error) = first_error {
            return Err(error);
        }
        self.index = Self::build_persisted_index_with_progress(&self.store, self.dim, self.embedder.as_ref(), progress)?;
        self.observe_live_index("live_index_replaced", Reason::ExplicitRebuild, Outcome::Completed);

        info!(indexed, total_vectors = self.index.len(), "indexing complete");
        Ok(indexed)
        });
        let lifecycle_outcome =
            if lifecycle_result.is_ok() { Outcome::Completed } else { Outcome::Failed };
        lifecycle_batch.finish(lifecycle_outcome);
        if let Some(pass) = pass.as_mut() {
            pass.finish(if lifecycle_result.is_ok() {
                IndexPassState::Ready
            } else {
                IndexPassState::Failed
            });
        }
        lifecycle_result
    }

    /// Ingest one file's chunks produced by the fused graph pass: writes chunk text,
    /// FTS rows, and the per-chunk graph context with NO embedding (filled later by
    /// [`Self::embed_pending_chunks_standalone`]), and records the file hash so an
    /// unchanged file is skipped next run. Chunks and contexts originate in the graph
    /// build, so no
    /// parsing or graph round-trip happens here — this is purely the storage write.
    pub fn ingest_fused_file(
        &mut self,
        key: &FileKey,
        hash: &[u8],
        chunks: &[crate::Chunk],
        graph_contexts: &[Option<String>],
    ) -> Result<(), SearchError> {
        let mut checkpoint = || ControlFlow::Continue(());
        match self.ingest_fused_file_checkpointed(
            key,
            hash,
            chunks,
            graph_contexts,
            &mut checkpoint,
        ) {
            ControlFlow::Continue(result) => result,
            ControlFlow::Break(()) => unreachable!("the permit-all checkpoint cannot cancel"),
        }
    }

    pub fn ingest_fused_file_checkpointed(
        &mut self,
        key: &FileKey,
        hash: &[u8],
        chunks: &[crate::Chunk],
        graph_contexts: &[Option<String>],
        checkpoint: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> ControlFlow<(), Result<(), SearchError>> {
        self.invalidate_semantic_coverage();
        match self.store.reindex_file_in_collection_checkpointed_with_source_spans(
            &key.root_id,
            &key.path,
            hash,
            "code",
            chunks,
            None,
            Some(graph_contexts),
            self.embedder.as_ref().map(|embedder| (embedder.model_id(), embedder.dim())),
            None,
            &[],
            checkpoint,
        ) {
            Ok(ControlFlow::Continue(_)) => ControlFlow::Continue(Ok(())),
            Ok(ControlFlow::Break(())) => ControlFlow::Break(()),
            Err(error) => ControlFlow::Continue(Err(error)),
        }
    }

    pub fn index_documents(
        &mut self,
        collection: &str,
        virtual_path: &str,
        version_hash: &[u8],
        documents: &[Document],
        progress: Option<&Arc<IndexProgress>>,
    ) -> Result<usize, SearchError> {
        let mut pass = progress.map(IndexProgress::begin_pass);
        let token = pass.as_ref().map(ActivePass::token);
        let progress = token.as_ref();
        let lifecycle_batch = Batch::new(self.store.db_path(), Reason::ExplicitRebuild);
        let lifecycle_result = lifecycle_batch.context().in_scope(|| {
            self.invalidate_reference_stamp(collection)?;
            let (stored_hash, reason) =
                self.observed_file_hash(&FileKey::configuration(virtual_path), version_hash)?;
            if let Some(stored_hash) = stored_hash {
                if stored_hash == version_hash {
                    info!(collection, documents = documents.len(), "documents unchanged, skipping");
                    return Ok(0);
                }
            }

            info!(collection, documents = documents.len(), "indexing documents");

            let embeddings = self.embed_documents(documents, progress, None)?;
            lifecycle::with_reason(reason, || {
                self.store.reindex_documents_with_identity(
                    collection,
                    virtual_path,
                    version_hash,
                    documents,
                    embeddings.as_deref(),
                    self.embedder
                        .as_ref()
                        .map(|embedder| (embedder.model_id(), embedder.dimension())),
                    self.embedder.as_ref().and_then(Embedder::token_layout_claim),
                )
            })?;
            if embeddings.is_some() {
                self.index = Self::build_persisted_index_with_progress(
                    &self.store,
                    self.dim,
                    self.embedder.as_ref(),
                    progress,
                )?;
                self.observe_live_index(
                    "live_index_replaced",
                    Reason::ExplicitRebuild,
                    Outcome::Completed,
                );
            }

            let count = documents.len();
            info!(collection, count, "document indexing complete");
            Ok(count)
        });
        let lifecycle_outcome =
            if lifecycle_result.is_ok() { Outcome::Completed } else { Outcome::Failed };
        lifecycle_batch.finish(lifecycle_outcome);
        if let Some(pass) = pass.as_mut() {
            pass.finish(if lifecycle_result.is_ok() {
                IndexPassState::Ready
            } else {
                IndexPassState::Failed
            });
        }
        lifecycle_result
    }

    /// Метка записанного справочного корпуса: сам корпус плюс эмбеддер, которым он
    /// записан.
    ///
    /// Тождество эмбеддера входит в метку, потому что корпус без векторов и корпус,
    /// векторизованный другой моделью или размерностью, для семантического поиска
    /// разные вещи, а текст документов у них один и тот же.
    pub(crate) fn reference_stamp(
        fingerprint: &str,
        model: Option<&str>,
        dim: Option<usize>,
    ) -> String {
        match (model, dim) {
            (Some(model), Some(dim)) => format!("{fingerprint}:{model}:{dim}"),
            (Some(model), None) => format!("{fingerprint}:{model}:default"),
            _ => format!("{fingerprint}:fts"),
        }
    }

    /// Запись в коллекцию мимо [`Self::replace_reference_collection_if_stale`] снимает
    /// метку корпуса: она описывает содержимое, которого после такой записи в коллекции
    /// уже нет, и уцелевшая метка заставила бы следующую публикацию молча не состояться.
    pub(super) fn invalidate_reference_stamp(
        &mut self,
        collection: &str,
    ) -> Result<(), SearchError> {
        self.store.clear_reference_collection_fingerprint(collection)?;
        if collection == "platform" {
            self.loaded_reference_fingerprint = None;
        }
        Ok(())
    }

    pub fn replace_reference_collection_if_stale(
        &mut self,
        collection: &str,
        virtual_path: &str,
        fingerprint: &str,
        documents: &[Document],
        progress: Option<&Arc<IndexProgress>>,
    ) -> Result<ReferenceCollectionReplaceOutcome, SearchError> {
        self.replace_reference_collection_if_stale_cancellable(
            collection,
            virtual_path,
            fingerprint,
            documents,
            progress,
            None,
        )
    }

    /// [`Self::replace_reference_collection_if_stale`] with prompt cancellation of embeddings.
    pub fn replace_reference_collection_if_stale_cancellable(
        &mut self,
        collection: &str,
        virtual_path: &str,
        fingerprint: &str,
        documents: &[Document],
        progress: Option<&Arc<IndexProgress>>,
        cancelled: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<ReferenceCollectionReplaceOutcome, SearchError> {
        let mut pass = progress.map(IndexProgress::begin_pass);
        let token = pass.as_ref().map(ActivePass::token);
        let progress = token.as_ref();
        let result = (|| {
            let semantic_stamp = Self::reference_stamp(
                fingerprint,
                self.embedding_storage_identity(),
                self.embedding_dimension(),
            );
            let committed = self.store.reference_collection_fingerprint(collection)?;
            if committed.as_deref() == Some(semantic_stamp.as_str()) {
                if self.loaded_reference_fingerprint != committed && self.embedder.is_some() {
                    self.index = Self::build_persisted_index_with_progress(
                        &self.store,
                        self.dim,
                        self.embedder.as_ref(),
                        progress,
                    )?;
                    self.observe_live_index(
                        "live_index_replaced",
                        Reason::ExplicitRebuild,
                        Outcome::Completed,
                    );
                }
                self.loaded_reference_fingerprint = committed;
                return Ok(ReferenceCollectionReplaceOutcome {
                    committed_fingerprint: semantic_stamp,
                    written: false,
                    embedding_failure: None,
                });
            }
            // A corpus that could not be vectorised is still worth publishing lexically: refusing
            // to publish it costs the caller find_docs entirely, and the stamp above records that
            // the published corpus has no vectors — so a later boot with a reachable embedder sees
            // a stale stamp and embeds it then. Without that stamp this degradation would be
            // permanent, which is why it is safe only now.
            let (embeddings, embedding_failure) = match self.embed_documents(
                documents,
                progress,
                cancelled.clone(),
            ) {
                Ok(embeddings) => (embeddings, None),
                Err(error) => {
                    if cancelled
                        .as_ref()
                        .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
                    {
                        return Err(error);
                    }
                    warn!(%error, collection, "reference corpus embedding failed, publishing lexical-only");
                    if let Some(token) = progress {
                        token.finish(IndexPassState::Failed);
                    }
                    (
                        None,
                        Some(error.embedding_failure().unwrap_or_else(|| {
                            crate::EmbeddingFailure::new(
                                crate::EmbeddingFailureCode::EmbeddingFailed,
                            )
                        })),
                    )
                }
            };
            let stamp = if embeddings.is_some() {
                semantic_stamp.clone()
            } else {
                Self::reference_stamp(fingerprint, None, None)
            };
            let preserve_semantic = (embeddings.is_none()
                && semantic_stamp != Self::reference_stamp(fingerprint, None, None))
            .then_some(semantic_stamp.as_str());
            let outcome = self.store.replace_reference_collection_with_identity(
                collection,
                virtual_path,
                &stamp,
                documents,
                embeddings.as_deref(),
                self.embedder.as_ref().map(|embedder| (embedder.model_id(), embedder.dimension())),
                self.embedder.as_ref().and_then(Embedder::token_layout_claim),
                preserve_semantic,
            )?;
            let embedding_failure = if embeddings.is_none()
                && !outcome.written
                && outcome.committed_fingerprint == semantic_stamp
            {
                None
            } else {
                embedding_failure
            };
            if self.loaded_reference_fingerprint.as_deref()
                != Some(outcome.committed_fingerprint.as_str())
                && self.embedder.is_some()
            {
                self.index = Self::build_persisted_index_with_progress(
                    &self.store,
                    self.dim,
                    self.embedder.as_ref(),
                    progress,
                )?;
                self.observe_live_index(
                    "live_index_replaced",
                    Reason::ExplicitRebuild,
                    Outcome::Completed,
                );
            }
            self.loaded_reference_fingerprint = Some(outcome.committed_fingerprint.clone());
            Ok(ReferenceCollectionReplaceOutcome {
                committed_fingerprint: outcome.committed_fingerprint,
                written: outcome.written,
                embedding_failure,
            })
        })();
        if let Some(pass) = pass.as_mut() {
            pass.finish(if result.is_ok() {
                IndexPassState::Ready
            } else {
                IndexPassState::Failed
            });
        }
        result
    }

    pub(super) fn observe_embedding_dimensions(
        vectors: &[Vec<f32>],
        dim: usize,
        progress: Option<&IndexPassToken>,
    ) {
        if vectors.iter().any(|vector| vector.len() != dim) {
            if let Some(token) = progress {
                token.finish(IndexPassState::Failed);
            }
        }
    }

    pub(super) fn embed_documents(
        &self,
        documents: &[Document],
        progress: Option<&IndexPassToken>,
        cancelled: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<Option<Vec<Vec<f32>>>, SearchError> {
        let Some(embedder) = &self.embedder else { return Ok(None) };
        let texts: Vec<String> = documents.iter().map(|d| d.body.clone()).collect();
        let dim = self.dim;
        let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
        let ranges = embedder.batch_ranges(&refs, self.batch_size)?;
        let total_batches = ranges.len();

        if let Some(p) = progress {
            p.set_totals(1, texts.len(), total_batches);
        }

        let concurrency = self.concurrency.min(total_batches.max(1));

        let (task_tx, task_rx) =
            crossbeam_channel::bounded::<(usize, Vec<String>)>(concurrency * 2);
        let (result_tx, result_rx) = crossbeam_channel::bounded::<(
            usize,
            Result<Vec<Vec<f32>>, SearchError>,
        )>(concurrency * 2);

        let workers: Vec<std::thread::JoinHandle<()>> = (0..concurrency)
            .map(|_| {
                let rx = task_rx.clone();
                let tx = result_tx.clone();
                let emb = embedder.clone();
                let prog = progress.cloned();
                let cancelled = cancelled.clone();

                std::thread::spawn(move || {
                    while let Ok((idx, batch)) = rx.recv() {
                        let refs: Vec<&str> = batch.iter().map(|s| s.as_str()).collect();
                        let result = match &cancelled {
                            Some(flag) => emb.embed_batch_cancellable(&refs, &|| {
                                flag.load(std::sync::atomic::Ordering::Acquire)
                            }),
                            None => emb.embed_batch(&refs),
                        };
                        if let Ok(vectors) = &result {
                            Self::observe_embedding_dimensions(vectors, dim, prog.as_ref());
                        }
                        if let (Ok(_), Some(p)) = (&result, &prog) {
                            p.advance(batch.len(), 1);
                        }
                        if tx.send((idx, result)).is_err() {
                            break;
                        }
                    }
                })
            })
            .collect();

        drop(task_rx);
        drop(result_tx);

        let producer = std::thread::spawn(move || {
            for (idx, range) in ranges.into_iter().enumerate() {
                if task_tx.send((idx, texts[range].to_vec())).is_err() {
                    break;
                }
            }
        });

        // Отказ батча не выходит из функции прямо здесь: незакрытый прогресс переживёт
        // вызов и навсегда оставит статус поиска в «идёт индексация», а воркеры останутся
        // неприсоединёнными. Ошибка запоминается, приём результатов прекращается, и
        // уборка ниже — общая для успеха и отказа.
        let mut results: Vec<(usize, Vec<Vec<f32>>)> = Vec::with_capacity(total_batches);
        let mut failure: Option<SearchError> = None;
        while let Ok((idx, result)) = result_rx.recv() {
            match result {
                Ok(embeddings) => results.push((idx, embeddings)),
                Err(error) => {
                    failure.get_or_insert(error);
                    break;
                }
            }
        }
        drop(result_rx);

        if producer.join().is_err() {
            failure.get_or_insert_with(|| {
                crate::EmbeddingFailure::new(crate::EmbeddingFailureCode::EmbeddingFailed).into()
            });
        }
        for w in workers {
            if w.join().is_err() {
                failure.get_or_insert_with(|| {
                    crate::EmbeddingFailure::new(crate::EmbeddingFailureCode::EmbeddingFailed)
                        .into()
                });
            }
        }

        if let Some(p) = progress {
            p.phase(IndexPhase::Persisting);
        }

        if let Some(error) = failure {
            return Err(error);
        }

        if results.len() != total_batches {
            return Err(
                crate::EmbeddingFailure::new(crate::EmbeddingFailureCode::EmbeddingFailed).into()
            );
        }
        results.sort_by_key(|(i, _)| *i);
        let all_embeddings: Vec<Vec<f32>> =
            results.into_iter().flat_map(|(_, embs)| embs).collect();
        Ok(Some(all_embeddings))
    }
}
