use super::*;

impl Store {
    pub fn upsert_overlay_file_with_chunks(
        &mut self,
        root_id: &str,
        path: &str,
        hash: &[u8],
        collection: &str,
        chunks: &[Chunk],
        embeddings: Option<&[Vec<f32>]>,
    ) -> Result<i64, SearchError> {
        self.upsert_overlay_file_with_chunks_and_source_spans(
            root_id,
            path,
            hash,
            collection,
            chunks,
            embeddings,
            None,
            None,
            &[],
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the overlay write mirrors the collection write's inputs"
    )]
    pub(crate) fn upsert_overlay_file_with_chunks_and_source_spans(
        &mut self,
        root_id: &str,
        path: &str,
        hash: &[u8],
        collection: &str,
        chunks: &[Chunk],
        embeddings: Option<&[Vec<f32>]>,
        _graph_contexts: Option<&[Option<String>]>,
        token_layout_claim: Option<&str>,
        source_spans: &[Option<SourceSpan>],
    ) -> Result<i64, SearchError> {
        validate_source_spans_for_chunks(source_spans, chunks, token_layout_claim.is_some())?;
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
        if embeddings.is_some() {
            Self::check_legacy_embedding_write(&tx)?;
        }
        Self::check_token_layout_claim(&tx, token_layout_claim, source_spans)?;

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        tx.execute(
            "INSERT INTO overlay_files (root_id, path, hash, indexed_at, collection)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(root_id, path) DO UPDATE SET hash = ?3, indexed_at = ?4, collection = ?5",
            params![root_id, path, hash, now, collection],
        )?;
        let file_id: i64 = tx.query_row(
            "SELECT id FROM overlay_files WHERE root_id = ?1 AND path = ?2",
            params![root_id, path],
            |row| row.get(0),
        )?;

        tx.execute(
            "DELETE FROM overlay_chunks_fts WHERE rowid IN (SELECT id FROM overlay_chunks WHERE file_id = ?1)",
            params![file_id],
        )?;
        observe_count(
            &tx,
            "SELECT COUNT(*) FROM overlay_chunks WHERE embedding IS NOT NULL AND (file_id = ?1)",
            params![file_id],
            &mut counts.overlay_vectors_removed,
        );
        tx.execute("DELETE FROM overlay_chunks WHERE file_id = ?1", params![file_id])?;

        {
            let mut stmt = tx.prepare(
                "INSERT INTO overlay_chunks (file_id, kind, symbol_name, is_export, annotations,
                     line_start, line_end, text, embedding)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?;
            let mut fts_stmt = tx.prepare(
                "INSERT INTO overlay_chunks_fts(rowid, symbol_name, text) VALUES (?1, ?2, ?3)",
            )?;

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
                let embedding_blob: Option<Vec<u8>> = embeddings
                    .and_then(|embs| embs.get(i))
                    .map(|e| e.iter().flat_map(|f| f.to_le_bytes()).collect());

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
                ])?;
                if let Some(span) = source_spans.get(i).and_then(Option::as_ref) {
                    insert_source_span(
                        &tx,
                        "overlay_chunk_source_spans",
                        tx.last_insert_rowid(),
                        span,
                    )?;
                }

