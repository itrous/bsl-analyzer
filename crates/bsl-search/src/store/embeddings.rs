use super::*;

impl Store {
    pub fn load_all_embeddings(&self, dim: usize) -> Result<Vec<(i64, Vec<f32>)>, SearchError> {
        Self::read_all_embeddings(&self.conn, dim)
    }

    /// The embeddings the vector index is built from, paired with the `embedding_generation` they
    /// were read at — both captured in one read transaction so the generation exactly describes
    /// this snapshot of the data. The persisted index records this generation; a later cold start
    /// that sees the same generation can trust the index without re-reading every BLOB (a concurrent
    /// writer that bumps the generation during the long HNSW build only makes a later load rebuild).
    pub fn load_all_embeddings_with_generation(
        &self,
        dim: usize,
    ) -> Result<EmbeddingsSnapshot, SearchError> {
        let (generation, data, _) = self.load_index_embedding_snapshot(dim)?;
        Ok((generation, data))
    }

    pub(crate) fn load_index_embedding_snapshot_for_profile_with_token_layout(
        &self,
        model_id: &str,
        dim: usize,
        token_layout_claim: Option<&str>,
    ) -> Result<IndexEmbeddingSnapshot, SearchError> {
        let tx = self.conn.unchecked_transaction()?;
        Self::check_embedding_profile(&tx, model_id, dim, false)?;
        Self::verify_token_layout_claim(&tx, token_layout_claim)?;
        let generation = Self::read_embedding_generation(&tx)?;
        let (data, stored) = Self::read_index_embeddings(&tx, dim)?;
        Ok((generation, data, stored))
    }

    #[cfg(test)]
    pub(crate) fn load_all_embeddings_with_profile(
        &self,
        model_id: &str,
        dim: usize,
    ) -> Result<EmbeddingsSnapshot, SearchError> {
        self.load_all_embeddings_with_profile_and_token_layout(model_id, dim, None)
    }

    pub(crate) fn load_all_embeddings_with_profile_and_token_layout(
        &self,
        model_id: &str,
        dim: usize,
        token_layout_claim: Option<&str>,
    ) -> Result<EmbeddingsSnapshot, SearchError> {
        let (generation, data, _) = self
            .load_index_embedding_snapshot_for_profile_with_token_layout(
                model_id,
                dim,
                token_layout_claim,
            )?;
        Ok((generation, data))
    }

    pub(crate) fn embedding_profile_matches(
        &self,
        model_id: &str,
        dim: usize,
    ) -> Result<bool, SearchError> {
        Self::check_embedding_profile(&self.conn, model_id, dim, false).map(|()| true).or_else(
            |error| match error {
                SearchError::Index(message) if message == "embedding profile mismatch" => Ok(false),
                other => Err(other),
            },
        )
    }

