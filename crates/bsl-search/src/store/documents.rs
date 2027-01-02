use super::*;

impl Store {
    pub fn reindex_documents(
        &mut self,
        collection: &str,
        virtual_path: &str,
        hash: &[u8],
        documents: &[Document],
        embeddings: Option<&[Vec<f32>]>,
    ) -> Result<i64, SearchError> {
        self.reindex_documents_with_identity(
            collection,
            virtual_path,
            hash,
            documents,
            embeddings,
            None,
            None,
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "legacy document write carries content, embeddings, identity and token layout"
    )]
    pub(crate) fn reindex_documents_with_identity(
        &mut self,
        collection: &str,
        virtual_path: &str,
        hash: &[u8],
        documents: &[Document],
        embeddings: Option<&[Vec<f32>]>,
        embedding_identity: Option<(&str, usize)>,
        token_layout_claim: Option<&str>,
    ) -> Result<i64, SearchError> {
        let mut observation = Mutation::new(&self.path, Reason::HashChanged);
        observation.record.files = 1;
        observation.record.examples.push(format!(
            "{}:{}:{}",
            crate::lifecycle::bounded(collection, 48),
            crate::lifecycle::bounded(CONFIGURATION_ROOT_ID, 64),
            crate::lifecycle::bounded(virtual_path, 128)
        ));
        let mut counts = Counts::default();
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        if embeddings.is_some() {
            Self::guard_embedding_write(&tx, embedding_identity)?;
        }
        if collection == "code" && token_layout_claim.is_some() {
            return Err(token_layout_error());
        }
        Self::check_token_layout_claim(&tx, token_layout_claim, &[])?;

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        tx.execute(
            "INSERT INTO files (root_id, path, hash, indexed_at, collection)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(root_id, path) DO UPDATE SET hash = ?3, indexed_at = ?4, collection = ?5",
            params![CONFIGURATION_ROOT_ID, virtual_path, hash, now, collection],
        )?;
        let file_id: i64 = tx.query_row(
            "SELECT id FROM files WHERE root_id = ?1 AND path = ?2",
            params![CONFIGURATION_ROOT_ID, virtual_path],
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
                                     line_start, line_end, text, embedding)
                 VALUES (?1, ?2, ?3, 0, NULL, 0, 0, ?4, ?5)",
            )?;
            let mut fts_stmt =
                tx.prepare("INSERT INTO chunks_fts(rowid, symbol_name, text) VALUES (?1, ?2, ?3)")?;