                let chunk_id = tx.last_insert_rowid();
                fts_stmt.execute(params![chunk_id, chunk.name, chunk.text])?;
            }
        }

        counts.embeddings_written =
            embeddings.map_or(0, |values| values.len().min(chunks.len())) as u64;
        tx.commit()?;
        observation.finish(Outcome::Committed, counts);
        Ok(file_id)
    }

    pub fn remove_overlay_file(&self, root_id: &str, path: &str) -> Result<(), SearchError> {
        self.remove_overlay_file_with_token_layout(root_id, path, None)
    }

    pub(crate) fn remove_overlay_file_with_token_layout(
        &self,
        root_id: &str,
        path: &str,
        token_layout_claim: Option<&str>,
    ) -> Result<(), SearchError> {
        let mut observation = Mutation::new(&self.path, Reason::FileDeleted);
        observation.record.files = 1;
        observation.record.examples.push(format!(
            "{}:{}:{}",
            "",
            crate::lifecycle::bounded(root_id, 64),
            crate::lifecycle::bounded(path, 128)
        ));
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        Self::match_token_layout_claim(&tx, token_layout_claim)?;
        tx.execute(
            "DELETE FROM overlay_chunks_fts WHERE rowid IN (
                 SELECT c.id FROM overlay_chunks c
                 JOIN overlay_files f ON f.id = c.file_id
                 WHERE f.root_id = ?1 AND f.path = ?2
             )",
            params![root_id, path],
        )?;
        tx.execute(
            "DELETE FROM overlay_files WHERE root_id = ?1 AND path = ?2",
            params![root_id, path],
        )?;
        tx.commit()?;
        observation.finish(
            Outcome::Committed,
            Counts { overlay_vectors_removed: None, ..Counts::default() },
        );
        Ok(())
    }

    pub fn overlay_text_search(
        &self,
        query: &str,
        limit: usize,
        collection: Option<&str>,
    ) -> Result<Vec<TextSearchResult>, SearchError> {
        let Some(match_query) = crate::lexical::fts5_match_query(query) else {
            return Ok(Vec::new());
        };
        let results = if let Some(coll) = collection {
            let mut stmt = self.conn.prepare(
                "SELECT overlay_chunks_fts.rowid, overlay_chunks_fts.rank
                 FROM overlay_chunks_fts
                 JOIN overlay_chunks c ON c.id = overlay_chunks_fts.rowid
                 JOIN overlay_files f ON f.id = c.file_id
                 WHERE overlay_chunks_fts MATCH ?1 AND f.collection = ?2
                 ORDER BY overlay_chunks_fts.rank
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![match_query, coll, limit as i64], |row| {
                Ok(TextSearchResult { chunk_id: row.get(0)?, rank: row.get(1)? })
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT rowid, rank
                 FROM overlay_chunks_fts
                 WHERE overlay_chunks_fts MATCH ?1
                 ORDER BY rank
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![match_query, limit as i64], |row| {
                Ok(TextSearchResult { chunk_id: row.get(0)?, rank: row.get(1)? })
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        Ok(results)
    }

    pub fn overlay_chunks_by_ids(&self, chunk_ids: &[i64]) -> Result<Vec<ChunkInfo>, SearchError> {
        if chunk_ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = chunk_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let query = format!(
            "SELECT c.kind, c.symbol_name, c.line_start, c.line_end, c.text,
                    c.annotations, c.is_export, f.path, f.collection, f.root_id,
                    s.parent_symbol, s.byte_start, s.byte_end, s.parent_byte_start,
                    s.parent_byte_end, s.part_index, s.part_count
             FROM overlay_chunks c
             JOIN overlay_files f ON f.id = c.file_id
             LEFT JOIN overlay_chunk_source_spans s ON s.chunk_id = c.id
             WHERE c.id IN ({})",
            placeholders
        );
        let mut stmt = self.conn.prepare(&query)?;
        let params_vec: Vec<&dyn rusqlite::ToSql> =
            chunk_ids.iter().map(|id| id as &dyn rusqlite::ToSql).collect();
        let rows = stmt.query_map(rusqlite::params_from_iter(params_vec.iter()), |row| {
            Ok(ChunkInfo {
                root_id: row.get(9)?,
                file_path: row.get(7)?,
                collection: row.get(8)?,
                kind: row.get(0)?,
                symbol_name: row.get(1)?,
                line_start: row.get(2)?,
                line_end: row.get(3)?,
                text: row.get(4)?,
                annotations: row.get::<_, Option<String>>(5)?,
                is_export: row.get::<_, i32>(6)? != 0,
                source_span: source_span_from_row(row, 10)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn load_overlay_embeddings(&self, dim: usize) -> Result<Vec<(i64, Vec<f32>)>, SearchError> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, embedding FROM overlay_chunks WHERE embedding IS NOT NULL")?;
        let rows = stmt.query_map([], |row| {
            let id: i64 = row.get(0)?;
            let blob: Vec<u8> = row.get(1)?;
            Ok((id, blob))
        })?;
        let mut result = Vec::new();
        for row in rows {
            let (id, blob) = row?;
            if blob.len() == dim * 4 {
                let embedding: Vec<f32> =
                    blob.as_chunks::<4>().0.iter().copied().map(f32::from_le_bytes).collect();
                result.push((id, embedding));
            }
        }
        Ok(result)
    }

    pub fn overlay_file_count(&self, collection: &str) -> Result<usize, SearchError> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM overlay_files WHERE collection = ?1",
            params![collection],
            |row| row.get(0),
        )?;
        Ok(count as usize)
    }

    pub fn overlay_chunk_count(&self, collection: &str) -> Result<usize, SearchError> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM overlay_chunks c
             JOIN overlay_files f ON f.id = c.file_id
             WHERE f.collection = ?1",
            params![collection],
            |row| row.get(0),
        )?;
        Ok(count as usize)
    }

    pub fn load_overlay_fingerprint_cache(
        &self,
        manifest_snapshot_id: &str,
    ) -> Result<Option<HashMap<FileKey, PersistedFingerprint>>, SearchError> {
        let mut stmt = self.conn.prepare(
            "SELECT root_id, path, file_size, file_mtime_secs, file_mtime_nanos,
                    content_fingerprint, canonical
             FROM overlay_fingerprint_cache
             WHERE manifest_snapshot_id = ?1",
        )?;
        let rows = stmt.query_map(params![manifest_snapshot_id], |row| {
            Ok((
                file_key_row(row)?,
                PersistedFingerprint {
                    file_size: row.get::<_, i64>(2)? as u64,
                    file_mtime_secs: row.get::<_, i64>(3)?,
                    file_mtime_nanos: row.get::<_, u32>(4)?,
                    content_fingerprint: row.get::<_, String>(5)?,
                    canonical: row.get::<_, String>(6)?,
                },
            ))
        })?;
        let mut map = HashMap::new();
        for row in rows {
            let (key, entry) = row?;
            map.insert(key, entry);
        }
        if map.is_empty() {
            let any_rows: bool = self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM overlay_fingerprint_cache LIMIT 1)",
                [],
                |row| row.get(0),
            )?;
            if any_rows {
                self.clear_overlay_fingerprint_cache()?;
            }
            return Ok(None);
        }
        Ok(Some(map))
    }

    pub fn save_overlay_fingerprint_cache(
        &self,
        manifest_snapshot_id: &str,
        entries: &HashMap<FileKey, PersistedFingerprint>,
    ) -> Result<(), SearchError> {
        // One transaction end to end: a failed INSERT rolls the DELETE back too, so `Err`
        // means "the table is exactly as it was" — a committed half-replacement would leave
        // survivors telling a story no pass ever proved.
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("DELETE FROM overlay_fingerprint_cache", [])?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO overlay_fingerprint_cache
                 (root_id, path, file_size, file_mtime_secs, file_mtime_nanos, content_fingerprint,
                  manifest_snapshot_id, canonical)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            for (key, entry) in entries {
                stmt.execute(params![
                    key.root_id,
                    key.path,
                    entry.file_size as i64,
                    entry.file_mtime_secs,
                    entry.file_mtime_nanos,
                    entry.content_fingerprint,
                    manifest_snapshot_id,
                    entry.canonical,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Persist the two shared Phase-C caches in one cancellable transaction. A break drops the
    /// transaction, allowing the caller to retain and retry the same in-memory publication.
    pub(crate) fn apply_overlay_publication_with_token_layout(
        &self,
        fingerprints: Option<(&str, &HashMap<FileKey, PersistedFingerprint>)>,
        embeddings: Option<OverlayEmbeddingPublication<'_>>,
        token_layout_claim: Option<&str>,
        checkpoint: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, SearchError> {
        if checkpoint().is_break() {
            return Ok(ControlFlow::Break(()));
        }
        let observation = Mutation::new(&self.path, Reason::Embedding);
        let mut counts = Counts::default();
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        Self::match_token_layout_claim(&tx, token_layout_claim)?;
        if let Some((model_id, dimension, entries)) = embeddings {
            if !entries.is_empty() {
                Self::claim_embedding_profile(&tx, model_id, dimension)?;
            }
        }
        let mut rows = 0usize;
        let mut tick = || {
            rows += 1;
            rows.is_multiple_of(crate::engine::WORKSPACE_APPLY_BATCH_ROWS)
                && checkpoint().is_break()
        };
        if let Some((snapshot_id, entries)) = fingerprints {
            tx.execute("DELETE FROM overlay_fingerprint_cache", [])?;
            let mut stmt = tx.prepare(
                "INSERT INTO overlay_fingerprint_cache
                 (root_id, path, file_size, file_mtime_secs, file_mtime_nanos, content_fingerprint,
                  manifest_snapshot_id, canonical)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            for (key, entry) in entries {
                stmt.execute(params![
                    key.root_id,
                    key.path,
                    entry.file_size as i64,
                    entry.file_mtime_secs,
                    entry.file_mtime_nanos,
                    entry.content_fingerprint,
                    snapshot_id,
                    entry.canonical,
                ])?;
                if tick() {
                    drop(stmt);
                    if tx.rollback().is_ok() {
                        observation.finish(Outcome::Cancelled, Counts::default());
                    }
                    return Ok(ControlFlow::Break(()));
                }
            }
        }
        if let Some((model_id, dimension, entries)) = embeddings {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO overlay_embedding_cache
                 (embedding_key, model_id, dimension, embedding)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            for (embedding_key, embedding) in entries {
                let blob: Vec<u8> =
                    embedding.iter().flat_map(|value| value.to_le_bytes()).collect();
                counts.embeddings_written +=
                    stmt.execute(params![embedding_key, model_id, dimension as i64, blob])? as u64;
                if tick() {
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
        Ok(ControlFlow::Continue(()))
    }

    /// The persisted fingerprint rows of one manifest snapshot, read WITHOUT side effects.
    ///
    /// [`Self::load_overlay_fingerprint_cache`] clears the whole table when the rows belong to
    /// another snapshot; that is right for a refresh that owns the store, but this loader is used
    /// by an off-lock planning phase that may belong to a daemon about to lose the cache. Foreign
    /// rows simply read as "nothing persisted"; the fenced apply replaces them.
    pub fn load_overlay_fingerprint_cache_read_only(
        &self,
        manifest_snapshot_id: &str,
    ) -> Result<HashMap<FileKey, PersistedFingerprint>, SearchError> {
        let mut stmt = self.conn.prepare(
            "SELECT root_id, path, file_size, file_mtime_secs, file_mtime_nanos,
                    content_fingerprint, canonical
             FROM overlay_fingerprint_cache
             WHERE manifest_snapshot_id = ?1",
        )?;
        let rows = stmt.query_map(params![manifest_snapshot_id], |row| {
            Ok((
                file_key_row(row)?,
                PersistedFingerprint {
                    file_size: row.get::<_, i64>(2)? as u64,
                    file_mtime_secs: row.get::<_, i64>(3)?,
                    file_mtime_nanos: row.get::<_, u32>(4)?,
                    content_fingerprint: row.get::<_, String>(5)?,
                    canonical: row.get::<_, String>(6)?,
                },
            ))
        })?;
        let mut map = HashMap::new();
        for row in rows {
            let (key, entry) = row?;
            map.insert(key, entry);
        }
        Ok(map)
    }

    /// Persist the fingerprint half of a lexical-only Phase A in one cancellable transaction.
    ///
    /// It deliberately does NOT touch the semantic claim or write vectors: the lexical
    /// publication must work over a store that carries somebody else's token layout, and a
    /// fingerprint row says nothing about the embedding profile. The combined transaction's
    /// mandatory token-layout match stays where it belongs — on semantic writes.
    pub(crate) fn apply_overlay_fingerprint_publication_checkpointed(
        &self,
        manifest_snapshot_id: &str,
        entries: &HashMap<FileKey, PersistedFingerprint>,
        checkpoint: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, SearchError> {
        if checkpoint().is_break() {
            return Ok(ControlFlow::Break(()));
        }
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("DELETE FROM overlay_fingerprint_cache", [])?;
        // The checkpoint is an ownership round-trip (flock + lease read + stamp), so it is taken
        // every `WORKSPACE_APPLY_BATCH_ROWS` rows like every other store transaction — never once
        // per row, which on a real workspace would turn one publication into tens of thousands of
        // lease operations under the overlay cache lock.
        let mut rows = 0usize;
        let mut tick = || {
            rows += 1;
            rows.is_multiple_of(crate::engine::WORKSPACE_APPLY_BATCH_ROWS)
                && checkpoint().is_break()
        };
        {
            let mut stmt = tx.prepare(
                "INSERT INTO overlay_fingerprint_cache
                 (root_id, path, file_size, file_mtime_secs, file_mtime_nanos, content_fingerprint,
                  manifest_snapshot_id, canonical)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            for (key, entry) in entries {
                stmt.execute(params![
                    key.root_id,
                    key.path,
                    entry.file_size as i64,
                    entry.file_mtime_secs,
                    entry.file_mtime_nanos,
                    entry.content_fingerprint,
                    manifest_snapshot_id,
                    entry.canonical,
                ])?;
                if tick() {
                    drop(stmt);
                    tx.rollback()?;
                    return Ok(ControlFlow::Break(()));
                }
            }
        }
        if checkpoint().is_break() {
            tx.rollback()?;
            return Ok(ControlFlow::Break(()));
        }
        tx.commit()?;
        Ok(ControlFlow::Continue(()))
    }

    /// Every key the fingerprint cache holds, whatever snapshot it was written for.
    ///
    /// Deliberately not [`Self::load_overlay_fingerprint_cache`]: that one takes a snapshot id
    /// and CLEARS the whole table when the rows belong to another one, which is right for a
    /// refresh reading its own snapshot but destructive for a caller that only wants to know
    /// which keys still have a row. It also needs no manifest header, so a reconcile of a
    /// local index does not depend on a carrier that mode does not serve.
    pub fn overlay_fingerprint_keys(&self) -> Result<HashSet<FileKey>, SearchError> {
        let mut stmt = self.conn.prepare("SELECT root_id, path FROM overlay_fingerprint_cache")?;
        let rows = stmt.query_map([], file_key_row)?.collect::<Result<HashSet<FileKey>, _>>()?;
        Ok(rows)
    }

    pub fn clear_overlay_fingerprint_cache(&self) -> Result<(), SearchError> {
        let mut checkpoint = || ControlFlow::Continue(());
        match self.clear_overlay_fingerprint_cache_checkpointed(&mut checkpoint)? {
            ControlFlow::Continue(()) => Ok(()),
            ControlFlow::Break(()) => unreachable!("permit-all checkpoint cannot cancel"),
        }
    }

    pub fn clear_overlay_fingerprint_cache_checkpointed(
        &self,
        checkpoint: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, SearchError> {
        if checkpoint().is_break() {
            return Ok(ControlFlow::Break(()));
        }
        let tx = self.conn.unchecked_transaction()?;
        loop {
            let deleted = tx.execute(
                "DELETE FROM overlay_fingerprint_cache WHERE rowid IN (
                     SELECT rowid FROM overlay_fingerprint_cache LIMIT ?1
                 )",
                params![crate::engine::WORKSPACE_APPLY_BATCH_ROWS as i64],
            )?;
            if deleted == crate::engine::WORKSPACE_APPLY_BATCH_ROWS && checkpoint().is_break() {
                return Ok(ControlFlow::Break(()));
            }
            if deleted < crate::engine::WORKSPACE_APPLY_BATCH_ROWS {
                break;
            }
        }
        if checkpoint().is_break() {
            return Ok(ControlFlow::Break(()));
        }
        tx.commit()?;
        Ok(ControlFlow::Continue(()))
    }

    /// Drop exactly these keys' fingerprint rows, leaving every other row alone. A row asserts
    /// "this file was verified against the manifest", so the caller that failed to stat or read a
    /// file must retract the claim for THAT file without wiping the verified neighbours — a
    /// table-wide delete here would cost a full re-read of the workspace on the next plan.
    pub fn delete_overlay_fingerprint_entries(&self, keys: &[FileKey]) -> Result<(), SearchError> {
        let mut stmt = self
            .conn
            .prepare("DELETE FROM overlay_fingerprint_cache WHERE root_id = ?1 AND path = ?2")?;
        for key in keys {
            stmt.execute(params![key.root_id, key.path])?;
        }
        Ok(())
    }

    pub fn load_overlay_embedding_cache(
        &self,
        model_id: &str,
        dimension: usize,
    ) -> Result<HashMap<String, Vec<f32>>, SearchError> {
        Self::check_embedding_profile(&self.conn, model_id, dimension, false)?;
        let dimension = dimension as i64;
        let mut stmt = self.conn.prepare(
            "SELECT embedding_key, embedding
             FROM overlay_embedding_cache
             WHERE model_id = ?1 AND dimension = ?2",
        )?;
        let rows = stmt.query_map(params![model_id, dimension], |row| {
            let hash: String = row.get(0)?;
            let blob: Vec<u8> = row.get(1)?;
            Ok((hash, blob))
        })?;
        let mut map = HashMap::new();
        for row in rows {
            let (hash, blob) = row?;
            if blob.len() % 4 == 0 {
                let embedding: Vec<f32> =
                    blob.as_chunks::<4>().0.iter().copied().map(f32::from_le_bytes).collect();
                map.insert(hash, embedding);
            }
        }
        Ok(map)
    }

    pub fn save_overlay_embedding_cache(
        &self,
        model_id: &str,
        dimension: usize,
        entries: &HashMap<String, Vec<f32>>,
    ) -> Result<(), SearchError> {
        let batch = crate::lifecycle::Batch::new(&self.path, Reason::Embedding);
        let result = batch.context().in_scope(|| {
            let dimension = dimension as i64;
            let tx =
                rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            if !entries.is_empty() {
                Self::claim_embedding_profile(&tx, model_id, dimension as usize)?;
            }
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO overlay_embedding_cache
             (embedding_key, model_id, dimension, embedding)
             VALUES (?1, ?2, ?3, ?4)",
            )?;
            for (embedding_key, embedding) in entries {
                let blob: Vec<u8> = embedding.iter().flat_map(|v| v.to_le_bytes()).collect();
                let observation = Mutation::new(&self.path, Reason::Embedding);
                let written = stmt.execute(params![embedding_key, model_id, dimension, blob])?;
                observation.finish(
                    Outcome::Committed,
                    Counts { embeddings_written: written as u64, ..Counts::default() },
                );
            }
            drop(stmt);
            tx.commit()?;
            Ok(())
        });
        batch.finish(if result.is_ok() { Outcome::Completed } else { Outcome::Failed });
        result
    }

    pub fn clear_overlay_embedding_cache(&self) -> Result<(), SearchError> {
        let observation = Mutation::new(&self.path, Reason::ExplicitRebuild);
        let removed = self.conn.execute("DELETE FROM overlay_embedding_cache", [])?;
        observation.finish(
            Outcome::Committed,
            Counts { overlay_cache_entries_removed: Some(removed as u64), ..Counts::default() },
        );
        Ok(())
    }

    pub fn clear_overlay_state(&self, collection: &str) -> Result<(), SearchError> {
        self.conn.execute(
            "DELETE FROM overlay_chunks_fts WHERE rowid IN (
                 SELECT c.id FROM overlay_chunks c
                 JOIN overlay_files f ON f.id = c.file_id
                 WHERE f.collection = ?1
             )",
            params![collection],
        )?;
        let observation = Mutation::new(&self.path, Reason::ExplicitRebuild);
        self.conn.execute(
            "DELETE FROM overlay_chunks WHERE file_id IN (
                 SELECT id FROM overlay_files WHERE collection = ?1
             )",
            params![collection],
        )?;
        observation.finish(
            Outcome::Committed,
            Counts { overlay_vectors_removed: None, ..Counts::default() },
        );
        self.conn
            .execute("DELETE FROM overlay_files WHERE collection = ?1", params![collection])?;
        self.conn
            .execute("DELETE FROM path_spellings WHERE collection = ?1", params![collection])?;
        Ok(())
    }

    /// Atomically clear the local collection and its overlay carriers during workspace bootstrap.
    pub fn clear_workspace_overlay_checkpointed(
        &self,
        collection: &str,
        checkpoint: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, SearchError> {
        if checkpoint().is_break() {
            return Ok(ControlFlow::Break(()));
        }
        let observation = Mutation::new(&self.path, Reason::ModeTransition);
        let mut counts = Counts::default();
        let tx = self.conn.unchecked_transaction()?;
        let file_ids = {
            let mut stmt = tx.prepare("SELECT id FROM files WHERE collection = ?1 ORDER BY id")?;
            let ids = stmt
                .query_map(params![collection], |row| row.get::<_, i64>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            ids
        };
        let overlay_ids = {
            let mut stmt =
                tx.prepare("SELECT id FROM overlay_files WHERE collection = ?1 ORDER BY id")?;
            let ids = stmt
                .query_map(params![collection], |row| row.get::<_, i64>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            ids
        };
        let mut rows = 0usize;
        for file_id in file_ids {
            tx.execute(
                "DELETE FROM chunks_fts WHERE rowid IN (SELECT id FROM chunks WHERE file_id = ?1)",
                params![file_id],
            )?;
            observe_count(
                &tx,
                "SELECT COUNT(*) FROM chunks WHERE embedding IS NOT NULL AND file_id IN (SELECT id FROM files WHERE id = ?1)",
                params![file_id],
                &mut counts.sqlite_vectors_removed,
            );
            tx.execute("DELETE FROM files WHERE id = ?1", params![file_id])?;
            rows += 1;
            if rows.is_multiple_of(crate::engine::WORKSPACE_APPLY_BATCH_ROWS)
                && checkpoint().is_break()
            {
                if tx.rollback().is_ok() {
                    observation.finish(Outcome::Cancelled, Counts::default());
                }
                return Ok(ControlFlow::Break(()));
            }
        }
        for file_id in overlay_ids {
            tx.execute(
                "DELETE FROM overlay_chunks_fts
                 WHERE rowid IN (SELECT id FROM overlay_chunks WHERE file_id = ?1)",
                params![file_id],
            )?;
            observe_count(
                &tx,
                "SELECT COUNT(*) FROM overlay_chunks WHERE embedding IS NOT NULL AND file_id IN (SELECT id FROM overlay_files WHERE id = ?1)",
                params![file_id],
                &mut counts.overlay_vectors_removed,
            );
            tx.execute("DELETE FROM overlay_files WHERE id = ?1", params![file_id])?;
            rows += 1;
            if rows.is_multiple_of(crate::engine::WORKSPACE_APPLY_BATCH_ROWS)
                && checkpoint().is_break()
            {
                if tx.rollback().is_ok() {
                    observation.finish(Outcome::Cancelled, Counts::default());
                }
                return Ok(ControlFlow::Break(()));
            }
        }
        tx.execute("DELETE FROM path_spellings WHERE collection = ?1", params![collection])?;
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
}
