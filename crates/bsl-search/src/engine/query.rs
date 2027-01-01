use super::*;

impl SearchEngine {
    pub fn workspace_overlay_lexical_hits(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<(Vec<SearchHit>, HashSet<FileKey>), SearchError> {
        if self.workspace_roots.is_none() {
            return Ok((Vec::new(), HashSet::new()));
        }
        let overlay = self.refresh_workspace_overlay_snapshot(false)?;
        if overlay.is_empty() {
            return Ok((Vec::new(), HashSet::new()));
        }
        let hits = lexical_hits(&overlay, query, limit);
        Ok((hits, overlay.hidden_paths.clone()))
    }

    pub fn workspace_overlay_lexical_hits_read_only(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<(Vec<SearchHit>, HashSet<FileKey>), SearchError> {
        if self.workspace_roots.is_none() {
            return Ok((Vec::new(), HashSet::new()));
        }
        let overlay = self.workspace_overlay_snapshot()?;
        Ok((lexical_hits(&overlay, query, limit), overlay.hidden_paths))
    }

    pub fn workspace_overlay_semantic_hits(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<(Vec<SearchHit>, HashSet<FileKey>), SearchError> {
        if self.workspace_roots.is_none() {
            return Ok((Vec::new(), HashSet::new()));
        }
        let Some(embedder) = &self.embedder else {
            return Ok((Vec::new(), HashSet::new()));
        };
        // The resident snapshot contains only vectors a prior fenced publication installed.
        // Chunks lacking one remain lexical; the embedder below is used only for the query vector.
        let overlay = self.refresh_workspace_overlay_snapshot(false)?;
        if overlay.is_empty() {
            return Ok((Vec::new(), HashSet::new()));
        }
        let query_embedding = embedder.embed(query)?;
        let hits = semantic_hits(&overlay, &query_embedding, limit);
        Ok((hits, overlay.hidden_paths.clone()))
    }

    /// Overlay semantic hits from a caller-supplied query vector (embedded off the engine lock),
    /// so the direct/Postgres path embeds once instead of re-embedding here.
    pub fn workspace_overlay_semantic_hits_with_embedding(
        &self,
        query_embedding: &[f32],
        limit: usize,
    ) -> Result<(Vec<SearchHit>, HashSet<FileKey>), SearchError> {
        if self.workspace_roots.is_none() {
            return Ok((Vec::new(), HashSet::new()));
        }
        if self.embedder.is_none() {
            return Ok((Vec::new(), HashSet::new()));
        }
        let overlay = self.refresh_workspace_overlay_snapshot(false)?;
        if overlay.is_empty() {
            return Ok((Vec::new(), HashSet::new()));
        }
        let hits = semantic_hits(&overlay, query_embedding, limit);
        Ok((hits, overlay.hidden_paths.clone()))
    }

    pub fn workspace_overlay_semantic_hits_with_embedding_read_only(
        &self,
        query_embedding: &[f32],
        limit: usize,
    ) -> Result<(Vec<SearchHit>, HashSet<FileKey>), SearchError> {
        if self.workspace_roots.is_none() || self.embedder.is_none() {
            return Ok((Vec::new(), HashSet::new()));
        }
        let overlay = self.workspace_overlay_snapshot()?;
        Ok((semantic_hits(&overlay, query_embedding, limit), overlay.hidden_paths))
    }

    pub fn resolve_workspace_code_view(&self) -> Result<Option<ResolvedView>, SearchError> {
        if self.workspace_roots.is_none() {
            return Ok(None);
        }
        let baseline =
            BaselineRef::for_snapshot(CorpusId::WorkspaceCode, "local-workspace-baseline");
        let mut overlay = self.workspace_overlay_snapshot()?.overlay;
        overlay.baseline = baseline.clone();
        BaselineOverlaySearchService::new(
            LocalStoreBaselineAdapter::workspace_code(&self.store).with_token_layout_claim(
                self.embedder.as_ref().and_then(Embedder::token_layout_claim),
            ),
            LocalStoreBaselineAdapter::workspace_code(&self.store).with_token_layout_claim(
                self.embedder.as_ref().and_then(Embedder::token_layout_claim),
            ),
            InMemoryResolvedViewResolver,
        )
        .resolve_view(baseline, overlay)
    }

    /// The counts [`Self::resolve_workspace_code_view`] would report, without the view:
    /// the status line that asks for them needs two numbers, and the view behind them
    /// is the whole indexed corpus loaded into memory.
    pub fn resolve_workspace_code_view_counts(
        &self,
    ) -> Result<Option<ResolvedViewCounts>, SearchError> {
        if self.workspace_roots.is_none() {
            return Ok(None);
        }
        let baseline =
            BaselineRef::for_snapshot(CorpusId::WorkspaceCode, "local-workspace-baseline");
        let mut overlay = self.workspace_overlay_snapshot()?.overlay;
        overlay.baseline = baseline.clone();
        let per_file = self.store.count_indexed_documents_by_file(
            "code",
            self.embedder.as_ref().and_then(Embedder::token_layout_claim),
        )?;
        InMemoryResolvedViewResolver.resolve_counts(baseline, per_file, overlay).map(Some)
    }

    pub fn resolve_workspace_code_view_with<C, S>(
        &self,
        baseline: BaselineRef,
        catalog: C,
        content_store: S,
    ) -> Result<Option<ResolvedView>, SearchError>
    where
        C: SnapshotCatalog,
        S: SnapshotContentStore,
    {
        if self.workspace_roots.is_none() {
            return Ok(None);
        }

        let overlay = self.refresh_workspace_overlay_snapshot(false)?;
        let mut overlay = overlay.overlay;
        overlay.baseline = baseline.clone();
        let service =
            BaselineOverlaySearchService::new(catalog, content_store, InMemoryResolvedViewResolver);

        service.resolve_view(baseline, overlay)
    }

    pub fn resolve_workspace_code_view_from_documents(
        &self,
        baseline: BaselineRef,
        baseline_documents: Vec<crate::IndexedDocument>,
    ) -> Result<Option<ResolvedView>, SearchError> {
        if self.workspace_roots.is_none() {
            return Ok(None);
        }

        let overlay = self.refresh_workspace_overlay_snapshot(false)?;
        let mut overlay = overlay.overlay;
        overlay.baseline = baseline.clone();

        InMemoryResolvedViewResolver.resolve(baseline, baseline_documents, overlay).map(Some)
    }

    pub fn search(
        &self,
        query: &str,
        limit: usize,
        collection: Option<&str>,
    ) -> Result<Vec<SearchHit>, SearchError> {
        if collection == Some("code") {
            if let Some(overlay_hits) = self.search_with_workspace_overlay(query, limit)? {
                return Ok(overlay_hits);
            }
        }

        self.search_persisted(query, limit, collection)
    }

    /// Run a code search from a query vector embedded by the caller (off the engine lock), instead
    /// of embedding inline. Mirrors [`SearchEngine::search`] minus the embed step.
    pub fn search_with_embedding(
        &self,
        query_embedding: &[f32],
        limit: usize,
        collection: Option<&str>,
    ) -> Result<Vec<SearchHit>, SearchError> {
        if collection == Some("code") {
            if let Some(overlay_hits) =
                self.search_with_workspace_overlay_embedding(query_embedding, limit, true)?
            {
                return Ok(overlay_hits);
            }
        }

        self.search_persisted_with_embedding(query_embedding, limit, collection)
    }

    pub fn search_with_embedding_read_only(
        &self,
        query_embedding: &[f32],
        limit: usize,
        collection: Option<&str>,
    ) -> Result<Vec<SearchHit>, SearchError> {
        if collection == Some("code") {
            if let Some(hits) =
                self.search_with_workspace_overlay_embedding(query_embedding, limit, false)?
            {
                return Ok(hits);
            }
        }
        self.search_persisted_with_embedding(query_embedding, limit, collection)
    }

    pub(super) fn search_persisted(
        &self,
        query: &str,
        limit: usize,
        collection: Option<&str>,
    ) -> Result<Vec<SearchHit>, SearchError> {
        let embedder = self.embedder.as_ref().ok_or_else(|| {
            SearchError::Embedder(
                "Semantic search not configured. Set EMBEDDING_URL to enable.".into(),
            )
        })?;
        let query_embedding = embedder.embed(query)?;
        self.search_persisted_with_embedding(&query_embedding, limit, collection)
    }

    /// The persisted-search body after the query has already been embedded, so callers that
    /// embed once (the overlay merge, the lock-free request path) need not embed again.
    pub(super) fn search_persisted_with_embedding(
        &self,
        query_embedding: &[f32],
        limit: usize,
        collection: Option<&str>,
    ) -> Result<Vec<SearchHit>, SearchError> {
        let fetch_limit = if collection.is_some() { limit * 3 } else { limit };
        let results = self.index.search(query_embedding, fetch_limit)?;

        let ids: Vec<i64> = results.iter().map(|result| result.chunk_id).collect();
        let infos = self.store.chunks_by_ids(&ids)?;

        let mut hits = Vec::with_capacity(limit);
        for result in results {
            if hits.len() >= limit {
                break;
            }
            if let Some(info) = infos.get(&result.chunk_id).cloned() {
                if let Some(coll) = collection {
                    if info.collection != coll {
                        continue;
                    }
                }
                hits.push(SearchHit {
                    collection: info.collection,
                    root_id: info.root_id,
                    file_path: info.file_path,
                    symbol_name: info.symbol_name,
                    kind: info.kind,
                    text: info.text,
                    line_start: info.line_start,
                    line_end: info.line_end,
                    score: result.score,
                    source_span: info.source_span,
                });
            }
        }

        Ok(hits)
    }

    pub(super) fn search_with_workspace_overlay(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Option<Vec<SearchHit>>, SearchError> {
        if self.workspace_roots.is_none() {
            return Ok(None);
        }
        let Some(embedder) = &self.embedder else {
            return Ok(None);
        };
        // Snapshot before embedding so an empty overlay returns `None` without paying for a query
        // embed the persisted fallback would only repeat.
        let overlay = self.refresh_workspace_overlay_snapshot(false)?;
        if overlay.is_empty() {
            return Ok(None);
        }
        let query_embedding = embedder.embed(query)?;
        let mut combined =
            self.search_persisted_with_embedding(&query_embedding, limit * 3, Some("code"))?;
        combined.retain(|hit| {
            !overlay.hidden_paths.contains(&FileKey::new(&hit.root_id, &hit.file_path))
        });
        combined.extend(semantic_hits(&overlay, &query_embedding, limit));
        combined.sort_by(|lhs, rhs| rhs.score.total_cmp(&lhs.score));
        combined.truncate(limit);
        Ok(Some(combined))
    }

    /// The overlay-merged code search after the query has already been embedded, so the request
    /// path can embed once off the engine lock and the persisted fetch never re-embeds.
    pub(super) fn search_with_workspace_overlay_embedding(
        &self,
        query_embedding: &[f32],
        limit: usize,
        refresh: bool,
    ) -> Result<Option<Vec<SearchHit>>, SearchError> {
        if self.workspace_roots.is_none() {
            return Ok(None);
        }

        let overlay = if refresh {
            self.refresh_workspace_overlay_snapshot(false)?
        } else {
            self.workspace_overlay_snapshot()?
        };
        if overlay.is_empty() {
            return Ok(None);
        }

        let mut combined =
            self.search_persisted_with_embedding(query_embedding, limit * 3, Some("code"))?;
        combined.retain(|hit| {
            !overlay.hidden_paths.contains(&FileKey::new(&hit.root_id, &hit.file_path))
        });
        combined.extend(semantic_hits(&overlay, query_embedding, limit));
        combined.sort_by(|lhs, rhs| rhs.score.total_cmp(&lhs.score));
        combined.truncate(limit);
        Ok(Some(combined))
    }

    pub fn text_search(
        &self,
        query: &str,
        limit: usize,
        collection: Option<&str>,
    ) -> Result<Vec<SearchHit>, SearchError> {
        if collection == Some("code") {
            if let Some(overlay_hits) =
                self.text_search_with_workspace_overlay(query, limit, true)?
            {
                return Ok(overlay_hits);
            }
        }

        self.text_search_persisted(query, limit, collection)
    }

    pub fn text_search_read_only(
        &self,
        query: &str,
        limit: usize,
        collection: Option<&str>,
    ) -> Result<Vec<SearchHit>, SearchError> {
        if collection == Some("code") {
            if let Some(hits) = self.text_search_with_workspace_overlay(query, limit, false)? {
                return Ok(hits);
            }
        }
        self.text_search_persisted(query, limit, collection)
    }

    /// Find exact `code` method definitions matching `symbol_name` (case-insensitively) in files
    /// accepted by `path_matches`, merging persisted store chunks and any active workspace overlay.
    pub fn find_code_symbol_definitions_read_only(
        &self,
        symbol_name: &str,
        path_matches: impl Fn(&str) -> bool,
    ) -> Result<Vec<SearchHit>, SearchError> {
        let overlay = self
            .workspace_roots
            .is_some()
            .then(|| self.workspace_overlay_snapshot())
            .transpose()?;
        crate::lexical::find_code_symbol_definitions(
            &self.store,
            overlay.as_ref(),
            symbol_name,
            path_matches,
        )
    }

    /// Overlay-only exact `code` symbol definitions plus hidden baseline keys, for direct
    /// external-baseline serving that merges overlay and remote rows against one snapshot.
    pub fn workspace_overlay_symbol_definitions_read_only(
        &self,
        symbol_name: &str,
        path_matches: impl Fn(&str) -> bool,
    ) -> Result<(Vec<SearchHit>, HashSet<FileKey>), SearchError> {
        let Some(overlay) = self
            .workspace_roots
            .is_some()
            .then(|| self.workspace_overlay_snapshot())
            .transpose()?
        else {
            return Ok((Vec::new(), HashSet::new()));
        };
        let defs =
            crate::lexical::overlay_code_symbol_definitions(&overlay, symbol_name, path_matches);
        Ok((defs, overlay.hidden_paths))
    }

    pub(super) fn search_hit_from_chunk(info: crate::store::ChunkInfo, rank: f64) -> SearchHit {
        SearchHit {
            collection: info.collection,
            root_id: info.root_id,
            file_path: info.file_path,
            symbol_name: info.symbol_name,
            kind: info.kind,
            text: info.text,
            line_start: info.line_start,
            line_end: info.line_end,
            score: crate::lexical::rank_score(rank),
            source_span: info.source_span,
        }
    }

    pub(super) fn text_search_persisted(
        &self,
        query: &str,
        limit: usize,
        collection: Option<&str>,
    ) -> Result<Vec<SearchHit>, SearchError> {
        let results = self.store.text_search(query, limit, collection)?;

        let ids: Vec<i64> = results.iter().map(|result| result.chunk_id).collect();
        let infos = self.store.chunks_by_ids(&ids)?;

        let mut hits = Vec::with_capacity(results.len());
        for result in results {
            if let Some(info) = infos.get(&result.chunk_id).cloned() {
                hits.push(Self::search_hit_from_chunk(info, result.rank));
            }
        }

        Ok(hits)
    }

    pub(super) fn text_search_with_workspace_overlay(
        &self,
        query: &str,
        limit: usize,
        refresh: bool,
    ) -> Result<Option<Vec<SearchHit>>, SearchError> {
        if self.workspace_roots.is_none() {
            return Ok(None);
        }

        let overlay = if refresh {
            self.refresh_workspace_overlay_snapshot(false)?
        } else {
            self.workspace_overlay_snapshot()?
        };
        if overlay.is_empty() {
            return Ok(None);
        }

        let visible = self.store.visible_code_search(
            query,
            limit,
            &overlay.hidden_paths,
            &overlay.lexical_documents,
        )?;
        let mut combined: Vec<(f64, SearchHit)> = visible
            .persisted
            .into_iter()
            .map(|(rank, info)| (rank, Self::search_hit_from_chunk(info, rank)))
            .collect();
        combined.extend(visible.bm25.hits(overlay.lexical_documents.iter(), limit));
        // By the rank and not by the score: an `f32` cannot tell apart the ranks of a term
        // that most of the rows contain.
        combined.sort_by(crate::lexical::cmp_ranked_hits);
        combined.truncate(limit);
        Ok(Some(combined.into_iter().map(|(_, hit)| hit).collect()))
    }

    /// Clone the currently published workspace overlay without refreshing fingerprints,
    /// manifests, dirty paths, or the Store. Interactive queries use this after the host's
    /// fenced prefetch/apply attempt, so a refused apply serves the last resident publication.
    pub fn workspace_overlay_snapshot(&self) -> Result<WorkspaceOverlayIndex, SearchError> {
        let cache = self
            .workspace_overlay_cache
            .lock()
            .map_err(|e| SearchError::Index(format!("workspace overlay cache lock error: {e}")))?;
        Ok(cache.snapshot())
    }

    /// Refresh and snapshot the workspace overlay.
    ///
    /// `embed_missing` selects whether chunks without a cached vector may be embedded inline.
    pub(super) fn refresh_workspace_overlay_snapshot(
        &self,
        embed_missing: bool,
    ) -> Result<WorkspaceOverlayIndex, SearchError> {
        let roots = self
            .workspace_roots
            .as_ref()
            .ok_or_else(|| SearchError::Index("workspace root is not configured".to_owned()))?;
        let embedder = if embed_missing { self.embedder.as_ref() } else { None };
        // Only the embedding refresh may pay for a cold full-tree scan under the lock.
        let allow_cold_scan = embed_missing;
        let mut cache = self
            .workspace_overlay_cache
            .lock()
            .map_err(|e| SearchError::Index(format!("workspace overlay cache lock error: {e}")))?;
        if let Some(manifest_fingerprints) = self.dispatched_manifest_fingerprints()? {
            cache.refresh_with_manifest(
                &manifest_fingerprints,
                roots,
                embedder,
                self.batch_size,
                &self.store,
                allow_cold_scan,
            )?;
        } else {
            cache.refresh(
                &self.store,
                roots,
                embedder,
                self.batch_size,
                self.workspace_baseline_hash_mode,
                allow_cold_scan,
            )?;
        }
        Ok(cache.snapshot())
    }

    pub fn sync_indexed_documents_in_collection(
        &mut self,
        collection: &str,
        documents: &[crate::IndexedDocument],
        progress: Option<&Arc<IndexProgress>>,
    ) -> Result<usize, SearchError> {
        self.sync_indexed_documents_in_collection_with_embeddings(
            collection, documents, None, progress,
        )
    }

    pub fn sync_indexed_documents_in_collection_with_embeddings(
        &mut self,
        collection: &str,
        documents: &[crate::IndexedDocument],
        shared_embeddings: Option<&HashMap<String, Vec<f32>>>,
        progress: Option<&Arc<IndexProgress>>,
    ) -> Result<usize, SearchError> {
        let mut pass = progress.map(IndexProgress::begin_pass);
        let token = pass.as_ref().map(ActivePass::token);
        let progress = token.as_ref();
        let lifecycle_batch = Batch::new(self.store.db_path(), Reason::ExplicitRebuild);
        let lifecycle_result = lifecycle_batch.context().in_scope(|| {
            use std::collections::{BTreeMap, HashSet};

            self.invalidate_reference_stamp(collection)?;

            let mut grouped = BTreeMap::<FileKey, Vec<crate::IndexedDocument>>::new();
            for document in documents {
                grouped
                    .entry(FileKey::new(&document.root_id, &document.path))
                    .or_default()
                    .push(document.clone());
            }

            let desired: HashSet<&FileKey> = grouped.keys().collect();
            for (existing, _) in self.store.all_files_in_collection(collection)? {
                if !desired.contains(&existing) {
                    self.store.remove_file_with_token_layout(
                        &existing.root_id,
                        &existing.path,
                        collection,
                        self.embedder.as_ref().and_then(Embedder::token_layout_claim),
                    )?;
                }
            }

            let total_chunks = documents.len();

            if let Some(p) = progress {
                p.set_totals(
                    grouped.len(),
                    total_chunks,
                    grouped
                        .values()
                        .map(|documents| documents.len().div_ceil(self.batch_size.max(1)))
                        .sum(),
                );
            }

            let mut indexed = 0usize;
            for (key, mut file_documents) in grouped {
                file_documents.sort_by(|lhs, rhs| {
                    (lhs.line_start, lhs.line_end, lhs.symbol_name.as_str()).cmp(&(
                        rhs.line_start,
                        rhs.line_end,
                        rhs.symbol_name.as_str(),
                    ))
                });

                let file_hash = normalized_file_hash_for_indexed_documents(&file_documents);
                let (stored_hash, reason) = self.observed_file_hash(&key, &file_hash)?;
                if stored_hash.as_deref() == Some(file_hash.as_slice()) {
                    continue;
                }

                let embeddings = if let Some(embedder) = &self.embedder {
                    let mut vectors = vec![Vec::<f32>::new(); file_documents.len()];
                    let mut missing_indices = Vec::new();
                    let mut missing_texts = Vec::new();

                    for (idx, document) in file_documents.iter().enumerate() {
                        let embedding_key = semantic_key_for_indexed_document(document);
                        if let Some(shared_embedding) =
                            shared_embeddings.and_then(|items| items.get(&embedding_key))
                        {
                            if shared_embedding.len() != self.dim {
                                if let Some(token) = progress {
                                    token.finish(IndexPassState::Failed);
                                }
                            }
                            vectors[idx] = shared_embedding.clone();
                            if let Some(p) = progress {
                                p.advance(1, 0);
                            }
                        } else {
                            missing_indices.push(idx);
                            missing_texts.push(semantic_text_for_indexed_document(document));
                        }
                    }

                    let refs = missing_texts.iter().map(String::as_str).collect::<Vec<_>>();
                    let ranges = embedder.batch_ranges(&refs, self.batch_size)?;
                    // The totals above count requests by document count alone; a byte-bounded
                    // split can need more, and only the overflow is new work.
                    let estimated = file_documents.len().div_ceil(self.batch_size.max(1));
                    if let Some(p) = progress {
                        p.add_batches(ranges.len().saturating_sub(estimated));
                    }
                    for range in ranges {
                        let batch_vectors = embedder.embed_batch(&refs[range.clone()])?;
                        Self::observe_embedding_dimensions(&batch_vectors, self.dim, progress);
                        if let Some(p) = progress {
                            p.advance(range.len(), 1);
                        }

                        for (offset, embedding) in batch_vectors.into_iter().enumerate() {
                            let idx = missing_indices[range.start + offset];
                            vectors[idx] = embedding;
                        }
                    }

                    Some(vectors)
                } else {
                    None
                };

                lifecycle::with_reason(reason, || {
                    self.store.reindex_indexed_documents_in_collection(
                        &key.root_id,
                        &key.path,
                        &file_hash,
                        collection,
                        &file_documents,
                        embeddings.as_deref(),
                    )
                })?;
                indexed += 1;
            }

            if let Some(p) = progress {
                p.phase(IndexPhase::Persisting);
            }

            // Метка снимается и ПОСЛЕ записи, не только до неё: запись идёт файл за файлом,
            // отдельными транзакциями, и другой процесс успевает опубликовать локальный корпус
            // в середине — его метка описывала бы содержимое, которого здесь уже нет.
            self.invalidate_reference_stamp(collection)?;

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
}
