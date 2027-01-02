use super::*;

impl PostgresBaselineAdapter {
    pub fn list_snapshots(
        &self,
        corpus: Option<&str>,
        branch: Option<&str>,
        commit: Option<&str>,
        limit: usize,
    ) -> Result<Vec<BaselineSnapshotRecord>, SearchError> {
        self.check_storage_readiness()?;
        let mut client = self.connect()?;
        let limit = limit.clamp(1, 200) as i64;
        let corpus = corpus.map(str::trim).filter(|value| !value.is_empty()).map(ToOwned::to_owned);
        let branch = branch.map(str::trim).filter(|value| !value.is_empty()).map(ToOwned::to_owned);
        let commit = commit.map(str::trim).filter(|value| !value.is_empty()).map(ToOwned::to_owned);

        let mut query = format!(
            "SELECT s.id,
                    s.corpus,
                    s.fingerprint,
                    s.parent_snapshot_id,
                    s.branch,
                    s.commit_sha,
                    s.created_at::TEXT AS created_at
             FROM {} s
             WHERE 1 = 1",
            self.table("snapshots"),
        );

        let mut params = Vec::<&(dyn postgres::types::ToSql + Sync)>::new();
        if let Some(corpus) = corpus.as_ref() {
            query.push_str(&format!(" AND s.corpus = ${}", params.len() + 1));
            params.push(corpus);
        }
        if let Some(branch) = branch.as_ref() {
            query.push_str(&format!(" AND s.branch = ${}", params.len() + 1));
            params.push(branch);
        }
        if let Some(commit) = commit.as_ref() {
            query.push_str(&format!(" AND s.commit_sha = ${}", params.len() + 1));
            params.push(commit);
        }
        query.push_str(" ORDER BY s.created_at DESC");
        query.push_str(&format!(" LIMIT ${}", params.len() + 1));
        params.push(&limit);

        let rows = client.query(&query, &params)?;
        let mut snapshots: Vec<BaselineSnapshotRecord> =
            rows.into_iter().map(snapshot_record_from_metadata_row).collect();

        // Effective file/document totals for every listed snapshot in one round-trip, rather than
        // walking each snapshot's ancestry and summarising it separately.
        let seed_ids: Vec<String> = snapshots.iter().map(|s| s.snapshot_id.clone()).collect();
        let totals = effective_snapshot_totals_batch(&mut *client, self, &seed_ids)?;
        for snapshot in &mut snapshots {
            let (files, documents) = totals.get(&snapshot.snapshot_id).copied().unwrap_or((0, 0));
            snapshot.files = files;
            snapshot.documents = documents;
        }
        Ok(snapshots)
    }

    pub fn snapshot_details(
        &self,
        snapshot_id: &str,
    ) -> Result<Option<BaselineSnapshotDetails>, SearchError> {
        self.check_storage_readiness()?;
        let mut client = self.connect()?;

        let summary_query = format!(
            "SELECT s.id,
                    s.corpus,
                    s.fingerprint,
                    s.parent_snapshot_id,
                    s.branch,
                    s.commit_sha,
                    s.created_at::TEXT AS created_at,
                    model.value AS semantic_model,
                    dimension.value AS semantic_dimension,
                    publication.value AS semantic_publication
             FROM {} s
             LEFT JOIN {metadata} model ON model.setting = '{EMBEDDING_MODEL_SETTING}'
             LEFT JOIN {metadata} dimension ON dimension.setting = '{EMBEDDING_DIMENSION_SETTING}'
             LEFT JOIN {metadata} publication ON publication.setting =
                 '{SEMANTIC_PUBLICATION_COMPLETE_PREFIX}' || s.id || ':' || model.value || ':' || dimension.value
             WHERE s.id = $1
             LIMIT 1",
            self.table("snapshots"),
            metadata = self.table(SCHEMA_METADATA_TABLE),
        );
        let Some(snapshot_row) = client.query_opt(&summary_query, &[&snapshot_id])? else {
            return Ok(None);
        };
        let model: Option<String> = snapshot_row.get("semantic_model");
        let dimension: Option<String> = snapshot_row.get("semantic_dimension");
        let publication: Option<String> = snapshot_row.get("semantic_publication");
        let semantic_publication =
            model.filter(|model| !model.trim().is_empty()).and_then(|model_id| {
                let raw_dimension = dimension?;
                let dimension = raw_dimension.parse::<usize>().ok()?;
                // The publisher uses canonical positive dimensions in marker keys.
                (dimension > 0 && dimension.to_string() == raw_dimension).then_some(
                    BaselineSemanticPublication {
                        model_id,
                        dimension,
                        complete: publication.as_deref() == Some("complete"),
                    },
                )
            });
        let mut snapshot = snapshot_record_from_metadata_row(snapshot_row);
        let summary = effective_snapshot_summary(&mut *client, self, snapshot_id)?;
        snapshot.files = summary.total_files;
        snapshot.documents = summary.total_documents;
        let collections = summary.collections;

        Ok(Some(BaselineSnapshotDetails { snapshot, collections, semantic_publication }))
    }