    /// Match target payload keys against one file without selecting embedding BLOBs.
    /// The returned plan is small and can remain queued while other files are prepared.
    #[allow(
        clippy::too_many_arguments,
        reason = "distinct lookup inputs, not fields of a reusable request object"
    )]
    pub(crate) fn plan_reusable_embeddings_for_documents(
        &self,
        root_id: &str,
        path: &str,
        collection: &str,
        documents: &[crate::IndexedDocument],
        model_id: &str,
        dim: usize,
        token_layout_claim: Option<&str>,
    ) -> Result<ReusableEmbeddingPlan, SearchError> {
        let tx = self.conn.unchecked_transaction()?;
        let keys = documents
            .iter()
            .map(crate::document::semantic_key_for_indexed_document)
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
        tx.commit()?;
        Ok(plan)
    }

    /// Fetch vector BLOBs only for candidate source rows and revalidate their payload first.
    /// This runs just before an ingest task enters the bounded worker queue.
    #[allow(
        clippy::too_many_arguments,
        reason = "distinct lookup and identity inputs, matching the plan operation"
    )]
    pub(crate) fn hydrate_reusable_embedding_plan(
        &self,
        root_id: &str,
        path: &str,
        collection: &str,
        plan: &ReusableEmbeddingPlan,
        model_id: &str,
        dim: usize,
        token_layout_claim: Option<&str>,
    ) -> Result<ReusableEmbeddingHydration, SearchError> {
        let tx = self.conn.unchecked_transaction()?;
        let hydrated = Self::hydrate_reusable_embedding_plan_from_conn(
            &tx,
            root_id,
            path,
            collection,
            plan,
            model_id,
            dim,
            token_layout_claim,
        )?;
        tx.commit()?;
        Ok(hydrated)
    }

    #[cfg(test)]
    #[allow(
        clippy::too_many_arguments,
        reason = "keeps the test helper aligned with the plan and hydrate inputs"
    )]
    pub(crate) fn reusable_embeddings_for_documents(
        &self,
        root_id: &str,
        path: &str,
        collection: &str,
        documents: &[crate::IndexedDocument],
        model_id: &str,
        dim: usize,
        token_layout_claim: Option<&str>,
    ) -> Result<Vec<Option<ReusableEmbedding>>, SearchError> {
        let plan = self.plan_reusable_embeddings_for_documents(
            root_id,
            path,
            collection,
            documents,
            model_id,
            dim,
            token_layout_claim,
        )?;
        Ok(self
            .hydrate_reusable_embedding_plan(
                root_id,
                path,
                collection,
                &plan,
                model_id,
                dim,
                token_layout_claim,
            )?
            .candidates)
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "each argument is one identity component or the key set being matched"
    )]
    pub(super) fn plan_reusable_embeddings_for_keys(
        conn: &Connection,
        root_id: &str,
        path: &str,
        collection: &str,
        target_keys: &[String],
        model_id: &str,
        dim: usize,
        token_layout_claim: Option<&str>,
    ) -> Result<ReusableEmbeddingPlan, SearchError> {
        let mut plan = ReusableEmbeddingPlan {
            sources: vec![None; target_keys.len()],
            pending_slots: vec![false; target_keys.len()],
            payload_misses: 0,
            pending_misses: 0,
        };
        if target_keys.is_empty() {
            return Ok(plan);
        }
        if dim == 0 || !Self::reuse_profile_matches(conn, model_id, dim, token_layout_claim)? {
            plan.payload_misses = target_keys.len() as u64;
            return Ok(plan);
        }
        let mut stmt = conn.prepare(
            "SELECT c.id, f.path, c.kind, c.symbol_name, c.text, c.graph_context,
                    c.embedding IS NOT NULL
             FROM chunks c JOIN files f ON f.id = c.file_id
             WHERE f.root_id = ?1 AND f.path = ?2 AND f.collection = ?3",
        )?;
        let rows = stmt.query_map(params![root_id, path, collection], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, bool>(6)?,
            ))
        })?;
        struct Prior {
            source: Option<ReusableEmbeddingSource>,
            pending: bool,
        }
        let mut previous = HashMap::<String, Prior>::new();
        for row in rows {
            let (chunk_id, old_path, kind, symbol_name, text, graph_context, ready) = row?;
            let key = crate::document::semantic_key_from_parts(
                &old_path,
                &kind,
                &symbol_name,
                graph_context.as_deref().unwrap_or(""),
                &text,
            );
            let state =
                previous.entry(key.clone()).or_insert(Prior { source: None, pending: false });
            if ready {
                state.source.get_or_insert(ReusableEmbeddingSource { semantic_key: key, chunk_id });
            } else {
                state.pending = true;
            }
        }
        for (slot, key) in target_keys.iter().enumerate() {
            match previous.get(key) {
                Some(Prior { source: Some(source), .. }) => {
                    plan.sources[slot] = Some(source.clone());
                }
                Some(Prior { pending: true, .. }) => {
                    plan.pending_slots[slot] = true;
                    plan.pending_misses = plan.pending_misses.saturating_add(1);
                }
                _ => plan.payload_misses = plan.payload_misses.saturating_add(1),
            }
        }
        Ok(plan)
    }

    /// Read only the requested overlay-cache vectors, and only when the current transaction
    /// still proves their profile, token layout, and embedding-text version. The cache stores
    /// semantic keys rather than payload rows, so these keys are supplied by the caller from
    /// the replacement chunks it is about to write.
    pub(super) fn load_overlay_embedding_vectors_for_keys_from_conn(
        conn: &Connection,
        keys: &[String],
        model_id: &str,
        dim: usize,
        token_layout_claim: Option<&str>,
    ) -> Result<HashMap<String, Vec<f32>>, SearchError> {
        if keys.is_empty()
            || dim == 0
            || !Self::reuse_profile_matches(conn, model_id, dim, token_layout_claim)?
        {
            return Ok(HashMap::new());
        }

        const KEY_BATCH: usize = 512;
        let mut unique_keys =
            keys.iter().collect::<HashSet<_>>().into_iter().cloned().collect::<Vec<_>>();
        unique_keys.sort_unstable();
        let mut reusable = HashMap::new();

        for batch in unique_keys.chunks(KEY_BATCH) {
            let placeholders = (3..3 + batch.len())
                .map(|index| format!("?{index}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT embedding_key, embedding FROM overlay_embedding_cache
                 WHERE model_id = ?1 AND dimension = ?2 AND embedding_key IN ({placeholders})"
            );
            let mut statement = conn.prepare(&sql)?;
            let mut values = Vec::with_capacity(batch.len() + 2);
            values.push(rusqlite::types::Value::Text(model_id.to_owned()));
            values.push(rusqlite::types::Value::Integer(dim as i64));
            values.extend(batch.iter().map(|key| rusqlite::types::Value::Text((*key).clone())));
            let rows = statement.query_map(rusqlite::params_from_iter(values.iter()), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
            })?;
            for row in rows {
                let (key, blob) = row?;
                if blob.len() != dim.saturating_mul(4) {
                    continue;
                }
                let vector = blob
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .copied()
                    .map(f32::from_le_bytes)
                    .collect::<Vec<_>>();
                if vector.iter().any(|value| !value.is_finite())
                    || vector.iter().all(|value| *value == 0.0)
                {
                    continue;
                }
                reusable.insert(key, vector);
            }
        }
        Ok(reusable)
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "each argument revalidates the candidate before its BLOB is read"
    )]
    pub(super) fn hydrate_reusable_embedding_plan_from_conn(
        conn: &Connection,
        root_id: &str,
        path: &str,
        collection: &str,
        plan: &ReusableEmbeddingPlan,
        model_id: &str,
        dim: usize,
        token_layout_claim: Option<&str>,
    ) -> Result<ReusableEmbeddingHydration, SearchError> {
        let mut result = ReusableEmbeddingHydration {
            candidates: vec![None; plan.sources.len()],
            payload_misses: 0,
            blob_reads: 0,
        };
        let candidate_slots = plan
            .sources
            .iter()
            .enumerate()
            .filter_map(|(slot, source)| source.as_ref().map(|source| (slot, source)));
        let slots_by_id = candidate_slots.fold(
            HashMap::<i64, Vec<(usize, String)>>::new(),
            |mut slots, (slot, source)| {
                slots.entry(source.chunk_id).or_default().push((slot, source.semantic_key.clone()));
                slots
            },
        );
        if slots_by_id.is_empty() {
            return Ok(result);
        }
        if dim == 0 || !Self::reuse_profile_matches(conn, model_id, dim, token_layout_claim)? {
            result.payload_misses = slots_by_id.values().map(|slots| slots.len() as u64).sum();
            return Ok(result);
        }

        let mut valid_ids = Vec::new();
        let mut metadata = conn.prepare(
            "SELECT f.path, c.kind, c.symbol_name, c.text, c.graph_context
             FROM chunks c JOIN files f ON f.id = c.file_id
             WHERE c.id = ?1 AND f.root_id = ?2 AND f.path = ?3 AND f.collection = ?4",
        )?;
        for (chunk_id, slots) in &slots_by_id {
            let current = metadata
                .query_row(params![chunk_id, root_id, path, collection], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                })
                .optional()?;
            let matches = current.is_some_and(|(old_path, kind, symbol, text, context)| {
                let key = crate::document::semantic_key_from_parts(
                    &old_path,
                    &kind,
                    &symbol,
                    context.as_deref().unwrap_or(""),
                    &text,
                );
                slots.iter().all(|(_, expected)| expected == &key)
            });
            if matches {
                valid_ids.push(*chunk_id);
            } else {
                result.payload_misses = result.payload_misses.saturating_add(slots.len() as u64);
            }
        }

        let mut blob_stmt = conn.prepare("SELECT embedding FROM chunks WHERE id = ?1")?;
        let mut vectors = HashMap::<i64, Vec<f32>>::new();
        for chunk_id in valid_ids {
            let blob = blob_stmt
                .query_row([chunk_id], |row| row.get::<_, Option<Vec<u8>>>(0))
                .optional()?
                .flatten();
            let Some(blob) = blob else {
                result.payload_misses = result.payload_misses.saturating_add(
                    slots_by_id.get(&chunk_id).map_or(0, |slots| slots.len() as u64),
                );
                continue;
            };
            result.blob_reads = result.blob_reads.saturating_add(1);
            if blob.len() != dim.saturating_mul(4) {
                result.payload_misses = result.payload_misses.saturating_add(
                    slots_by_id.get(&chunk_id).map_or(0, |slots| slots.len() as u64),
                );
                continue;
            }
            let vector =
                blob.as_chunks::<4>().0.iter().copied().map(f32::from_le_bytes).collect::<Vec<_>>();
            if vector.iter().any(|value| !value.is_finite())
                || vector.iter().all(|value| *value == 0.0)
            {
                result.payload_misses = result.payload_misses.saturating_add(
                    slots_by_id.get(&chunk_id).map_or(0, |slots| slots.len() as u64),
                );
                continue;
            }
            vectors.insert(chunk_id, vector);
        }
        for (chunk_id, slots) in slots_by_id {
            let Some(vector) = vectors.get(&chunk_id) else { continue };
            for (slot, semantic_key) in slots {
                result.candidates[slot] =
                    Some(ReusableEmbedding { semantic_key, vector: vector.clone() });
            }
        }
        Ok(result)
    }

    pub(super) fn reuse_profile_matches(
        conn: &Connection,
        model_id: &str,
        dim: usize,
        token_layout_claim: Option<&str>,
    ) -> Result<bool, SearchError> {
        Ok(Self::profile_dimension(conn, model_id, token_layout_claim)? == Some(dim))
    }

    pub(crate) fn stored_dimension(
        &self,
        model_id: &str,
        token_layout_claim: Option<&str>,
    ) -> Result<Option<usize>, SearchError> {
        Self::profile_dimension(&self.conn, model_id, token_layout_claim)
    }

    pub(super) fn profile_dimension(
        conn: &Connection,
        model_id: &str,
        token_layout_claim: Option<&str>,
    ) -> Result<Option<usize>, SearchError> {
        let identity = conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [PROFILE_IDENTITY_KEY], |row| {
                row.get::<_, String>(0)
            })
            .optional()?;
        let dimension = conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [PROFILE_DIMENSION_KEY], |row| {
                row.get::<_, String>(0)
            })
            .optional()?;
        let stored_token_claim = conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [TOKEN_LAYOUT_CLAIM_KEY], |row| {
                row.get::<_, String>(0)
            })
            .optional()?;
        let text_version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if identity.as_deref() != Some(model_id)
            || stored_token_claim.as_deref() != token_layout_claim
            || text_version != EMBED_TEXT_VERSION
        {
            return Ok(None);
        }
        Ok(dimension.and_then(|value| value.parse().ok()).filter(|dim| *dim > 0))
    }

    pub(crate) fn token_layout_claim_matches(
        &self,
        token_layout_claim: &str,
    ) -> Result<bool, SearchError> {
        let stored = self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [TOKEN_LAYOUT_CLAIM_KEY], |row| {
                row.get::<_, String>(0)
            })
            .optional()?;
        Ok(stored.as_deref() == Some(token_layout_claim))
    }

    pub(crate) fn stored_embedding_count(&self) -> Result<usize, SearchError> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM chunks WHERE embedding IS NOT NULL",
            [],
            |row| row.get(0),
        )?;
        Ok(count as usize)
    }

    pub(super) fn claim_embedding_profile(
        conn: &Connection,
        model_id: &str,
        dim: usize,
    ) -> Result<(), SearchError> {
        Self::check_embedding_profile(conn, model_id, dim, true)
    }

    pub(super) fn guard_embedding_write(
        conn: &Connection,
        embedding_identity: Option<(&str, usize)>,
    ) -> Result<(), SearchError> {
        if let Some((model_id, dimension)) = embedding_identity {
            Self::claim_embedding_profile(conn, model_id, dimension)
        } else {
            Self::check_legacy_embedding_write(conn)
        }
    }

    /// Public legacy writers do not know a storage identity. Keep them usable on old unclaimed
    /// stores, but prevent them from writing into a database already owned by a profile.
    pub(super) fn check_legacy_embedding_write(conn: &Connection) -> Result<(), SearchError> {
        let claimed: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM meta WHERE key IN (?1, ?2))",
            params![PROFILE_IDENTITY_KEY, PROFILE_DIMENSION_KEY],
            |row| row.get(0),
        )?;
        if claimed {
            Err(SearchError::Index("embedding profile mismatch".to_owned()))
        } else {
            Ok(())
        }
    }

    pub(super) fn check_embedding_profile(
        conn: &Connection,
        model_id: &str,
        dim: usize,
        claim: bool,
    ) -> Result<(), SearchError> {
        let profiled = model_id.starts_with(PROFILE_IDENTITY_PREFIX);
        let stored_identity = conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [PROFILE_IDENTITY_KEY], |row| {
                row.get::<_, String>(0)
            })
            .optional()?;
        let stored_dimension = conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [PROFILE_DIMENSION_KEY], |row| {
                row.get::<_, String>(0)
            })
            .optional()?;
        match (stored_identity, stored_dimension) {
            (Some(identity), Some(dimension)) => {
                if identity == model_id && dimension.parse::<usize>().ok() == Some(dim) {
                    return Ok(());
                }
                return Err(SearchError::Index("embedding profile mismatch".to_owned()));
            }
            (None, None) => {}
            _ => return Err(SearchError::Index("embedding profile mismatch".to_owned())),
        }
        let has_vectors: bool = conn.query_row(HAS_STORED_EMBEDDINGS_SQL, [], |row| row.get(0))?;
        if has_vectors {
            // A raw model id on an unclaimed database may be a legacy writer. Keep that
            // path usable, but never claim its unknown vectors for reuse. Profile-v1
            // identities already have an explicit provenance contract and must reject
            // unproven vectors.
            if profiled {
                return Err(SearchError::Index("embedding profile mismatch".to_owned()));
            }
            return Ok(());
        }
        if claim {
            conn.execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)",
                params![PROFILE_IDENTITY_KEY, model_id],
            )?;
            conn.execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)",
                params![PROFILE_DIMENSION_KEY, dim.to_string()],
            )?;
        }
        Ok(())
    }

    pub(super) fn check_token_layout_claim(
        conn: &Connection,
        token_layout_claim: Option<&str>,
        source_spans: &[Option<SourceSpan>],
    ) -> Result<(), SearchError> {
        Self::check_token_layout_claim_with_persist(conn, token_layout_claim, source_spans, true)
    }

    pub(super) fn check_token_layout_claim_with_persist(
        conn: &Connection,
        token_layout_claim: Option<&str>,
        source_spans: &[Option<SourceSpan>],
        persist: bool,
    ) -> Result<(), SearchError> {
        let stored = conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [TOKEN_LAYOUT_CLAIM_KEY], |row| {
                row.get::<_, String>(0)
            })
            .optional()?;
        match (stored.as_deref(), token_layout_claim) {
            (Some(existing), Some(requested)) if existing == requested => {
                if !source_spans.is_empty() {
                    validate_source_spans(source_spans, source_spans.len(), true)?;
                }
                Ok(())
            }
            (Some(_), _) => Err(token_layout_error()),
            (None, None) => Ok(()),
            (None, Some(requested)) => {
                validate_source_spans(source_spans, source_spans.len(), true)?;
                let rows: i64 = conn.query_row(
                    "SELECT (SELECT COUNT(*) FROM chunks) +
                            (SELECT COUNT(*) FROM overlay_chunks) +
                            (SELECT COUNT(*) FROM overlay_embedding_cache)",
                    [],
                    |row| row.get(0),
                )?;
                if rows != 0 {
                    return Err(token_layout_error());
                }
                if persist {
                    conn.execute(
                        "INSERT INTO meta (key, value) VALUES (?1, ?2)",
                        params![TOKEN_LAYOUT_CLAIM_KEY, requested],
                    )?;
                }
                Ok(())
            }
        }
    }

    pub(super) fn verify_token_layout_claim(
        conn: &Connection,
        token_layout_claim: Option<&str>,
    ) -> Result<(), SearchError> {
        let stored = conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [TOKEN_LAYOUT_CLAIM_KEY], |row| {
                row.get::<_, String>(0)
            })
            .optional()?;
        match (stored.as_deref(), token_layout_claim) {
            (Some(existing), Some(requested)) if existing == requested => {
                validate_complete_source_provenance(conn)
            }
            (None, None) => Ok(()),
            _ => Err(token_layout_error()),
        }
    }

    pub(super) fn match_token_layout_claim(
        conn: &Connection,
        token_layout_claim: Option<&str>,
    ) -> Result<(), SearchError> {
        let stored = conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [TOKEN_LAYOUT_CLAIM_KEY], |row| {
                row.get::<_, String>(0)
            })
            .optional()?;
        match (stored.as_deref(), token_layout_claim) {
            (Some(existing), Some(requested)) if existing == requested => Ok(()),
            (None, None) => Ok(()),
            _ => Err(token_layout_error()),
        }
    }

    /// Preserve the number of stored BLOBs while reading them anyway, including rejected
    /// dimensions. An empty filtered vector index alone is not proof of an empty store.
    pub(crate) fn load_index_embedding_snapshot(
        &self,
        dim: usize,
    ) -> Result<IndexEmbeddingSnapshot, SearchError> {
        let tx = self.conn.unchecked_transaction()?;
        let generation = Self::read_embedding_generation(&tx)?;
        let (data, stored) = Self::read_index_embeddings(&tx, dim)?;
        Ok((generation, data, stored))
    }

    /// The current `embedding_generation` counter (O(1) single-row read). `Store::open` always
    /// seeds the row, so a missing row means corrupt/foreign state; it maps to `-1`, a sentinel
    /// that can never equal a real generation (which is `>= 0`, since a fresh build can stamp 0),
    /// so a stale gen-0 sidecar cannot validate against a database whose counter has gone missing.
    pub fn embedding_generation(&self) -> Result<i64, SearchError> {
        Self::read_embedding_generation(&self.conn)
    }

    /// Missing-row sentinel (see [`Self::embedding_generation`]): distinct from every persisted
    /// generation so it never produces a false-accept.
    pub(super) const MISSING_GENERATION: i64 = -1;

    pub(super) fn read_embedding_generation(conn: &Connection) -> Result<i64, SearchError> {
        let generation = conn
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'embedding_generation'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .unwrap_or(Self::MISSING_GENERATION);
        Ok(generation)
    }

    pub(super) fn read_all_embeddings(
        conn: &Connection,
        dim: usize,
    ) -> Result<Vec<(i64, Vec<f32>)>, SearchError> {
        Self::read_index_embeddings(conn, dim).map(|(data, _)| data)
    }

    #[allow(clippy::type_complexity, reason = "existing vector rows and their native count")]
    pub(super) fn read_index_embeddings(
        conn: &Connection,
        dim: usize,
    ) -> Result<(Vec<(i64, Vec<f32>)>, usize), SearchError> {
        let mut stmt =
            conn.prepare("SELECT id, embedding FROM chunks WHERE embedding IS NOT NULL")?;

        let rows = stmt.query_map([], |row| {
            let id: i64 = row.get(0)?;
            let blob: Vec<u8> = row.get(1)?;
            Ok((id, blob))
        })?;

        let mut result = Vec::new();
        let mut stored = 0usize;
        for row in rows {
            let (id, blob) = row?;
            stored += 1;
            if blob.len() == dim * 4 {
                let embedding: Vec<f32> =
                    blob.as_chunks::<4>().0.iter().copied().map(f32::from_le_bytes).collect();
                result.push((id, embedding));
            }
        }
        Ok((result, stored))
    }

    /// Set one chunk's embedding by row id, leaving its text/FTS/context untouched —
    /// the write half of the fused build's embedding phase.
    pub fn set_chunk_embedding(&self, chunk_id: i64, embedding: &[f32]) -> Result<(), SearchError> {
        let blob: Vec<u8> = embedding.iter().flat_map(|f| f.to_le_bytes()).collect();
        let observation = Mutation::new(&self.path, Reason::Embedding);
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        Self::check_legacy_embedding_write(&tx)?;
        let written =
            tx.execute("UPDATE chunks SET embedding = ?2 WHERE id = ?1", params![chunk_id, blob])?;
        tx.commit()?;
        observation.finish(
            Outcome::Committed,
            Counts { embeddings_written: written as u64, ..Counts::default() },
        );
        Ok(())
    }

    /// Commit one prepared embedding batch atomically.
    pub fn set_chunk_embeddings(&self, embeddings: &[(i64, Vec<f32>)]) -> Result<(), SearchError> {
        self.set_chunk_embeddings_with_identity(embeddings, None)
    }

    pub(crate) fn set_chunk_embeddings_with_identity(
        &self,
        embeddings: &[(i64, Vec<f32>)],
        embedding_identity: Option<(&str, usize)>,
    ) -> Result<(), SearchError> {
        self.set_chunk_embeddings_with_token_layout(embeddings, embedding_identity, None)
    }

    pub(crate) fn set_chunk_embeddings_with_token_layout(
        &self,
        embeddings: &[(i64, Vec<f32>)],
        embedding_identity: Option<(&str, usize)>,
        token_layout_claim: Option<&str>,
    ) -> Result<(), SearchError> {
        let observation = Mutation::new(&self.path, Reason::Embedding);
        let mut counts = Counts::default();
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        if !embeddings.is_empty() {
            Self::guard_embedding_write(&tx, embedding_identity)?;
        }
        Self::match_token_layout_claim(&tx, token_layout_claim)?;
        for (chunk_id, embedding) in embeddings {
            let blob: Vec<u8> = embedding.iter().flat_map(|value| value.to_le_bytes()).collect();
            counts.embeddings_written += tx.execute(
                "UPDATE chunks SET embedding = ?2 WHERE id = ?1",
                params![chunk_id, blob],
            )? as u64;
        }
        tx.commit()?;
        observation.finish(Outcome::Committed, counts);
        Ok(())
    }

    /// Persist one HTTP batch only when each row still represents the exact payload that was
    /// submitted. Row ids alone are insufficient because SQLite may reuse them after a file
    /// replacement. The comparison and write share the same IMMEDIATE transaction.
    pub(crate) fn set_chunk_payload_embeddings_with_token_layout(
        &self,
        embeddings: &[(i64, String, Vec<f32>)],
        embedding_identity: (&str, usize),
        token_layout_claim: Option<&str>,
    ) -> Result<(), SearchError> {
        let observation = Mutation::new(&self.path, Reason::Embedding);
        let mut counts = Counts::default();
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        Self::guard_embedding_write(&tx, Some(embedding_identity))?;
        Self::match_token_layout_claim(&tx, token_layout_claim)?;
        let current_text_version: i64 =
            tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if current_text_version != EMBED_TEXT_VERSION {
            return Err(SearchError::Index("embedding text version mismatch".to_owned()));
        }
        let mut writable = Vec::new();
        let mut stale_target = false;
        for (chunk_id, expected_key, embedding) in embeddings {
            let current = tx
                .query_row(
                    "SELECT f.path, c.kind, c.symbol_name, c.text, c.graph_context, c.embedding
                     FROM chunks c JOIN files f ON f.id = c.file_id WHERE c.id = ?1",
                    [chunk_id],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, Option<String>>(4)?,
                            row.get::<_, Option<Vec<u8>>>(5)?,
                        ))
                    },
                )
                .optional()?;
            let Some((path, kind, symbol_name, text, graph_context, ready_blob)) = current else {
                counts.embedding_results_discarded =
                    counts.embedding_results_discarded.saturating_add(1);
                stale_target = true;
                continue;
            };
            let current_key = crate::document::semantic_key_from_parts(
                &path,
                &kind,
                &symbol_name,
                graph_context.as_deref().unwrap_or(""),
                &text,
            );
            if &current_key != expected_key {
                counts.embedding_results_discarded =
                    counts.embedding_results_discarded.saturating_add(1);
                stale_target = true;
                continue;
            }
            if ready_blob.as_ref().is_some_and(|blob| {
                blob.len() == embedding_identity.1.saturating_mul(4)
                    && blob
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .copied()
                        .map(f32::from_le_bytes)
                        .any(|value| value != 0.0)
                    && blob
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .copied()
                        .map(f32::from_le_bytes)
                        .all(f32::is_finite)
            }) {
                counts.embedding_results_discarded =
                    counts.embedding_results_discarded.saturating_add(1);
                continue;
            }
            if embedding.len() != embedding_identity.1
                || embedding.iter().any(|value| !value.is_finite())
                || embedding.iter().all(|value| *value == 0.0)
            {
                return Err(SearchError::Index("invalid embedding vector".to_owned()));
            }
            writable.push((*chunk_id, embedding));
        }
        if stale_target {
            tx.rollback()?;
            observation.finish(Outcome::Refused, counts);
            return Err(SearchError::Index("embedding target changed during request".to_owned()));
        }
        for (chunk_id, embedding) in writable {
            let blob: Vec<u8> = embedding.iter().flat_map(|value| value.to_le_bytes()).collect();
            counts.embeddings_written = counts.embeddings_written.saturating_add(tx.execute(
                "UPDATE chunks SET embedding = ?2 WHERE id = ?1",
                params![chunk_id, blob],
            )?
                as u64);
        }
        tx.commit()?;
        observation.finish(Outcome::Committed, counts);
        Ok(())
    }
}