            for (i, doc) in documents.iter().enumerate() {
                let embedding_blob: Option<Vec<u8>> = embeddings
                    .and_then(|embs| embs.get(i))
                    .map(|e| e.iter().flat_map(|f| f.to_le_bytes()).collect());

                stmt.execute(params![file_id, doc.kind, doc.title, doc.body, embedding_blob])?;

                let chunk_id = tx.last_insert_rowid();
                fts_stmt.execute(params![chunk_id, doc.title, doc.body])?;
            }
        }

        counts.embeddings_written =
            embeddings.map_or(0, |values| values.len().min(documents.len())) as u64;
        tx.commit()?;
        observation.finish(Outcome::Committed, counts);
        Ok(file_id)
    }

    #[cfg(test)]
    pub(crate) fn replace_reference_collection_if_stale(
        &mut self,
        collection: &str,
        virtual_path: &str,
        fingerprint: &str,
        documents: &[Document],
        embeddings: Option<&[Vec<f32>]>,
    ) -> Result<CollectionReplaceOutcome, SearchError> {
        self.replace_reference_collection_with_identity(
            collection,
            virtual_path,
            fingerprint,
            documents,
            embeddings,
            None,
            None,
            None,
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "reference write carries content, embeddings, identity and token layout"
    )]
    pub(crate) fn replace_reference_collection_with_identity(
        &mut self,
        collection: &str,
        virtual_path: &str,
        fingerprint: &str,
        documents: &[Document],
        embeddings: Option<&[Vec<f32>]>,
        embedding_identity: Option<(&str, usize)>,
        token_layout_claim: Option<&str>,
        preserve_semantic_stamp: Option<&str>,
    ) -> Result<CollectionReplaceOutcome, SearchError> {
        let key = format!("reference_collection_fingerprint:{collection}");
        let mut observation = Mutation::new(&self.path, Reason::HashChanged);
        observation.record.files = 1;
        observation.record.examples.push(format!(
            "{}:{}:{}",
            crate::lifecycle::bounded(collection, 48),
            crate::lifecycle::bounded(CONFIGURATION_ROOT_ID, 64),
            crate::lifecycle::bounded(virtual_path, 128)
        ));
        let mut counts = Counts::default();
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        if embeddings.is_some() {
            Self::guard_embedding_write(&tx, embedding_identity)?;
        }
        if collection == "code" && token_layout_claim.is_some() {
            return Err(token_layout_error());
        }
        Self::check_token_layout_claim(&tx, token_layout_claim, &[])?;
        let committed = tx
            .query_row("SELECT value FROM meta WHERE key = ?1", [&key], |row| {
                row.get::<_, String>(0)
            })
            .optional()?;
        if embeddings.is_none() {
            if let (Some(expected), Some(existing)) =
                (preserve_semantic_stamp, committed.as_deref())
            {
                if existing == expected && existing != fingerprint {
                    tx.commit()?;
                    observation.finish(Outcome::NoOp, counts);
                    return Ok(CollectionReplaceOutcome {
                        committed_fingerprint: existing.to_owned(),
                        written: false,
                    });
                }
            }
        }
        if committed.as_deref() == Some(fingerprint) {
            tx.commit()?;
            observation.finish(Outcome::NoOp, counts);
            return Ok(CollectionReplaceOutcome {
                committed_fingerprint: fingerprint.to_owned(),
                written: false,
            });
        }

        tx.execute(
            "DELETE FROM chunks_fts WHERE rowid IN (
                 SELECT c.id FROM chunks c JOIN files f ON f.id = c.file_id
                 WHERE f.collection = ?1
             )",
            [collection],
        )?;
        observe_count(
            &tx,
            "SELECT COUNT(*) FROM chunks WHERE embedding IS NOT NULL AND file_id IN (SELECT id FROM files WHERE collection = ?1)",
            [collection],
            &mut counts.sqlite_vectors_removed,
        );
        tx.execute("DELETE FROM files WHERE collection = ?1", [collection])?;

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        tx.execute(
            "INSERT INTO files (root_id, path, hash, indexed_at, collection)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![CONFIGURATION_ROOT_ID, virtual_path, fingerprint.as_bytes(), now, collection],
        )?;
        let file_id = tx.last_insert_rowid();
        {
            let mut chunks = tx.prepare(
                "INSERT INTO chunks (file_id, kind, symbol_name, is_export, annotations,
                                     line_start, line_end, text, embedding)
                 VALUES (?1, ?2, ?3, 0, NULL, 0, 0, ?4, ?5)",
            )?;
            let mut fts =
                tx.prepare("INSERT INTO chunks_fts(rowid, symbol_name, text) VALUES (?1, ?2, ?3)")?;
            for (index, document) in documents.iter().enumerate() {
                let embedding: Option<Vec<u8>> = embeddings
                    .and_then(|items| items.get(index))
                    .map(|values| values.iter().flat_map(|value| value.to_le_bytes()).collect());
                chunks.execute(params![
                    file_id,
                    document.kind,
                    document.title,
                    document.body,
                    embedding,
                ])?;
                fts.execute(params![tx.last_insert_rowid(), document.title, document.body])?;
            }
        }
        tx.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, fingerprint],
        )?;
        counts.embeddings_written =
            embeddings.map_or(0, |values| values.len().min(documents.len())) as u64;
        tx.commit()?;
        observation.finish(Outcome::Committed, counts);
        Ok(CollectionReplaceOutcome {
            committed_fingerprint: fingerprint.to_owned(),
            written: true,
        })
    }

    pub(crate) fn clear_reference_collection_fingerprint(
        &self,
        collection: &str,
    ) -> Result<(), SearchError> {
        let key = format!("reference_collection_fingerprint:{collection}");
        self.conn.execute("DELETE FROM meta WHERE key = ?1", [key])?;
        Ok(())
    }

    pub(crate) fn reference_collection_fingerprint(
        &self,
        collection: &str,
    ) -> Result<Option<String>, SearchError> {
        let key = format!("reference_collection_fingerprint:{collection}");
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| row.get(0))
            .optional()?)
    }

    pub fn reindex_indexed_documents_in_collection(
        &mut self,
        root_id: &str,
        path: &str,
        hash: &[u8],
        collection: &str,
        documents: &[crate::IndexedDocument],
        embeddings: Option<&[Vec<f32>]>,
    ) -> Result<i64, SearchError> {
        let mut observation = Mutation::new(&self.path, Reason::HashChanged);
        observation.record.files = 1;
        observation.record.examples.push(format!(
            "{}:{}:{}",
            crate::lifecycle::bounded(collection, 48),
            crate::lifecycle::bounded(root_id, 64),
            crate::lifecycle::bounded(path, 128)
        ));
        let mut counts = Counts::default();
        let tx = self.conn.transaction()?;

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
                                     line_start, line_end, text, embedding)
                 VALUES (?1, ?2, ?3, 0, NULL, ?4, ?5, ?6, ?7)",
            )?;
            let mut fts_stmt =
                tx.prepare("INSERT INTO chunks_fts(rowid, symbol_name, text) VALUES (?1, ?2, ?3)")?;

            for (idx, document) in documents.iter().enumerate() {
                let embedding_blob: Option<Vec<u8>> = embeddings
                    .and_then(|embs| embs.get(idx))
                    .map(|embedding| embedding.iter().flat_map(|f| f.to_le_bytes()).collect());

                stmt.execute(params![
                    file_id,
                    document.kind,
                    document.symbol_name,
                    document.line_start,
                    document.line_end,
                    document.text,
                    embedding_blob,
                ])?;

                let chunk_id = tx.last_insert_rowid();
                fts_stmt.execute(params![chunk_id, document.symbol_name, document.text])?;
            }
        }

        counts.embeddings_written =
            embeddings.map_or(0, |values| values.len().min(documents.len())) as u64;
        tx.commit()?;
        observation.finish(Outcome::Committed, counts);
        Ok(file_id)
    }

    pub fn chunk_by_id(&self, chunk_id: i64) -> Result<Option<ChunkInfo>, SearchError> {
        let info = self
            .conn
            .query_row(
                "SELECT c.kind, c.symbol_name, c.line_start, c.line_end, c.text,
                        c.annotations, c.is_export, f.path, f.collection, f.root_id,
                        s.parent_symbol, s.byte_start, s.byte_end, s.parent_byte_start,
                        s.parent_byte_end, s.part_index, s.part_count
                 FROM chunks c
                 JOIN files f ON f.id = c.file_id
                 LEFT JOIN chunk_source_spans s ON s.chunk_id = c.id
                 WHERE c.id = ?1",
                params![chunk_id],
                |row| {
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
                },
            )
            .optional()?;
        Ok(info)
    }

    /// Fetch metadata for many chunks in one round-trip, keyed by id.
    ///
    /// The per-result `chunk_by_id` loop after a vector/FTS search issues one SELECT per hit; on a
    /// wide fetch window that N+1 dominates the query latency. Batching collapses it to a single
    /// `IN (...)` query. SQLite caps bound parameters (`SQLITE_MAX_VARIABLE_NUMBER`, 999 on older
    /// builds), so the id list is chunked under that cap and the partial maps merged.
    pub fn chunks_by_ids(
        &self,
        ids: &[i64],
    ) -> Result<std::collections::HashMap<i64, ChunkInfo>, SearchError> {
        const MAX_VARS: usize = 900;
        let mut out = std::collections::HashMap::with_capacity(ids.len());
        if ids.is_empty() {
            return Ok(out);
        }
        for batch in ids.chunks(MAX_VARS) {
            let placeholders = std::iter::repeat_n("?", batch.len()).collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT c.id, c.kind, c.symbol_name, c.line_start, c.line_end, c.text,
                        c.annotations, c.is_export, f.path, f.collection, f.root_id,
                        s.parent_symbol, s.byte_start, s.byte_end, s.parent_byte_start,
                        s.parent_byte_end, s.part_index, s.part_count
                 FROM chunks c
                 JOIN files f ON f.id = c.file_id
                 LEFT JOIN chunk_source_spans s ON s.chunk_id = c.id
                 WHERE c.id IN ({placeholders})"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(batch.iter()), |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    ChunkInfo {
                        root_id: row.get(10)?,
                        file_path: row.get(8)?,
                        collection: row.get(9)?,
                        kind: row.get(1)?,
                        symbol_name: row.get(2)?,
                        line_start: row.get(3)?,
                        line_end: row.get(4)?,
                        text: row.get(5)?,
                        annotations: row.get::<_, Option<String>>(6)?,
                        is_export: row.get::<_, i32>(7)? != 0,
                        source_span: source_span_from_row(row, 11)?,
                    },
                ))
            })?;
            for row in rows {
                let (id, info) = row?;
                out.insert(id, info);
            }
        }
        Ok(out)
    }

    pub fn all_files(&self) -> Result<Vec<(FileKey, Vec<u8>)>, SearchError> {
        let mut stmt = self.conn.prepare("SELECT root_id, path, hash FROM files")?;
        let rows = stmt.query_map([], |row| Ok((file_key_row(row)?, row.get::<_, Vec<u8>>(2)?)))?;

        let mut result = Vec::new();
        for row in rows {
            result.push(row?);
        }
        Ok(result)
    }

    pub fn all_files_in_collection(
        &self,
        collection: &str,
    ) -> Result<Vec<(FileKey, Vec<u8>)>, SearchError> {
        crate::point_refresh::forbidden_under_a_bounded_publication("loading every stored file");
        let mut stmt =
            self.conn.prepare("SELECT root_id, path, hash FROM files WHERE collection = ?1")?;
        let rows = stmt.query_map(params![collection], |row| {
            Ok((file_key_row(row)?, row.get::<_, Vec<u8>>(2)?))
        })?;

        let mut result = Vec::new();
        for row in rows {
            result.push(row?);
        }
        Ok(result)
    }

    pub fn clear_collection(&self, collection: &str) -> Result<(), SearchError> {
        let observation = Mutation::new(&self.path, Reason::ExplicitRebuild);
        self.conn.execute(
            "DELETE FROM chunks_fts WHERE rowid IN (
                 SELECT c.id FROM chunks c
                 JOIN files f ON f.id = c.file_id
                 WHERE f.collection = ?1
             )",
            params![collection],
        )?;
        self.conn.execute("DELETE FROM files WHERE collection = ?1", params![collection])?;
        self.conn
            .execute("DELETE FROM path_spellings WHERE collection = ?1", params![collection])?;
        observation.finish(
            Outcome::Committed,
            Counts { sqlite_vectors_removed: None, ..Counts::default() },
        );
        Ok(())
    }

    pub fn chunk_count(&self) -> Result<usize, SearchError> {
        let count: i64 =
            self.conn.query_row("SELECT COUNT(*) FROM chunks", [], |row| row.get(0))?;
        Ok(count as usize)
    }

    pub fn load_indexed_documents(
        &self,
        collection: Option<&str>,
    ) -> Result<Vec<crate::IndexedDocument>, SearchError> {
        self.load_indexed_documents_with_token_layout_claim(collection, None)
    }

    /// Documents per file of `collection`, counted where
    /// [`Self::load_indexed_documents_with_token_layout_claim`] would load them: the
    /// same chunk–file–span join, so a chunk with several source spans counts once per
    /// span exactly as it would load, and the same token-layout verification.
    pub fn count_indexed_documents_by_file(
        &self,
        collection: &str,
        token_layout_claim: Option<&str>,
    ) -> Result<Vec<(crate::DocumentPath, usize)>, SearchError> {
        if let Some(claim) = token_layout_claim {
            Self::verify_token_layout_claim(&self.conn, Some(claim))?;
        }
        let mut stmt = self.conn.prepare(
            "SELECT f.collection, f.root_id, f.path, COUNT(*)
             FROM chunks c
             JOIN files f ON f.id = c.file_id
             LEFT JOIN chunk_source_spans s ON s.chunk_id = c.id
             WHERE f.collection = ?1
             GROUP BY f.collection, f.root_id, f.path",
        )?;
        let rows = stmt
            .query_map(params![collection], |row| {
                Ok((
                    crate::DocumentPath::new(
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ),
                    row.get::<_, i64>(3)? as usize,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn load_indexed_documents_with_token_layout_claim(
        &self,
        collection: Option<&str>,
        token_layout_claim: Option<&str>,
    ) -> Result<Vec<crate::IndexedDocument>, SearchError> {
        if let Some(claim) = token_layout_claim {
            Self::verify_token_layout_claim(&self.conn, Some(claim))?;
        }
        let query = if collection.is_some() {
            "SELECT f.collection, f.path, c.symbol_name, c.kind, c.line_start, c.line_end, c.text,
                    c.graph_context, f.root_id, s.parent_symbol, s.byte_start, s.byte_end,
                    s.parent_byte_start, s.parent_byte_end, s.part_index, s.part_count
             FROM chunks c
             JOIN files f ON f.id = c.file_id
             LEFT JOIN chunk_source_spans s ON s.chunk_id = c.id
             WHERE f.collection = ?1
             ORDER BY f.collection, f.root_id, f.path, c.line_start, c.line_end, c.symbol_name"
        } else {
            "SELECT f.collection, f.path, c.symbol_name, c.kind, c.line_start, c.line_end, c.text,
                    c.graph_context, f.root_id, s.parent_symbol, s.byte_start, s.byte_end,
                    s.parent_byte_start, s.parent_byte_end, s.part_index, s.part_count
             FROM chunks c
             JOIN files f ON f.id = c.file_id
             LEFT JOIN chunk_source_spans s ON s.chunk_id = c.id
             ORDER BY f.collection, f.root_id, f.path, c.line_start, c.line_end, c.symbol_name"
        };

        let mut stmt = self.conn.prepare(query)?;
        let rows = if let Some(collection) = collection {
            stmt.query_map(params![collection], |row| {
                let text: String = row.get(6)?;
                Ok(crate::IndexedDocument {
                    collection: row.get(0)?,
                    root_id: row.get(8)?,
                    path: row.get(1)?,
                    symbol_name: row.get(2)?,
                    kind: row.get(3)?,
                    line_start: row.get::<_, i64>(4)? as u32,
                    line_end: row.get::<_, i64>(5)? as u32,
                    content_hash: blake3::hash(text.as_bytes()).to_hex().to_string(),
                    text,
                    graph_context: row.get(7)?,
                    source_span: source_span_from_row(row, 9)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?
        } else {
            stmt.query_map([], |row| {
                let text: String = row.get(6)?;
                Ok(crate::IndexedDocument {
                    collection: row.get(0)?,
                    root_id: row.get(8)?,
                    path: row.get(1)?,
                    symbol_name: row.get(2)?,
                    kind: row.get(3)?,
                    line_start: row.get::<_, i64>(4)? as u32,
                    line_end: row.get::<_, i64>(5)? as u32,
                    content_hash: blake3::hash(text.as_bytes()).to_hex().to_string(),
                    text,
                    graph_context: row.get(7)?,
                    source_span: source_span_from_row(row, 9)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?
        };

        Ok(rows)
    }

    /// Chunks in `collection` whose embedding has not been computed yet, each paired
    /// with its row id. Powers the fused cold-build's separate embedding phase: the
    /// graph pass writes chunk text + FTS + graph context with a NULL embedding, then
    /// this lists exactly what still needs a vector — so embedding stays decoupled
    /// from the graph build's lifecycle.
    pub fn load_pending_embedding_documents(
        &self,
        collection: &str,
    ) -> Result<Vec<(i64, crate::IndexedDocument)>, SearchError> {
        let mut stmt = self.conn.prepare(
            "SELECT c.id, f.collection, f.path, c.symbol_name, c.kind, c.line_start, c.line_end,
                    c.text, c.graph_context, f.root_id
             FROM chunks c
             JOIN files f ON f.id = c.file_id
             WHERE f.collection = ?1 AND c.embedding IS NULL
             ORDER BY f.root_id, f.path, c.line_start, c.line_end, c.symbol_name",
        )?;
        let rows = stmt
            .query_map(params![collection], |row| {
                let id: i64 = row.get(0)?;
                let text: String = row.get(7)?;
                Ok((
                    id,
                    crate::IndexedDocument {
                        collection: row.get(1)?,
                        root_id: row.get(9)?,
                        path: row.get(2)?,
                        symbol_name: row.get(3)?,
                        kind: row.get(4)?,
                        line_start: row.get::<_, i64>(5)? as u32,
                        line_end: row.get::<_, i64>(6)? as u32,
                        content_hash: blake3::hash(text.as_bytes()).to_hex().to_string(),
                        text,
                        graph_context: row.get(8)?,
                        source_span: None,
                    },
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub(crate) fn pending_embedding_count(&self, collection: &str) -> Result<u64, SearchError> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM chunks c JOIN files f ON f.id = c.file_id
             WHERE f.collection = ?1 AND c.embedding IS NULL",
            [collection],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as u64)
    }

    /// Every chunk owned by `path` in `collection`, as `(id, symbol_name, kind,
    /// graph_context)`. Powers the context re-render: the caller re-derives each chunk's
    /// graph context from the freshly published graph and compares it against the stored
    /// value here.
    pub fn chunks_with_context_for_file(
        &self,
        collection: &str,
        root_id: &str,
        path: &str,
    ) -> Result<Vec<ChunkContextRow>, SearchError> {
        let mut stmt = self.conn.prepare(
            "SELECT c.id, c.symbol_name, c.kind, c.graph_context
             FROM chunks c
             JOIN files f ON f.id = c.file_id
             WHERE f.root_id = ?1 AND f.path = ?2 AND f.collection = ?3",
        )?;
        let rows = stmt
            .query_map(params![root_id, path, collection], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Overwrite one chunk's stored `graph_context` by row id, leaving its embedding
    /// untouched. This deliberately does NOT touch the `embedding` column, so the
    /// `chunks_gen_upd` trigger (which fires only `AFTER UPDATE OF embedding`) does not
    /// bump `embedding_generation` and the persisted vector sidecar stays valid — a
    /// context re-render that produced the SAME string must invalidate nothing.
    pub fn set_chunk_graph_context(
        &self,
        chunk_id: i64,
        graph_context: Option<&str>,
    ) -> Result<(), SearchError> {
        self.conn.execute(
            "UPDATE chunks SET graph_context = ?2 WHERE id = ?1",
            params![chunk_id, graph_context],
        )?;
        Ok(())
    }

    /// Clear one chunk's embedding by row id (set it NULL), so the existing
    /// NULL-embedding embed machinery re-embeds it. This DOES fire `chunks_gen_upd` and
    /// bump `embedding_generation`, correctly invalidating the persisted vector sidecar
    /// because the chunk's vector must be recomputed.
    pub fn clear_chunk_embedding(&self, chunk_id: i64) -> Result<(), SearchError> {
        let observation = Mutation::new(&self.path, Reason::ContextChanged);
        self.observed_clears.store(0, Ordering::Relaxed);
        self.conn.execute(
            if self.clear_observer_enabled.load(Ordering::Relaxed) {
                "UPDATE chunks SET embedding = bsl_observe_clear(embedding IS NOT NULL) WHERE id = ?1"
            } else {
                "UPDATE chunks SET embedding = NULL WHERE id = ?1"
            },
            params![chunk_id],
        )?;
        observation.finish(
            Outcome::Committed,
            Counts {
                sqlite_vectors_removed: self
                    .clear_observer_enabled
                    .load(Ordering::Relaxed)
                    .then(|| self.observed_clears.load(Ordering::Relaxed)),
                ..Counts::default()
            },
        );
        Ok(())
    }

    pub fn text_search(
        &self,
        query: &str,
        limit: usize,
        collection: Option<&str>,
    ) -> Result<Vec<TextSearchResult>, SearchError> {
        let Some(match_query) = crate::lexical::fts5_match_query(query) else {
            return Ok(Vec::new());
        };
        let ranked = |row: &rusqlite::Row<'_>| -> rusqlite::Result<TextSearchResult> {
            Ok(TextSearchResult { chunk_id: row.get(0)?, rank: row.get(1)? })
        };
        let mut stmt = self.conn.prepare(
            "SELECT chunks_fts.rowid, chunks_fts.rank
             FROM chunks_fts
             JOIN chunks c ON c.id = chunks_fts.rowid
             JOIN files f ON f.id = c.file_id
             WHERE chunks_fts MATCH ?1 AND (?2 IS NULL OR f.collection = ?2)
             ORDER BY chunks_fts.rank, f.root_id, f.path, c.line_start, c.symbol_name
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![match_query, collection, limit as i64], ranked)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Indexed lookup of persisted `code` `(chunk_id, file_path)` rows whose `symbol_name`
    /// column matches `symbol_name` in FTS5 so callers can filter by path before loading bodies.
    pub fn find_code_chunks_by_symbol(
        &self,
        symbol_name: &str,
    ) -> Result<Vec<(i64, String)>, SearchError> {
        let escaped = symbol_name.replace('"', "\"\"");
        if escaped.is_empty() {
            return Ok(Vec::new());
        }
        let match_query = format!("symbol_name : \"{escaped}\"");
        let mut stmt = self.conn.prepare(
            "SELECT chunks_fts.rowid, f.path
             FROM chunks_fts
             JOIN chunks c ON c.id = chunks_fts.rowid
             JOIN files f ON f.id = c.file_id
             WHERE chunks_fts MATCH ?1 AND f.collection = 'code'",
        )?;
        let rows = stmt.query_map(params![match_query], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn rebuild_fts(&self) -> Result<(), SearchError> {
        let mut checkpoint = || ControlFlow::Continue(());
        match self.rebuild_fts_checkpointed(&mut checkpoint)? {
            ControlFlow::Continue(()) => Ok(()),
            ControlFlow::Break(()) => unreachable!("permit-all checkpoint cannot cancel"),
        }
    }

    pub(crate) fn rebuild_fts_checkpointed(
        &self,
        checkpoint: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, SearchError> {
        if checkpoint().is_break() {
            return Ok(ControlFlow::Break(()));
        }
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("DELETE FROM chunks_fts", [])?;
        let mut offset = 0usize;
        loop {
            let inserted = tx.execute(
                "INSERT INTO chunks_fts(rowid, symbol_name, text)
                 SELECT id, symbol_name, text FROM chunks ORDER BY id LIMIT ?1 OFFSET ?2",
                params![crate::engine::WORKSPACE_APPLY_BATCH_ROWS as i64, offset as i64],
            )?;
            offset += inserted;
            if inserted == crate::engine::WORKSPACE_APPLY_BATCH_ROWS && checkpoint().is_break() {
                return Ok(ControlFlow::Break(()));
            }
            if inserted < crate::engine::WORKSPACE_APPLY_BATCH_ROWS {
                break;
            }
        }
        if checkpoint().is_break() {
            return Ok(ControlFlow::Break(()));
        }
        tx.commit()?;
        Ok(ControlFlow::Continue(()))
    }

    pub fn fts_count(&self) -> Result<usize, SearchError> {
        let count: i64 =
            self.conn.query_row("SELECT COUNT(*) FROM chunks_fts", [], |row| row.get(0))?;
        Ok(count as usize)
    }

    pub fn file_count(&self) -> Result<usize, SearchError> {
        let count: i64 = self.conn.query_row("SELECT COUNT(*) FROM files", [], |row| row.get(0))?;
        Ok(count as usize)
    }

    pub fn embedding_count_by_collection(&self, collection: &str) -> Result<usize, SearchError> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM chunks c
             JOIN files f ON f.id = c.file_id
             WHERE c.embedding IS NOT NULL AND f.collection = ?1",
            params![collection],
            |row| row.get(0),
        )?;
        Ok(count as usize)
    }

    pub fn clear_file_hashes(&self, collection: &str) -> Result<usize, SearchError> {
        let observation = Mutation::new(&self.path, Reason::HashCleared);
        let count = self.conn.execute(
            "UPDATE files SET hash = zeroblob(0) WHERE collection = ?1",
            params![collection],
        )?;
        observation.finish(
            Outcome::Committed,
            Counts { hashes_cleared: count as u64, ..Counts::default() },
        );
        Ok(count)
    }

    pub fn clear_file_hashes_without_embeddings(
        &self,
        collection: &str,
    ) -> Result<usize, SearchError> {
        // Clear the skip hash for any file that has even one un-embedded chunk, not
        // only files with zero embeddings. A partially embedded file (some chunks
        // vectored, some still NULL — e.g. a build interrupted mid-corpus, or the fused
        // cold-build's embedding phase failing after the chunks were written) must be
        // re-indexed in full on the next run; the previous `NOT IN (… IS NOT NULL)`
        // predicate kept such a file's hash and skipped it forever.
        let observation = Mutation::new(&self.path, Reason::HashCleared);
        let count = self.conn.execute(
            "UPDATE files SET hash = zeroblob(0)
             WHERE collection = ?1
               AND id IN (
                   SELECT DISTINCT file_id FROM chunks WHERE embedding IS NULL
               )",
            params![collection],
        )?;
        observation.finish(
            Outcome::Committed,
            Counts { hashes_cleared: count as u64, ..Counts::default() },
        );
        Ok(count)
    }
}