    /// Every snapshot and head, without a limit and without counting files.
    ///
    /// One REPEATABLE READ transaction, so the heads describe the same catalogue the snapshots
    /// do: a plan built from the two must not see a head pointing at a snapshot it never listed.
    pub fn snapshot_catalog(&self) -> Result<BaselineSnapshotCatalog, SearchError> {
        self.check_storage_readiness()?;
        let mut client = self.connect()?;
        let mut tx = client
            .build_transaction()
            .isolation_level(postgres::IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()?;
        let catalog = load_snapshot_catalog(&mut tx, self)?;
        tx.commit()?;
        Ok(catalog)
    }

    /// Size and rows per snapshot of the tables compaction frees space in.
    ///
    /// `pg_total_relation_size`, not `pg_relation_size`: the GIN and `snapshot_id` indexes of
    /// `serving_lexical` are freed with its rows and are a large share of what it occupies.
    /// Counting reads every row, so the cost grows with the tables.
    pub fn serving_footprint(&self) -> Result<BaselineServingFootprint, SearchError> {
        self.check_storage_readiness()?;
        let mut client = self.connect()?;
        let mut footprint = BaselineServingFootprint { tables: Vec::new(), missing: Vec::new() };
        for table in ["serving_lexical", "serving_semantic", "snapshot_files", "snapshot_deletions"]
        {
            if !self.storage_table_exists(&mut *client, table)? {
                footprint.missing.push(table.to_owned());
                continue;
            }
            let total_bytes: i64 = client
                .query_one(
                    "SELECT pg_total_relation_size(to_regclass($1::TEXT))",
                    &[&self.table(table)],
                )?
                .get(0);
            let rows_by_snapshot = client
                .query(
                    &format!(
                        "SELECT snapshot_id, count(*)::BIGINT FROM {} GROUP BY snapshot_id",
                        self.table(table)
                    ),
                    &[],
                )?
                .into_iter()
                .map(|row| (row.get::<_, String>(0), row.get::<_, i64>(1).max(0) as u64))
                .collect();
            footprint.tables.push(BaselineTableFootprint {
                table: table.to_owned(),
                total_bytes: total_bytes.max(0) as u64,
                rows_by_snapshot,
            });
        }
        Ok(footprint)
    }

    /// Makes a snapshot standalone: its file rows become its whole visible map, its parent link
    /// goes, and nothing it serves changes.
    ///
    /// REPEATABLE READ with the row locked first: the map is read from one state of the chain,
    /// and a snapshot republished or flattened since that state is a serialization failure —
    /// reported by name, with nothing written — rather than a copy of a chain that no longer
    /// exists. Deletions, serving rows, completeness marks and heads stay as they are: the
    /// deletions of a root shadow nothing outside it, and still shadow its own files as before.
    pub fn flatten_snapshot(&self, snapshot_id: &str) -> Result<FlattenOutcome, SearchError> {
        self.check_storage_readiness()?;
        let mut client = self.connect()?;
        let flattened = (|| {
            let mut tx = client
                .build_transaction()
                .isolation_level(postgres::IsolationLevel::RepeatableRead)
                .start()?;
            let Some(row) = tx.query_opt(
                &format!(
                    "SELECT parent_snapshot_id FROM {} WHERE id = $1 FOR UPDATE",
                    self.table("snapshots")
                ),
                &[&snapshot_id],
            )?
            else {
                return Ok(FlattenOutcome::Missing);
            };
            if row.get::<_, Option<String>>(0).is_none() {
                return Ok(FlattenOutcome::AlreadyStandalone);
            }
            let visible = materialize_visible_snapshot_file_map(&mut tx, self, snapshot_id)?;
            let own: HashSet<VisibleFileKey> = load_snapshot_file_rows(&mut tx, self, snapshot_id)?
                .iter()
                .map(VisibleSnapshotFile::key)
                .collect();
            let inherited: Vec<SnapshotFileRow> = visible
                .into_values()
                .filter(|file| !own.contains(&file.key()))
                .map(|file| SnapshotFileRow {
                    snapshot_id: snapshot_id.to_owned(),
                    collection: file.collection,
                    root_id: file.root_id,
                    path: file.path,
                    file_fingerprint: file.file_fingerprint,
                    document_count: file.document_count as i32,
                    file_object_id: file.file_object_id,
                })
                .collect();
            insert_snapshot_file_rows(&mut tx, self, &inherited)?;
            tx.execute(
                &format!(
                    "UPDATE {} SET parent_snapshot_id = NULL WHERE id = $1",
                    self.table("snapshots")
                ),
                &[&snapshot_id],
            )?;
            tx.commit()?;
            Ok(FlattenOutcome::Flattened { inherited_files: inherited.len() })
        })();
        flattened.map_err(|error: SearchError| {
            if has_sql_state(&error, "40001") {
                SearchError::named(
                    reason::SNAPSHOT_CHANGED_WHILE_COMPACTING,
                    format!(
                        "snapshot '{snapshot_id}' changed while being made standalone; nothing \
                         was changed for it; run prune again"
                    ),
                )
            } else {
                error
            }
        })
    }

    /// Deletes a snapshot and, by cascade, every row it owns — unless a head points at it.
    ///
    /// The head is checked under the snapshot's row lock, so a head that moved onto it after
    /// planning keeps it. Only its own completeness mark goes, by its exact key: a pattern would
    /// also take the mark of an id that differs by a `_`. A child published after planning is
    /// caught by the parent link and reported by name; nothing of this snapshot is deleted then.
    pub fn delete_snapshot(&self, snapshot_id: &str) -> Result<DeleteOutcome, SearchError> {
        self.check_storage_readiness()?;
        let mut client = self.connect()?;
        let deleted = (|| {
            let mut tx = client.transaction()?;
            let locked = tx.query_opt(
                &format!("SELECT 1 FROM {} WHERE id = $1 FOR UPDATE", self.table("snapshots")),
                &[&snapshot_id],
            )?;
            if locked.is_none() {
                return Ok(DeleteOutcome::Missing);
            }
            let head = tx.query_opt(
                &format!("SELECT 1 FROM {} WHERE snapshot_id = $1", self.table("snapshot_heads")),
                &[&snapshot_id],
            )?;
            if head.is_some() {
                return Ok(DeleteOutcome::IsHead);
            }
            if let Some((model_id, dimension)) = read_embedding_identity_in(&mut tx, self)? {
                tx.execute(
                    &format!(
                        "DELETE FROM {} WHERE setting = $1",
                        self.table(SCHEMA_METADATA_TABLE)
                    ),
                    &[&semantic_publication_setting(snapshot_id, &model_id, dimension)],
                )?;
            }
            tx.execute(
                &format!("DELETE FROM {} WHERE id = $1", self.table("snapshots")),
                &[&snapshot_id],
            )?;
            tx.commit()?;
            Ok(DeleteOutcome::Deleted)
        })();
        deleted.map_err(|error: SearchError| {
            if has_sql_state(&error, "23503") {
                SearchError::named(
                    reason::SNAPSHOT_STILL_REFERENCED,
                    format!(
                        "snapshot '{snapshot_id}' is still the parent of a snapshot published \
                         after planning; nothing more was deleted; run prune again"
                    ),
                )
            } else {
                error
            }
        })
    }

    #[cfg(feature = "test-seams")]
    pub fn execute_sql_for_test(&self, sql: &str) -> Result<(), SearchError> {
        self.connect()?.batch_execute(sql)?;
        Ok(())
    }

    #[cfg(feature = "test-seams")]
    pub fn query_text_for_test(&self, sql: &str) -> Result<Vec<Vec<Option<String>>>, SearchError> {
        Ok(self
            .connect()?
            .query(sql, &[])?
            .into_iter()
            .map(|row| (0..row.len()).map(|column| row.get::<_, Option<String>>(column)).collect())
            .collect())
    }

    pub fn list_file_objects(
        &self,
        collection: Option<&str>,
        limit: usize,
    ) -> Result<Vec<BaselineFileObjectRecord>, SearchError> {
        self.check_storage_readiness()?;
        let mut client = self.connect()?;
        let limit = limit.clamp(1, 200) as i64;
        let collection =
            collection.map(str::trim).filter(|value| !value.is_empty()).map(ToOwned::to_owned);

        let mut query = format!(
            "SELECT fo.id,
                    fo.collection,
                    fo.file_fingerprint,
                    fo.document_count,
                    COUNT(DISTINCT sf.snapshot_id) AS snapshots
             FROM {} fo
             LEFT JOIN {} sf ON sf.file_object_id = fo.id
             WHERE 1 = 1",
            self.table("file_objects"),
            self.table("snapshot_files"),
        );
        let mut params = Vec::<&(dyn postgres::types::ToSql + Sync)>::new();
        if let Some(collection) = collection.as_ref() {
            query.push_str(&format!(" AND fo.collection = ${}", params.len() + 1));
            params.push(collection);
        }
        query.push_str(
            " GROUP BY fo.id, fo.collection, fo.file_fingerprint, fo.document_count
              ORDER BY snapshots DESC, fo.collection, fo.id",
        );
        query.push_str(&format!(" LIMIT ${}", params.len() + 1));
        params.push(&limit);

        Ok(client.query(&query, &params)?.into_iter().map(file_object_record_from_row).collect())
    }

    pub fn file_object_details(
        &self,
        file_object_id: &str,
    ) -> Result<Option<BaselineFileObjectDetails>, SearchError> {
        self.check_storage_readiness()?;
        let mut client = self.connect()?;
        let summary_query = format!(
            "SELECT fo.id,
                    fo.collection,
                    fo.file_fingerprint,
                    fo.document_count,
                    COUNT(DISTINCT sf.snapshot_id) AS snapshots
             FROM {} fo
             LEFT JOIN {} sf ON sf.file_object_id = fo.id
             WHERE fo.id = $1
             GROUP BY fo.id, fo.collection, fo.file_fingerprint, fo.document_count
             LIMIT 1",
            self.table("file_objects"),
            self.table("snapshot_files"),
        );
        let Some(file_object_row) = client.query_opt(&summary_query, &[&file_object_id])? else {
            return Ok(None);
        };

        let references_query = format!(
            "SELECT snapshot_id, root_id, path
             FROM {}
             WHERE file_object_id = $1
             ORDER BY snapshot_id, root_id, path",
            self.table("snapshot_files")
        );
        let references = client
            .query(&references_query, &[&file_object_id])?
            .into_iter()
            .map(|row| BaselineFileObjectReference {
                snapshot_id: row.get("snapshot_id"),
                root_id: row.get("root_id"),
                path: row.get("path"),
            })
            .collect();

        Ok(Some(BaselineFileObjectDetails {
            file_object: file_object_record_from_row(file_object_row),
            references,
        }))
    }

    pub fn store_embeddings(
        &self,
        model_id: &str,
        dimension: usize,
        embeddings: &[(String, Vec<f32>)],
    ) -> Result<BaselineEmbeddingStats, SearchError> {
        self.check_embedding_claim_model(model_id)?;
        self.check_storage_readiness()?;
        if embeddings.is_empty() {
            return Ok(BaselineEmbeddingStats { stored: 0, reused: 0 });
        }

        let mut client = self.connect()?;
        let mut tx = client.transaction()?;
        let insert = format!(
            "INSERT INTO {} (embedding_key, model_id, dimension, embedding)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (embedding_key, model_id, dimension) DO NOTHING",
            self.table("semantic_embeddings")
        );

        let mut stored = 0usize;
        let mut seen = HashSet::new();
        for (embedding_key, embedding) in embeddings {
            if !seen.insert(embedding_key.as_str()) {
                continue;
            }
            let blob: Vec<u8> = embedding.iter().flat_map(|value| value.to_le_bytes()).collect();
            let inserted =
                tx.execute(&insert, &[&embedding_key, &model_id, &(dimension as i32), &blob])?;
            stored += inserted as usize;
        }

        tx.commit()?;
        Ok(BaselineEmbeddingStats { stored, reused: seen.len().saturating_sub(stored) })
    }

    pub fn load_embeddings(
        &self,
        embedding_keys: &[String],
        model_id: &str,
        dimension: usize,
    ) -> Result<HashMap<String, Vec<f32>>, SearchError> {
        self.check_embedding_claim_model(model_id)?;
        self.check_storage_readiness()?;
        let mut client = self.connect()?;
        load_embeddings_from_client(&mut *client, self, embedding_keys, model_id, dimension)
    }

    pub fn list_embedding_models(
        &self,
        model_id: Option<&str>,
        dimension: Option<usize>,
    ) -> Result<Vec<BaselineEmbeddingModelRecord>, SearchError> {
        self.check_storage_readiness()?;
        let mut client = self.connect()?;
        let model_id =
            model_id.map(str::trim).filter(|value| !value.is_empty()).map(ToOwned::to_owned);
        let dimension = dimension.map(|value| value as i32);

        let mut query = format!(
            "SELECT model_id, dimension, COUNT(*) AS embeddings
             FROM {}
             WHERE 1 = 1",
            self.table("semantic_embeddings")
        );
        let mut params = Vec::<&(dyn postgres::types::ToSql + Sync)>::new();
        if let Some(model_id) = model_id.as_ref() {
            query.push_str(&format!(" AND model_id = ${}", params.len() + 1));
            params.push(model_id);
        }
        if let Some(dimension) = dimension.as_ref() {
            query.push_str(&format!(" AND dimension = ${}", params.len() + 1));
            params.push(dimension);
        }
        query.push_str(" GROUP BY model_id, dimension ORDER BY model_id, dimension");

        Ok(client
            .query(&query, &params)?
            .into_iter()
            .map(|row| BaselineEmbeddingModelRecord {
                model_id: row.get("model_id"),
                dimension: row.get::<_, i32>("dimension") as usize,
                embeddings: row.get::<_, i64>("embeddings") as usize,
            })
            .collect())
    }

    pub fn embedding_coverage(
        &self,
        model_id: Option<&str>,
        dimension: Option<usize>,
    ) -> Result<Vec<BaselineEmbeddingCoverageRecord>, SearchError> {
        self.check_storage_readiness()?;
        let mut client = self.connect()?;
        let active_keys = collect_active_embedding_keys(&mut *client, self)?;
        let active_payloads = active_keys.len();
        let models = self.list_embedding_models(model_id, dimension)?;
        if models.is_empty() {
            return Ok(Vec::new());
        }

        let model_id =
            model_id.map(str::trim).filter(|value| !value.is_empty()).map(ToOwned::to_owned);
        let dimension = dimension.map(|value| value as i32);
        let mut query = format!(
            "SELECT embedding_key, model_id, dimension
             FROM {}
             WHERE 1 = 1",
            self.table("semantic_embeddings")
        );
        let mut params = Vec::<&(dyn postgres::types::ToSql + Sync)>::new();
        if let Some(model_id) = model_id.as_ref() {
            query.push_str(&format!(" AND model_id = ${}", params.len() + 1));
            params.push(model_id);
        }
        if let Some(dimension) = dimension.as_ref() {
            query.push_str(&format!(" AND dimension = ${}", params.len() + 1));
            params.push(dimension);
        }

        let mut covered = HashMap::<(String, usize), HashSet<String>>::new();
        for row in client.query(&query, &params)? {
            let embedding_key: String = row.get("embedding_key");
            if !active_keys.contains(&embedding_key) {
                continue;
            }
            let model_id: String = row.get("model_id");
            let dimension = row.get::<_, i32>("dimension") as usize;
            covered.entry((model_id, dimension)).or_default().insert(embedding_key);
        }

        Ok(models
            .into_iter()
            .map(|model| {
                let covered_payloads = covered
                    .remove(&(model.model_id.clone(), model.dimension))
                    .map(|keys| keys.len())
                    .unwrap_or(0);
                BaselineEmbeddingCoverageRecord {
                    model_id: model.model_id,
                    dimension: model.dimension,
                    active_payloads,
                    covered_payloads,
                    embeddings: model.embeddings,
                }
            })
            .collect())
    }

    pub fn garbage_collect(&self, execute: bool) -> Result<BaselineGcReport, SearchError> {
        self.check_storage_readiness()?;
        let mut client = self.connect()?;
        let active_keys = collect_active_embedding_keys(&mut *client, self)?;

        let orphan_file_object_ids = query_string_column(
            &mut *client,
            &format!(
                "SELECT fo.id
                 FROM {} fo
                 LEFT JOIN {} sf ON sf.file_object_id = fo.id
                 WHERE sf.file_object_id IS NULL
                 ORDER BY fo.id",
                self.table("file_objects"),
                self.table("snapshot_files"),
            ),
            &[],
        )?;

        let orphan_file_object_item_rows = client.query(
            &format!(
                "SELECT foi.file_object_id
                 FROM {} foi
                 LEFT JOIN {} fo ON fo.id = foi.file_object_id
                 WHERE fo.id IS NULL
                 ORDER BY foi.file_object_id, foi.ordinal",
                self.table("file_object_items"),
                self.table("file_objects"),
            ),
            &[],
        )?;
        let orphan_file_object_items = orphan_file_object_item_rows.len();
        let orphan_file_object_item_ids = orphan_file_object_item_rows
            .into_iter()
            .map(|row| row.get::<_, String>("file_object_id"))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();

        let orphan_semantic_embedding_rows = client.query(
            &format!(
                "SELECT embedding_key
                 FROM {}
                 ORDER BY embedding_key",
                self.table("semantic_embeddings")
            ),
            &[],
        )?;
        let orphan_semantic_embeddings = orphan_semantic_embedding_rows
            .iter()
            .filter(|row| !active_keys.contains(row.get::<_, String>("embedding_key").as_str()))
            .count();
        let orphan_semantic_embedding_keys = orphan_semantic_embedding_rows
            .into_iter()
            .map(|row| row.get::<_, String>("embedding_key"))
            .filter(|key| !active_keys.contains(key))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();

        let orphan_content_objects: i64 = client
            .query_one(
                &format!(
                    "SELECT count(*)::BIGINT FROM {} co
                     WHERE NOT EXISTS (
                         SELECT 1 FROM {} foi
                         JOIN {} sf ON sf.file_object_id = foi.file_object_id
                         WHERE foi.content_hash = co.content_hash
                     )",
                    self.table("content_objects"),
                    self.table("file_object_items"),
                    self.table("snapshot_files"),
                ),
                &[],
            )?
            .get(0);

        let mut report = BaselineGcReport {
            orphan_file_objects: orphan_file_object_ids.len(),
            orphan_file_object_items,
            orphan_semantic_embeddings,
            orphan_content_objects: orphan_content_objects.max(0) as usize,
            deleted_file_objects: 0,
            deleted_file_object_items: 0,
            deleted_semantic_embeddings: 0,
            deleted_content_objects: 0,
        };

        if !execute {
            return Ok(report);
        }

        let mut tx = client.transaction()?;
        if !orphan_file_object_item_ids.is_empty() {
            let delete = format!(
                "DELETE FROM {}
                 WHERE file_object_id = ANY($1)",
                self.table("file_object_items")
            );
            report.deleted_file_object_items =
                tx.execute(&delete, &[&orphan_file_object_item_ids])? as usize;
        }
        if !orphan_file_object_ids.is_empty() {
            let delete = format!(
                "DELETE FROM {}
                 WHERE id = ANY($1)",
                self.table("file_objects")
            );
            report.deleted_file_objects = tx.execute(&delete, &[&orphan_file_object_ids])? as usize;
        }
        // After the file objects, whose items held the content: decided inside the transaction,
        // and a publish that has just reused a content object holds it through `RESTRICT` on
        // its item — this delete then fails and the collection is run again.
        report.deleted_content_objects = tx.execute(
            &format!(
                "DELETE FROM {} co
                 WHERE NOT EXISTS (
                     SELECT 1 FROM {} foi WHERE foi.content_hash = co.content_hash
                 )",
                self.table("content_objects"),
                self.table("file_object_items"),
            ),
            &[],
        )? as usize;
        if !orphan_semantic_embedding_keys.is_empty() {
            let delete = format!(
                "DELETE FROM {}
                 WHERE embedding_key = ANY($1)",
                self.table("semantic_embeddings")
            );
            report.deleted_semantic_embeddings =
                tx.execute(&delete, &[&orphan_semantic_embedding_keys])? as usize;
        }
        tx.commit()?;

        Ok(report)
    }
}

impl PostgresBaselineAdapter {
    pub fn prune_superseded_serving(
        &self,
        corpus: &CorpusId,
        branch: &str,
        active_snapshot_id: &str,
        previous_head_id: &str,
        expected_previous_xmin: Option<&str>,
    ) -> Result<Option<SupersededServingCleanupReport>, SearchError> {
        serving_cleanup::prune_superseded_serving(
            self,
            corpus,
            branch,
            active_snapshot_id,
            previous_head_id,
            expected_previous_xmin,
        )
    }

    pub fn count_non_head_serving_snapshots(
        &self,
        corpus: &CorpusId,
    ) -> Result<usize, SearchError> {
        serving_cleanup::count_non_head_serving_snapshots(self, corpus)
    }

    pub fn is_superseded_serving_pruned(&self, snapshot_id: &str) -> Result<bool, SearchError> {
        serving_cleanup::is_superseded_serving_pruned(self, snapshot_id)
    }
}
