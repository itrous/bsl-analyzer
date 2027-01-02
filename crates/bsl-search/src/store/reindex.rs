use super::*;

impl Store {
    pub fn insert_chunk(
        &self,
        file_id: i64,
        chunk: &Chunk,
        embedding: Option<&[f32]>,
    ) -> Result<i64, SearchError> {
        let kind_str = match chunk.kind {
            code_chunk::ChunkKind::ModuleHeader => "header",
            code_chunk::ChunkKind::Procedure => "procedure",
            code_chunk::ChunkKind::Function => "function",
        };
        let annotations =
            if chunk.annotations.is_empty() { None } else { Some(chunk.annotations.join(",")) };
        let embedding_blob: Option<Vec<u8>> =
            embedding.map(|e| e.iter().flat_map(|f| f.to_le_bytes()).collect());

        let observation = Mutation::new(&self.path, Reason::Embedding);
        let tx = if embedding.is_some() {
            rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?
        } else {
            rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?
        };
        if embedding.is_some() {
            Self::check_legacy_embedding_write(&tx)?;
        }
        tx.execute(
            "INSERT INTO chunks (file_id, kind, symbol_name, is_export, annotations,
                                 line_start, line_end, text, embedding)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                file_id,
                kind_str,
                chunk.name,
                chunk.is_export as i32,
                annotations,
                chunk.line_start,
                chunk.line_end,
                chunk.text,
                embedding_blob,
            ],
        )?;
        let chunk_id = tx.last_insert_rowid();
        tx.commit()?;
        observation.finish(
            Outcome::Committed,
            Counts { embeddings_written: u64::from(embedding.is_some()), ..Counts::default() },
        );
        Ok(chunk_id)
    }

    pub fn reindex_file(
        &mut self,
        root_id: &str,
        path: &str,
        hash: &[u8],
        chunks: &[Chunk],
        embeddings: Option<&[Vec<f32>]>,
    ) -> Result<i64, SearchError> {
        self.reindex_file_in_collection(root_id, path, hash, "code", chunks, embeddings, None)
    }

    #[cfg(test)]
    #[allow(
        clippy::too_many_arguments,
        reason = "the write carries content, vectors and their identity, like the collection one"
    )]
    pub(crate) fn reindex_file_with_identity(
        &mut self,
        root_id: &str,
        path: &str,
        hash: &[u8],
        chunks: &[Chunk],
        embeddings: Option<&[Vec<f32>]>,
        graph_contexts: Option<&[Option<String>]>,
        model_id: &str,
        dimension: usize,
    ) -> Result<i64, SearchError> {
        self.reindex_file_with_identity_and_source_spans(
            root_id,
            path,
            hash,
            chunks,
            embeddings,
            graph_contexts,
            model_id,
            dimension,
            None,
            &[],
        )
    }

    #[cfg(test)]
    #[allow(
        clippy::too_many_arguments,
        reason = "the write carries content, vectors, identity and source spans"
    )]
    pub(crate) fn reindex_file_with_identity_and_source_spans(
        &mut self,
        root_id: &str,
        path: &str,
        hash: &[u8],
        chunks: &[Chunk],
        embeddings: Option<&[Vec<f32>]>,
        graph_contexts: Option<&[Option<String>]>,
        model_id: &str,
        dimension: usize,
        token_layout_claim: Option<&str>,
        source_spans: &[Option<SourceSpan>],
    ) -> Result<i64, SearchError> {
        self.reindex_file_with_identity_reuse_and_source_spans(
            root_id,
            path,
            hash,
            chunks,
            embeddings,
            graph_contexts,
            model_id,
            dimension,
            token_layout_claim,
            source_spans,
            None,
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the write carries content, vectors, identity, spans and reuse"
    )]
    pub(crate) fn reindex_file_with_identity_reuse_and_source_spans(
        &mut self,
        root_id: &str,
        path: &str,
        hash: &[u8],
        chunks: &[Chunk],
        embeddings: Option<&[Vec<f32>]>,
        graph_contexts: Option<&[Option<String>]>,
        model_id: &str,
        dimension: usize,
        token_layout_claim: Option<&str>,
        source_spans: &[Option<SourceSpan>],
        reuse_candidates: Option<&[Option<ReusableEmbedding>]>,
    ) -> Result<i64, SearchError> {
        let mut checkpoint = || ControlFlow::Continue(());
        match self.reindex_file_in_collection_checkpointed_with_reuse(
            root_id,
            path,
            hash,
            "code",
            chunks,
            embeddings,
            graph_contexts,
            Some((model_id, dimension)),
            token_layout_claim,
            source_spans,
            reuse_candidates,
            &mut checkpoint,
        )? {
            ControlFlow::Continue(file_id) => Ok(file_id),
            ControlFlow::Break(()) => unreachable!("the permit-all checkpoint cannot cancel"),
        }
    }

    /// Apply every persistent part of a workspace-root transition in one SQLite transaction.
    ///
    /// The external baseline manifest and value-keyed embedding cache are deliberately not
    /// touched: neither belongs to the mutable workspace keyspace. The caller prepares its cache
    /// and vector candidates before entering the fence, then swaps them only after this commits.
    pub(crate) fn apply_workspace_roots_transition(
        &mut self,
        change: WorkspaceStoreTransition<'_>,
        checkpoint: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, SearchError> {
        if checkpoint().is_break() {
            return Ok(ControlFlow::Break(()));
        }
        let mut observation = Mutation::new(&self.path, Reason::RootTransition);
        observation.record.examples = change
            .changed_root_ids
            .iter()
            .map(|root| format!("root:{}", crate::lifecycle::bounded(root, 128)))
            .chain(change.cleanup.iter().map(|key| {
                format!(
                    "code:{}:{}",
                    crate::lifecycle::bounded(&key.root_id, 64),
                    crate::lifecycle::bounded(&key.path, 128)
                )
            }))
            .take(crate::lifecycle::MAX_EXAMPLES)
            .collect();
        let mut counts = Counts::default();
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        for file in change.upserts {
            validate_source_spans_for_chunks(
                &file.source_spans,
                &file.chunks,
                change.token_layout_claim.is_some(),
            )?;
        }
        Self::check_token_layout_claim(&tx, change.token_layout_claim, &[])?;
        let mut rows = 0usize;
        let mut tick = || {
            rows += 1;
            rows.is_multiple_of(crate::engine::WORKSPACE_APPLY_BATCH_ROWS)
                && checkpoint().is_break()
        };

        for root_id in change.changed_root_ids {
            tx.execute(
                "DELETE FROM chunks_fts WHERE rowid IN (
                     SELECT c.id FROM chunks c JOIN files f ON f.id = c.file_id
                     WHERE f.collection = 'code' AND f.root_id = ?1
                 )",
                params![root_id],
            )?;
            observe_count(
                &tx,
                "SELECT COUNT(*) FROM chunks WHERE embedding IS NOT NULL AND file_id IN (SELECT id FROM files WHERE collection = 'code' AND root_id = ?1)",
                params![root_id],
                &mut counts.sqlite_vectors_removed,
            );
            tx.execute(
                "DELETE FROM files WHERE collection = 'code' AND root_id = ?1",
                params![root_id],
            )?;
            tx.execute(
                "DELETE FROM overlay_chunks_fts WHERE rowid IN (
                     SELECT c.id FROM overlay_chunks c
                     JOIN overlay_files f ON f.id = c.file_id
                     WHERE f.collection = 'code' AND f.root_id = ?1
                 )",
                params![root_id],
            )?;
            observe_count(
                &tx,
                "SELECT COUNT(*) FROM overlay_chunks WHERE embedding IS NOT NULL AND file_id IN (SELECT id FROM overlay_files WHERE collection = 'code' AND root_id = ?1)",
                params![root_id],
                &mut counts.overlay_vectors_removed,
            );
            tx.execute(
                "DELETE FROM overlay_files WHERE collection = 'code' AND root_id = ?1",
                params![root_id],
            )?;
            for table in ["overlay_fingerprint_cache", "context_dirty", "path_spellings"] {
                let sql = format!("DELETE FROM {table} WHERE root_id = ?1");
                tx.execute(&sql, params![root_id])?;
            }
            if tick() {
                if tx.rollback().is_ok() {
                    observation.finish(Outcome::Cancelled, Counts::default());
                }
                return Ok(ControlFlow::Break(()));
            }
        }

        for key in change.cleanup {
            tx.execute(
                "DELETE FROM chunks_fts WHERE rowid IN (
                     SELECT c.id FROM chunks c JOIN files f ON f.id = c.file_id
                     WHERE f.collection = 'code' AND f.root_id = ?1 AND f.path = ?2
                 )",
                params![key.root_id, key.path],
            )?;
            observe_count(
                &tx,
                "SELECT COUNT(*) FROM chunks WHERE embedding IS NOT NULL AND file_id IN (SELECT id FROM files WHERE collection = 'code' AND root_id = ?1 AND path = ?2)",
                params![key.root_id, key.path],
                &mut counts.sqlite_vectors_removed,
            );
            tx.execute(
                "DELETE FROM files WHERE collection = 'code' AND root_id = ?1 AND path = ?2",
                params![key.root_id, key.path],
            )?;
            tx.execute(
                "DELETE FROM overlay_chunks_fts WHERE rowid IN (
                     SELECT c.id FROM overlay_chunks c
                     JOIN overlay_files f ON f.id = c.file_id
                     WHERE f.collection = 'code' AND f.root_id = ?1 AND f.path = ?2
                 )",
                params![key.root_id, key.path],
            )?;
            observe_count(
                &tx,
                "SELECT COUNT(*) FROM overlay_chunks WHERE embedding IS NOT NULL AND file_id IN (SELECT id FROM overlay_files WHERE collection = 'code' AND root_id = ?1 AND path = ?2)",
                params![key.root_id, key.path],
                &mut counts.overlay_vectors_removed,
            );
            tx.execute(
                "DELETE FROM overlay_files WHERE collection = 'code' AND root_id = ?1 AND path = ?2",
                params![key.root_id, key.path],
            )?;
            for table in ["overlay_fingerprint_cache", "context_dirty", "path_spellings"] {
                let sql = format!("DELETE FROM {table} WHERE root_id = ?1 AND path = ?2");
                tx.execute(&sql, params![key.root_id, key.path])?;
            }
            if tick() {
                if tx.rollback().is_ok() {
                    observation.finish(Outcome::Cancelled, Counts::default());
                }
                return Ok(ControlFlow::Break(()));
            }
        }

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        for file in change.upserts {
            if file.chunks.is_empty() {
                continue;
            }
            tx.execute(
                "INSERT INTO files (root_id, path, hash, indexed_at, collection)
                 VALUES (?1, ?2, ?3, ?4, 'code')
                 ON CONFLICT(root_id, path) DO UPDATE SET hash = ?3, indexed_at = ?4,
                                                        collection = 'code'",
                params![file.key.root_id, file.key.path, file.hash, now],
            )?;
            let file_id: i64 = tx.query_row(
                "SELECT id FROM files WHERE root_id = ?1 AND path = ?2",
                params![file.key.root_id, file.key.path],
                |row| row.get(0),
            )?;
            tx.execute(
                "DELETE FROM chunks_fts WHERE rowid IN (SELECT id FROM chunks WHERE file_id = ?1)",
                params![file_id],
            )?;
            observe_count(
                &tx,
                "SELECT COUNT(*) FROM chunks WHERE embedding IS NOT NULL AND (file_id = ?1)",
                params![file_id],
                &mut counts.sqlite_vectors_removed,
            );
            tx.execute("DELETE FROM chunks WHERE file_id = ?1", params![file_id])?;

            let mut chunk_stmt = tx.prepare(
                "INSERT INTO chunks (file_id, kind, symbol_name, is_export, annotations,
                                     line_start, line_end, text, embedding, graph_context)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, ?9)",
            )?;
            let mut fts_stmt =
                tx.prepare("INSERT INTO chunks_fts(rowid, symbol_name, text) VALUES (?1, ?2, ?3)")?;
            for (index, chunk) in file.chunks.iter().enumerate() {
                let kind = match chunk.kind {
                    code_chunk::ChunkKind::ModuleHeader => "header",
                    code_chunk::ChunkKind::Procedure => "procedure",
                    code_chunk::ChunkKind::Function => "function",
                };
                let annotations =
                    (!chunk.annotations.is_empty()).then(|| chunk.annotations.join(","));
                let graph_context =
                    file.graph_contexts.get(index).and_then(|context| context.as_deref());
                chunk_stmt.execute(params![
                    file_id,
                    kind,
                    chunk.name,
                    chunk.is_export as i32,
                    annotations,
                    chunk.line_start,
                    chunk.line_end,
                    chunk.text,
                    graph_context,
                ])?;
                let chunk_id = tx.last_insert_rowid();
                fts_stmt.execute(params![chunk_id, chunk.name, chunk.text])?;
                if let Some(span) = file.source_spans.get(index).and_then(Option::as_ref) {
                    insert_source_span(&tx, "chunk_source_spans", chunk_id, span)?;
                }
                if tick() {
                    drop(fts_stmt);
                    drop(chunk_stmt);
                    if tx.rollback().is_ok() {
                        observation.finish(Outcome::Cancelled, Counts::default());
                    }
                    return Ok(ControlFlow::Break(()));
                }
            }
        }
        if checkpoint().is_break() {
            if tx.rollback().is_ok() {
                observation.finish(Outcome::Cancelled, Counts::default());
            }
            return Ok(ControlFlow::Break(()));
        }
        tx.commit()?;
        observation.finish(Outcome::Committed, counts);
        Ok(ControlFlow::Continue(()))
    }

    /// As [`Self::reindex_file`], but persists each chunk's graph context (parallel to
    /// `chunks`) so a later reconstruction re-embeds with the same enriched text.
    pub fn reindex_file_with_context(
        &mut self,
        root_id: &str,
        path: &str,
        hash: &[u8],
        chunks: &[Chunk],
        embeddings: Option<&[Vec<f32>]>,
        graph_contexts: Option<&[Option<String>]>,
    ) -> Result<i64, SearchError> {
        self.reindex_file_in_collection(
            root_id,
            path,
            hash,
            "code",
            chunks,
            embeddings,
            graph_contexts,
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "distinct inputs of one write; a struct would only rename them"
    )]
    pub fn reindex_file_in_collection(
        &mut self,
        root_id: &str,
        path: &str,
        hash: &[u8],
        collection: &str,
        chunks: &[Chunk],
        embeddings: Option<&[Vec<f32>]>,
        graph_contexts: Option<&[Option<String>]>,
    ) -> Result<i64, SearchError> {
        let mut checkpoint = || ControlFlow::Continue(());
        match self.reindex_file_in_collection_checkpointed(
            root_id,
            path,
            hash,
            collection,
            chunks,
            embeddings,
            graph_contexts,
            None,
            &mut checkpoint,
        )? {
            ControlFlow::Continue(file_id) => Ok(file_id),
            ControlFlow::Break(()) => unreachable!("the permit-all checkpoint cannot cancel"),
        }
    }

    #[allow(clippy::too_many_arguments, reason = "the collection write plus its checkpoint")]
    pub(super) fn reindex_file_in_collection_checkpointed(
        &mut self,
        root_id: &str,
        path: &str,
        hash: &[u8],
        collection: &str,
        chunks: &[Chunk],
        embeddings: Option<&[Vec<f32>]>,
        graph_contexts: Option<&[Option<String>]>,
        embedding_identity: Option<(&str, usize)>,
        checkpoint: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> Result<ControlFlow<(), i64>, SearchError> {
        self.reindex_file_in_collection_checkpointed_with_source_spans(
            root_id,
            path,
            hash,
            collection,
            chunks,
            embeddings,
            graph_contexts,
            embedding_identity,
            None,
            &[],
            checkpoint,
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the collection write plus its spans and checkpoint"
    )]
    pub(crate) fn reindex_file_in_collection_checkpointed_with_source_spans(
        &self,
        root_id: &str,
        path: &str,
        hash: &[u8],
        collection: &str,
        chunks: &[Chunk],
        embeddings: Option<&[Vec<f32>]>,
        graph_contexts: Option<&[Option<String>]>,
        embedding_identity: Option<(&str, usize)>,
        token_layout_claim: Option<&str>,
        source_spans: &[Option<SourceSpan>],
        checkpoint: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> Result<ControlFlow<(), i64>, SearchError> {
        self.reindex_file_in_collection_checkpointed_with_reuse(
            root_id,
            path,
            hash,
            collection,
            chunks,
            embeddings,
            graph_contexts,
            embedding_identity,
            token_layout_claim,
            source_spans,
            None,
            checkpoint,
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the collection write plus its spans, reuse and checkpoint"
    )]
    pub(crate) fn reindex_file_in_collection_checkpointed_with_reuse(
        &self,
        root_id: &str,
        path: &str,
        hash: &[u8],
        collection: &str,
        chunks: &[Chunk],
        embeddings: Option<&[Vec<f32>]>,
        graph_contexts: Option<&[Option<String>]>,
        embedding_identity: Option<(&str, usize)>,
        token_layout_claim: Option<&str>,
        source_spans: &[Option<SourceSpan>],
        reuse_candidates: Option<&[Option<ReusableEmbedding>]>,
        checkpoint: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> Result<ControlFlow<(), i64>, SearchError> {
        validate_source_spans_for_chunks(source_spans, chunks, token_layout_claim.is_some())?;
        if checkpoint().is_break() {
            return Ok(ControlFlow::Break(()));
        }
        let mut observation = Mutation::new(&self.path, Reason::HashChanged);
        observation.record.files = 1;
        observation.record.examples.push(format!(
            "{}:{}:{}",
            crate::lifecycle::bounded(collection, 48),
            crate::lifecycle::bounded(root_id, 64),
            crate::lifecycle::bounded(path, 128)
        ));
        let mut counts = Counts::default();
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        if embeddings.is_some() || reuse_candidates.is_some() {
            Self::guard_embedding_write(&tx, embedding_identity)?;
        }
        Self::check_token_layout_claim(&tx, token_layout_claim, source_spans)?;

        let reuse_profile_current = if reuse_candidates.is_some() {
            match embedding_identity {
                Some((model_id, dim)) => {
                    Self::reuse_profile_matches(&tx, model_id, dim, token_layout_claim)?
                }
                None => false,
            }
        } else {
            false
        };

        // Fused/pending replacements have no vectors at the call site. Re-read matching rows
        // while holding this transaction's writer lock, before deleting the old file rows.
        let transaction_reuse = if embeddings.is_none() && reuse_candidates.is_none() {
            match embedding_identity {
                Some((model_id, dim)) => {
                    let keys = chunks
                        .iter()
                        .enumerate()
                        .map(|(index, chunk)| {
                            crate::document::semantic_key_from_parts(
                                path,
                                chunk.kind.label(),
                                &chunk.name,
                                graph_contexts
                                    .and_then(|contexts| contexts.get(index))
                                    .and_then(Option::as_deref)
                                    .unwrap_or(""),
                                &chunk.text,
                            )
                        })
                        .collect::<Vec<_>>();
                    let plan = Self::plan_reusable_embeddings_for_keys(
                        &tx,
                        root_id,
                        path,
                        collection,
                        &keys,
                        model_id,
                        dim,
                        token_layout_claim,
                    )?;
                    let hydrated = Self::hydrate_reusable_embedding_plan_from_conn(
                        &tx,
                        root_id,
                        path,
                        collection,
                        &plan,
                        model_id,
                        dim,
                        token_layout_claim,
                    )?;
                    let mut reused: HashMap<String, Vec<f32>> = hydrated
                        .candidates
                        .into_iter()
                        .flatten()
                        .map(|candidate| (candidate.semantic_key, candidate.vector))
                        .collect();

                    // The workspace overlay cache already contains vectors paid for by a
                    // previous overlay refresh. Consult it only for semantic keys this file
                    // actually needs, and only while the current transaction proves the model,
                    // dimension, token layout, and embedding-text version still match.
                    let lookup_keys = keys
                        .iter()
                        .filter(|key| !reused.contains_key(*key))
                        .cloned()
                        .collect::<Vec<_>>();
                    reused.extend(Self::load_overlay_embedding_vectors_for_keys_from_conn(
                        &tx,
                        &lookup_keys,
                        model_id,
                        dim,
                        token_layout_claim,
                    )?);

                    // These counters describe unresolved needs after all safe sources were
                    // checked. In particular, a cache hit clears either kind of initial miss;
                    // it must not be reported as pending work merely because a NULL same-file
                    // row was present before this replacement.
                    counts.reuse_misses_payload = Some(0);
                    counts.reuse_misses_pending = Some(0);
                    for (slot, key) in keys.iter().enumerate() {
                        if reused.contains_key(key) {
                            continue;
                        }
                        if plan.pending_slots[slot] {
                            counts.reuse_misses_pending =
                                Some(counts.reuse_misses_pending.unwrap_or(0).saturating_add(1));
                        } else {
                            counts.reuse_misses_payload =
                                Some(counts.reuse_misses_payload.unwrap_or(0).saturating_add(1));
                        }
                    }
                    reused
                }
                None => HashMap::new(),
            }
        } else {
            HashMap::new()
        };

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        tx.execute(
            "INSERT INTO files (root_id, path, hash, indexed_at, collection)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(root_id, path) DO UPDATE SET hash = ?3, indexed_at = ?4, collection = ?5",
            params![root_id, path, hash, now, collection],
        )?;
        let file_id: i64 = tx.query_row(
            "SELECT id FROM files WHERE root_id = ?1 AND path = ?2",
            params![root_id, path],
            |row| row.get(0),
        )?;

        tx.execute(
            "DELETE FROM chunks_fts WHERE rowid IN (SELECT id FROM chunks WHERE file_id = ?1)",
            params![file_id],
        )?;

        observe_count(
            &tx,
            "SELECT COUNT(*) FROM chunks WHERE embedding IS NOT NULL AND (file_id = ?1)",
            params![file_id],
            &mut counts.sqlite_vectors_removed,
        );
        tx.execute("DELETE FROM chunks WHERE file_id = ?1", params![file_id])?;

        {
            let mut stmt = tx.prepare(
                "INSERT INTO chunks (file_id, kind, symbol_name, is_export, annotations,
                                     line_start, line_end, text, embedding, graph_context)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )?;
            let mut fts_stmt =
                tx.prepare("INSERT INTO chunks_fts(rowid, symbol_name, text) VALUES (?1, ?2, ?3)")?;

            for (i, chunk) in chunks.iter().enumerate() {
                let kind_str = match chunk.kind {
                    code_chunk::ChunkKind::ModuleHeader => "header",
                    code_chunk::ChunkKind::Procedure => "procedure",
                    code_chunk::ChunkKind::Function => "function",
                };
                let annotations = if chunk.annotations.is_empty() {
                    None
                } else {
                    Some(chunk.annotations.join(","))
                };
                let graph_context: Option<&str> =
                    graph_contexts.and_then(|gc| gc.get(i)).and_then(|g| g.as_deref());
                let semantic_key = crate::document::semantic_key_from_parts(
                    path,
                    kind_str,
                    &chunk.name,
                    graph_context.unwrap_or(""),
                    &chunk.text,
                );
                let candidate = reuse_profile_current
                    .then(|| reuse_candidates.and_then(|rows| rows.get(i)).and_then(Option::as_ref))
                    .flatten()
                    .filter(|candidate| candidate.semantic_key == semantic_key);
                let has_reuse_candidate =
                    reuse_candidates.and_then(|rows| rows.get(i)).is_some_and(Option::is_some);
                let transaction_vector = transaction_reuse.get(&semantic_key);
                let reused = candidate.map(|candidate| &candidate.vector).or(transaction_vector);
                let supplied = (!has_reuse_candidate)
                    .then(|| embeddings.and_then(|values| values.get(i)))
                    .flatten();
                let vector = reused.or(supplied);
                let embedding_blob: Option<Vec<u8>> =
                    vector.map(|values| values.iter().flat_map(|f| f.to_le_bytes()).collect());
                if reused.is_some() {
                    counts.sqlite_vectors_transferred =
                        counts.sqlite_vectors_transferred.saturating_add(1);
                } else if supplied.is_some() {
                    counts.embeddings_written = counts.embeddings_written.saturating_add(1);
                }

                stmt.execute(params![
                    file_id,
                    kind_str,
                    chunk.name,
                    chunk.is_export as i32,
                    annotations,
                    chunk.line_start,
                    chunk.line_end,
                    chunk.text,
                    embedding_blob,
                    graph_context,
                ])?;

                let chunk_id = tx.last_insert_rowid();
                if let Some(span) = source_spans.get(i).and_then(Option::as_ref) {
                    insert_source_span(&tx, "chunk_source_spans", chunk_id, span)?;
                }
                fts_stmt.execute(params![chunk_id, chunk.name, chunk.text])?;
                if (i + 1).is_multiple_of(crate::engine::WORKSPACE_APPLY_BATCH_ROWS)
                    && checkpoint().is_break()
                {
                    drop(fts_stmt);
                    drop(stmt);
                    if tx.rollback().is_ok() {
                        observation.finish(Outcome::Cancelled, Counts::default());
                    }
                    return Ok(ControlFlow::Break(()));
                }
            }
        }

        if checkpoint().is_break() {
            if tx.rollback().is_ok() {
                observation.finish(Outcome::Cancelled, Counts::default());
            }
            return Ok(ControlFlow::Break(()));
        }
        tx.commit()?;
        observation.finish(Outcome::Committed, counts);
        Ok(ControlFlow::Continue(file_id))
    }
}
