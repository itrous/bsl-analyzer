use super::*;

impl SnapshotPublisher for PostgresBaselineAdapter {
    fn publish_snapshot(
        &self,
        snapshot: &Snapshot,
        metadata: &SnapshotPublishMetadata,
        documents: &[IndexedDocument],
    ) -> Result<SnapshotPublishStats, SearchError> {
        if snapshot.parent_id.as_ref().is_some_and(|parent| parent.0 == snapshot.id.0) {
            return Err(SearchError::ExternalBaseline(
                "snapshot cannot reference itself as parent".to_owned(),
            ));
        }

        // Before the readiness check, which connects: an identity this baseline cannot share is
        // refused without touching the database at all.
        ensure_the_roots_mean_the_same_elsewhere(documents)?;
        crate::publish::validate_source_span_layout(documents, self.token_layout_claim.is_some())?;
        if let Some((version, claim)) = &self.token_layout_claim {
            self.ensure_token_layout_claim(version, claim)?;
        }

        self.check_storage_readiness()?;

        let mut phase_timings = SnapshotPublishPhaseTimings::default();
        let grouping_started = Instant::now();
        let file_groups = group_documents_by_file(documents);
        phase_timings.grouping = grouping_started.elapsed();

        let mut client = self.connect()?;
        let mut tx = client.transaction()?;

        let upsert_snapshot = format!(
            "INSERT INTO {} (id, corpus, fingerprint, parent_snapshot_id, branch, commit_sha)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (id) DO UPDATE SET
                corpus = EXCLUDED.corpus,
                fingerprint = EXCLUDED.fingerprint,
                parent_snapshot_id = EXCLUDED.parent_snapshot_id,
                branch = EXCLUDED.branch,
                commit_sha = EXCLUDED.commit_sha",
            self.table("snapshots")
        );
        let parent_id = snapshot.parent_id.as_ref().map(|value| value.0.as_str());
        tx.execute(
            &upsert_snapshot,
            &[
                &snapshot.id.0,
                &snapshot.corpus.as_str(),
                &snapshot.fingerprint,
                &parent_id,
                &metadata.branch.as_deref(),
                &metadata.commit.as_deref(),
            ],
        )
        .map_err(|error| {
            let parent_gone = error.as_db_error().is_some_and(|db| {
                db.code().code() == "23503" && db.constraint() == Some("snapshots_parent_fk")
            });
            if parent_gone {
                SearchError::named(
                    reason::PARENT_SNAPSHOT_MISSING,
                    format!(
                        "parent snapshot '{}' does not exist; it may have been deleted by \
                         `search baseline admin prune`; publish again to pick the current parent",
                        parent_id.unwrap_or_default()
                    ),
                )
            } else {
                SearchError::from(error)
            }
        })?;

        let delete_snapshot_files =
            format!("DELETE FROM {} WHERE snapshot_id = $1", self.table("snapshot_files"));
        tx.execute(&delete_snapshot_files, &[&snapshot.id.0])?;
        let delete_snapshot_deletions =
            format!("DELETE FROM {} WHERE snapshot_id = $1", self.table("snapshot_deletions"));
        tx.execute(&delete_snapshot_deletions, &[&snapshot.id.0])?;
        invalidate_semantic_publication_for_snapshot(&mut tx, self, &snapshot.id.0)?;

        let parent_files = if let Some(parent_id) = snapshot.parent_id.as_ref() {
            materialize_visible_snapshot_file_map(&mut tx, self, &parent_id.0)?
        } else {
            BTreeMap::new()
        };

        let mut stats = SnapshotPublishStats::default();
        let mut remaining_parent_files = parent_files;
        let mut snapshot_file_rows = Vec::new();
        let mut snapshot_deletion_rows = Vec::new();
        let normalized_content_started = Instant::now();
        for file_group in &file_groups {
            let file_key = (
                file_group.collection.clone(),
                file_group.root_id.clone(),
                file_group.path.clone(),
            );
            let parent_entry = remaining_parent_files.remove(&file_key);
            if parent_entry
                .as_ref()
                .is_some_and(|parent| parent.file_fingerprint == file_group.file_fingerprint)
            {
                stats.reused_files += 1;
                stats.reused_documents += file_group.documents.len();
                continue;
            }

            let file_object_id =
                file_object_id_for(&file_group.collection, &file_group.file_fingerprint);
            let inserted = try_insert_file_object(&mut tx, self, &file_object_id, file_group)?;
            snapshot_file_rows.push(SnapshotFileRow {
                snapshot_id: snapshot.id.0.clone(),
                collection: file_group.collection.clone(),
                root_id: file_group.root_id.clone(),
                path: file_group.path.clone(),
                file_fingerprint: file_group.file_fingerprint.clone(),
                document_count: file_group.documents.len() as i32,
                file_object_id,
            });
            stats.written_files += 1;
            stats.written_documents += file_group.documents.len();
            if !inserted {
                tracing::trace!(
                    collection = %file_group.collection,
                    path = %file_group.path,
                    documents = file_group.documents.len(),
                    "reused existing file object during snapshot publish"
                );
            }
        }

        for ((collection, root_id, path), _) in remaining_parent_files {
            snapshot_deletion_rows.push(SnapshotDeletionRow {
                snapshot_id: snapshot.id.0.clone(),
                collection,
                root_id,
                path,
            });
            stats.deleted_files += 1;
        }

        insert_snapshot_file_rows(&mut tx, self, &snapshot_file_rows)?;
        insert_snapshot_deletion_rows(&mut tx, self, &snapshot_deletion_rows)?;
        phase_timings.normalized_content = normalized_content_started.elapsed();

        let lexical_started = Instant::now();
        replace_serving_lexical_rows(&mut tx, self, &snapshot.id.0, &file_groups)?;
        phase_timings.lexical_rebuild = lexical_started.elapsed();

        let final_activation_started = Instant::now();
        if let Some(branch) = metadata.branch.as_deref() {
            if let Some((prev_id, prev_xmin)) = serving_cleanup::activate_branch_head(
                &mut tx,
                self,
                &snapshot.corpus,
                branch,
                &snapshot.id.0,
            )? {
                stats.superseded_head = Some(prev_id);
                stats.superseded_head_xmin = Some(prev_xmin);
            }
        }

        tx.commit()?;
        phase_timings.final_activation = final_activation_started.elapsed();
        log_snapshot_publish_phase_timings(snapshot, &phase_timings, &stats, documents.len());
        Ok(stats)
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct SnapshotPublishPhaseTimings {
    pub(super) grouping: Duration,
    pub(super) normalized_content: Duration,
    pub(super) lexical_rebuild: Duration,
    pub(super) final_activation: Duration,
}

#[derive(Debug, Clone, Default)]
pub(super) struct SemanticPublishPhaseTimings {
    pub(super) ancestry_materialization: Duration,
    pub(super) parent_copy: Duration,
    pub(super) changed_recompute: Duration,
    pub(super) final_sync: Duration,
}

#[derive(Debug, Clone, Default)]
pub(super) struct SemanticPublishLogStats {
    pub(super) copied_rows: usize,
    pub(super) inserted_rows: usize,
    pub(super) missing_embeddings: usize,
    pub(super) changed_files: usize,
    pub(super) changed_rows: usize,
    pub(super) deleted_paths: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SemanticPublishPlan {
    pub(super) strategy: SemanticPublishStrategy,
    pub(super) changed_paths: BTreeSet<VisibleFileKey>,
    pub(super) deleted_paths: BTreeSet<VisibleFileKey>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SemanticPublishStrategy {
    CurrentSnapshotOnly,
    IncrementalFromParent { parent_snapshot_id: String },
    FullRebuild,
}

impl SemanticPublishStrategy {
    pub(super) fn label(&self) -> &'static str {
        match self {
            Self::CurrentSnapshotOnly => "current_snapshot_only",
            Self::IncrementalFromParent { .. } => "incremental_copy_forward",
            Self::FullRebuild => "full_rebuild",
        }
    }

    pub(super) fn parent_snapshot_id(&self) -> Option<&str> {
        match self {
            Self::IncrementalFromParent { parent_snapshot_id } => Some(parent_snapshot_id.as_str()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct PublishedFileGroup {
    pub(super) collection: String,
    pub(super) root_id: String,
    pub(super) path: String,
    pub(super) file_fingerprint: String,
    pub(super) documents: Vec<IndexedDocument>,
}

#[derive(Debug, Clone)]
pub(super) struct VisibleSnapshotFile {
    pub(super) collection: String,
    /// The source root this file belongs to, read from the column the schema now keys by.
    ///
    /// Half of the file's identity, not a label on it: the same relative path under two roots
    /// is two different files, so a row that loses this field silently becomes the other one.
    pub(super) root_id: String,
    pub(super) path: String,
    pub(super) file_fingerprint: String,
    pub(super) document_count: usize,
    pub(super) file_object_id: String,
}

/// What makes one visible file distinct from another within a snapshot's ancestry:
/// collection, the source root, and the path relative to that root.
///
/// The root is part of it because an extension repeats the configuration's directory layout,
/// so the same relative path names a different file under each root. Without it a deletion
/// recorded for one root shadows the live file of another.
pub(super) type VisibleFileKey = (String, String, String);

impl VisibleSnapshotFile {
    pub(super) fn key(&self) -> VisibleFileKey {
        (self.collection.clone(), self.root_id.clone(), self.path.clone())
    }
}

#[derive(Debug, Clone)]
pub(super) struct FileObjectItem {
    pub(super) symbol_name: String,
    pub(super) kind: String,
    pub(super) line_start: u32,
    pub(super) line_end: u32,
    pub(super) text: String,
    pub(super) content_hash: String,
    pub(super) graph_context: Option<String>,
    pub(super) source_span: Option<SourceSpan>,
}

#[derive(Debug, Clone)]
pub(super) struct ContentObjectRow {
    pub(super) content_hash: String,
    pub(super) text: String,
}

#[derive(Debug, Clone)]
pub(super) struct FileObjectItemRow {
    pub(super) file_object_id: String,
    pub(super) ordinal: i32,
    pub(super) symbol_name: String,
    pub(super) kind: String,
    pub(super) line_start: i32,
    pub(super) line_end: i32,
    pub(super) content_hash: String,
    pub(super) graph_context: Option<String>,
    pub(super) source_span: Option<SourceSpan>,
}

#[derive(Debug, Clone)]
pub(super) struct FileObjectPartRow {
    pub(super) file_object_id: String,
    pub(super) ordinal: i32,
    pub(super) source_span: SourceSpan,
}

pub(super) fn source_span_from_row(row: &Row) -> Result<SourceSpan, SearchError> {
    let missing = || {
        SearchError::ExternalBaseline(
            "token_layout_provenance_missing: file object part row is incomplete".to_owned(),
        )
    };
    let parent_symbol = row.try_get::<_, Option<String>>("parent_symbol")?.ok_or_else(missing)?;
    let to_u32 = |column: &str| -> Result<u32, SearchError> {
        let value = row.try_get::<_, Option<i64>>(column)?.ok_or_else(missing)?;
        u32::try_from(value).map_err(|_| missing())
    };
    Ok(SourceSpan {
        parent_symbol,
        byte_start: to_u32("byte_start")?,
        byte_end: to_u32("byte_end")?,
        parent_byte_start: to_u32("parent_byte_start")?,
        parent_byte_end: to_u32("parent_byte_end")?,
        part_index: to_u32("part_index")?,
        part_count: to_u32("part_count")?,
    })
}

#[derive(Debug, Clone)]
pub(super) struct SnapshotFileRow {
    pub(super) snapshot_id: String,
    pub(super) collection: String,
    pub(super) root_id: String,
    pub(super) path: String,
    pub(super) file_fingerprint: String,
    pub(super) document_count: i32,
    pub(super) file_object_id: String,
}

#[derive(Debug, Clone)]
pub(super) struct SnapshotDeletionRow {
    pub(super) snapshot_id: String,
    pub(super) collection: String,
    pub(super) root_id: String,
    pub(super) path: String,
}

#[derive(Debug, Clone)]
pub(super) struct ServingLexicalRow {
    pub(super) snapshot_id: String,
    pub(super) collection: String,
    pub(super) root_id: String,
    pub(super) path: String,
    pub(super) ordinal: i32,
    pub(super) symbol_name: String,
    pub(super) kind: String,
    pub(super) line_start: i32,
    pub(super) line_end: i32,
    pub(super) text: String,
}

#[derive(Debug, Clone)]
pub(super) struct PendingSemanticRow {
    pub(super) collection: String,
    pub(super) root_id: String,
    pub(super) path: String,
    pub(super) ordinal: i32,
    pub(super) symbol_name: String,
    pub(super) kind: String,
    pub(super) line_start: i32,
    pub(super) line_end: i32,
    pub(super) embedding_key: String,
}

#[derive(Debug, Clone)]
pub(super) struct ServingSemanticRow {
    pub(super) collection: String,
    pub(super) root_id: String,
    pub(super) path: String,
    pub(super) ordinal: i32,
    pub(super) symbol_name: String,
    pub(super) kind: String,
    pub(super) line_start: i32,
    pub(super) line_end: i32,
    pub(super) vector_text: String,
}

#[derive(Debug, Clone, Default)]
pub(super) struct PreparedSemanticRows {
    pub(super) rows: Vec<ServingSemanticRow>,
    pub(super) missing_embeddings: usize,
}

#[derive(Debug, Clone)]
pub(super) struct EffectiveSnapshotSummary {
    pub(super) total_files: usize,
    pub(super) total_documents: usize,
    pub(super) collections: Vec<BaselineCollectionRecord>,
}

pub(super) fn group_documents_by_file(documents: &[IndexedDocument]) -> Vec<PublishedFileGroup> {
    let mut grouped = BTreeMap::<VisibleFileKey, Vec<IndexedDocument>>::new();
    for document in documents {
        grouped
            .entry((document.collection.clone(), document.root_id.clone(), document.path.clone()))
            .or_default()
            .push(document.clone());
    }

    grouped
        .into_iter()
        .map(|((collection, root_id, path), mut documents)| {
            documents.sort_by(|lhs, rhs| {
                (
                    lhs.line_start,
                    lhs.line_end,
                    lhs.symbol_name.as_str(),
                    lhs.kind.as_str(),
                    lhs.content_hash.as_str(),
                )
                    .cmp(&(
                        rhs.line_start,
                        rhs.line_end,
                        rhs.symbol_name.as_str(),
                        rhs.kind.as_str(),
                        rhs.content_hash.as_str(),
                    ))
            });
            let file_fingerprint = fingerprint_file_documents(&documents);
            PublishedFileGroup { collection, root_id, path, file_fingerprint, documents }
        })
        .collect()
}

pub(super) fn fingerprint_file_documents(documents: &[IndexedDocument]) -> String {
    let mut hasher = blake3::Hasher::new();
    for document in documents {
        hasher.update(document.collection.as_bytes());
        hasher.update(&[0]);
        hasher.update(document.path.as_bytes());
        hasher.update(&[0]);
        hasher.update(document.symbol_name.as_bytes());
        hasher.update(&[0]);
        hasher.update(document.kind.as_bytes());
        hasher.update(&document.line_start.to_le_bytes());
        hasher.update(&document.line_end.to_le_bytes());
        hasher.update(document.content_hash.as_bytes());
        hasher.update(&[0]);
        hasher.update(document.text.as_bytes());
        hasher.update(&[0]);
        // graph_context is folded into the embedding text (and thus the embedding
        // key), so a context-only change must invalidate file-object reuse — else
        // the reused row keeps stale context and its recomputed key no longer
        // matches the freshly stored embedding.
        match document.graph_context.as_deref() {
            Some(context) => {
                hasher.update(&[1]);
                hasher.update(context.as_bytes());
            }
            None => {
                hasher.update(&[0]);
            }
        }
        if let Some(span) = &document.source_span {
            hasher.update(&[1]);
            hasher.update(span.parent_symbol.as_bytes());
            hasher.update(&span.byte_start.to_le_bytes());
            hasher.update(&span.byte_end.to_le_bytes());
            hasher.update(&span.parent_byte_start.to_le_bytes());
            hasher.update(&span.parent_byte_end.to_le_bytes());
            hasher.update(&span.part_index.to_le_bytes());
            hasher.update(&span.part_count.to_le_bytes());
        }
        hasher.update(&[0xff]);
    }
    hasher.finalize().to_hex().to_string()
}

pub(super) fn file_object_id_for(collection: &str, file_fingerprint: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(collection.as_bytes());
    hasher.update(&[0]);
    hasher.update(file_fingerprint.as_bytes());
    hasher.finalize().to_hex().to_string()
}

pub(super) fn try_insert_file_object(
    tx: &mut Transaction<'_>,
    adapter: &PostgresBaselineAdapter,
    file_object_id: &str,
    file_group: &PublishedFileGroup,
) -> Result<bool, SearchError> {
    let insert_file_object = format!(
        "INSERT INTO {} (id, collection, file_fingerprint, document_count)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (id) DO NOTHING",
        adapter.table("file_objects")
    );
    let inserted = tx.execute(
        &insert_file_object,
        &[
            &file_object_id,
            &file_group.collection,
            &file_group.file_fingerprint,
            &(file_group.documents.len() as i32),
        ],
    )?;
    if inserted == 0 {
        return Ok(false);
    }

    let mut content_rows = Vec::with_capacity(file_group.documents.len());
    let mut item_rows = Vec::with_capacity(file_group.documents.len());
    for (ordinal, document) in file_group.documents.iter().enumerate() {
        content_rows.push(ContentObjectRow {
            content_hash: document.content_hash.clone(),
            text: document.text.clone(),
        });
        item_rows.push(FileObjectItemRow {
            file_object_id: file_object_id.to_owned(),
            ordinal: ordinal as i32,
            symbol_name: document.symbol_name.clone(),
            kind: document.kind.clone(),
            line_start: document.line_start as i32,
            line_end: document.line_end as i32,
            content_hash: document.content_hash.clone(),
            graph_context: document.graph_context.clone(),
            source_span: document.source_span.clone(),
        });
    }

    upsert_content_objects(tx, adapter, &content_rows)?;
    insert_file_object_items(tx, adapter, &item_rows)?;
    if adapter.token_layout_claim.is_some() {
        let part_rows = item_rows
            .iter()
            .enumerate()
            .filter_map(|(ordinal, row)| {
                row.source_span.clone().map(|source_span| FileObjectPartRow {
                    file_object_id: file_object_id.to_owned(),
                    ordinal: ordinal as i32,
                    source_span,
                })
            })
            .collect::<Vec<_>>();
        insert_file_object_parts(tx, adapter, &part_rows)?;
    }
    Ok(true)
}

pub(super) fn insert_file_object_parts(
    tx: &mut Transaction<'_>,
    adapter: &PostgresBaselineAdapter,
    rows: &[FileObjectPartRow],
) -> Result<(), SearchError> {
    for batch in rows.chunks(FILE_OBJECT_ITEM_BATCH_SIZE) {
        let mut values = Vec::with_capacity(batch.len());
        let mut params: Vec<&(dyn postgres::types::ToSql + Sync)> =
            Vec::with_capacity(batch.len() * 9);
        let numeric = batch
            .iter()
            .map(|row| {
                [
                    row.source_span.byte_start as i64,
                    row.source_span.byte_end as i64,
                    row.source_span.parent_byte_start as i64,
                    row.source_span.parent_byte_end as i64,
                    row.source_span.part_index as i64,
                    row.source_span.part_count as i64,
                ]
            })
            .collect::<Vec<_>>();
        for (index, row) in batch.iter().enumerate() {
            let base = index * 9;
            values.push(format!(
                "(${}, ${}, ${}, ${}, ${}, ${}, ${}, ${}, ${})",
                base + 1,
                base + 2,
                base + 3,
                base + 4,
                base + 5,
                base + 6,
                base + 7,
                base + 8,
                base + 9
            ));
            params.push(&row.file_object_id);
            params.push(&row.ordinal);
            params.push(&row.source_span.parent_symbol);
            params.push(&numeric[index][0]);
            params.push(&numeric[index][1]);
            params.push(&numeric[index][2]);
            params.push(&numeric[index][3]);
            params.push(&numeric[index][4]);
            params.push(&numeric[index][5]);
        }
        let query = format!(
            "INSERT INTO {} (
                file_object_id, ordinal, parent_symbol, byte_start, byte_end,
                parent_byte_start, parent_byte_end, part_index, part_count
             ) VALUES {}",
            adapter.table(TOKEN_LAYOUT_PARTS_TABLE),
            values.join(", ")
        );
        tx.execute(&query, &params)?;
    }
    Ok(())
}

pub(super) fn unique_content_object_rows(
    rows: &[ContentObjectRow],
) -> Result<Vec<&ContentObjectRow>, SearchError> {
    let mut seen = HashMap::with_capacity(rows.len());
    let mut unique_rows = Vec::with_capacity(rows.len());
    for row in rows {
        if let Some(existing) = seen.get(row.content_hash.as_str()) {
            if existing != &row.text {
                return Err(SearchError::ExternalBaseline(format!(
                    "content hash collision within publish batch: hash {} maps to multiple texts",
                    row.content_hash
                )));
            }
            continue;
        }

        seen.insert(row.content_hash.as_str(), row.text.as_str());
        unique_rows.push(row);
    }
    Ok(unique_rows)
}

pub(super) fn upsert_content_objects(
    tx: &mut Transaction<'_>,
    adapter: &PostgresBaselineAdapter,
    rows: &[ContentObjectRow],
) -> Result<(), SearchError> {
    if rows.is_empty() {
        return Ok(());
    }

    let unique_rows = unique_content_object_rows(rows)?;
    for batch in unique_rows.chunks(CONTENT_OBJECT_BATCH_SIZE) {
        let mut values = Vec::with_capacity(batch.len());
        let mut params: Vec<&(dyn postgres::types::ToSql + Sync)> =
            Vec::with_capacity(batch.len() * 2);
        for (index, row) in batch.iter().enumerate() {
            let base = index * 2;
            values.push(format!("(${}, ${})", base + 1, base + 2));
            params.push(&row.content_hash);
            params.push(&row.text);
        }
        let query = format!(
            "INSERT INTO {} (content_hash, text) VALUES {} \
             ON CONFLICT (content_hash) DO UPDATE SET text = EXCLUDED.text",
            adapter.table("content_objects"),
            values.join(", ")
        );
        tx.execute(&query, &params)?;
    }

    Ok(())
}

pub(super) fn insert_file_object_items(
    tx: &mut Transaction<'_>,
    adapter: &PostgresBaselineAdapter,
    rows: &[FileObjectItemRow],
) -> Result<(), SearchError> {
    if rows.is_empty() {
        return Ok(());
    }

    for batch in rows.chunks(FILE_OBJECT_ITEM_BATCH_SIZE) {
        let mut values = Vec::with_capacity(batch.len());
        let mut params: Vec<&(dyn postgres::types::ToSql + Sync)> =
            Vec::with_capacity(batch.len() * 8);
        for (index, row) in batch.iter().enumerate() {
            let base = index * 8;
            values.push(format!(
                "(${}, ${}, ${}, ${}, ${}, ${}, ${}, ${})",
                base + 1,
                base + 2,
                base + 3,
                base + 4,
                base + 5,
                base + 6,
                base + 7,
                base + 8
            ));
            params.push(&row.file_object_id);
            params.push(&row.ordinal);
            params.push(&row.symbol_name);
            params.push(&row.kind);
            params.push(&row.line_start);
            params.push(&row.line_end);
            params.push(&row.content_hash);
            params.push(&row.graph_context);
        }
        let query = format!(
            "INSERT INTO {} (
                file_object_id, ordinal, symbol_name, kind, line_start, line_end, content_hash,
                graph_context
             ) VALUES {}",
            adapter.table("file_object_items"),
            values.join(", ")
        );
        tx.execute(&query, &params)?;
    }

    Ok(())
}

pub(super) fn insert_snapshot_file_rows(
    tx: &mut Transaction<'_>,
    adapter: &PostgresBaselineAdapter,
    rows: &[SnapshotFileRow],
) -> Result<(), SearchError> {
    if rows.is_empty() {
        return Ok(());
    }

    for batch in rows.chunks(SNAPSHOT_FILE_BATCH_SIZE) {
        let mut values = Vec::with_capacity(batch.len());
        let mut params: Vec<&(dyn postgres::types::ToSql + Sync)> =
            Vec::with_capacity(batch.len() * 7);
        for (index, row) in batch.iter().enumerate() {
            let base = index * 7;
            values.push(format!(
                "(${}, ${}, ${}, ${}, ${}, ${}, ${})",
                base + 1,
                base + 2,
                base + 3,
                base + 4,
                base + 5,
                base + 6,
                base + 7
            ));
            params.push(&row.snapshot_id);
            params.push(&row.collection);
            params.push(&row.root_id);
            params.push(&row.path);
            params.push(&row.file_fingerprint);
            params.push(&row.document_count);
            params.push(&row.file_object_id);
        }
        let query = format!(
            "INSERT INTO {} (
                snapshot_id, collection, root_id, path,
                file_fingerprint, document_count, file_object_id
             ) VALUES {}",
            adapter.table("snapshot_files"),
            values.join(", ")
        );
        tx.execute(&query, &params)?;
    }

    Ok(())
}

pub(super) fn insert_snapshot_deletion_rows(
    tx: &mut Transaction<'_>,
    adapter: &PostgresBaselineAdapter,
    rows: &[SnapshotDeletionRow],
) -> Result<(), SearchError> {
    if rows.is_empty() {
        return Ok(());
    }

    for batch in rows.chunks(SNAPSHOT_DELETION_BATCH_SIZE) {
        let mut values = Vec::with_capacity(batch.len());
        let mut params: Vec<&(dyn postgres::types::ToSql + Sync)> =
            Vec::with_capacity(batch.len() * 4);
        for (index, row) in batch.iter().enumerate() {
            let base = index * 4;
            values.push(format!("(${}, ${}, ${}, ${})", base + 1, base + 2, base + 3, base + 4));
            params.push(&row.snapshot_id);
            params.push(&row.collection);
            params.push(&row.root_id);
            params.push(&row.path);
        }
        let query = format!(
            "INSERT INTO {} (snapshot_id, collection, root_id, path) VALUES {}",
            adapter.table("snapshot_deletions"),
            values.join(", ")
        );
        tx.execute(&query, &params)?;
    }

    Ok(())
}

pub(super) fn replace_serving_lexical_rows(
    tx: &mut Transaction<'_>,
    adapter: &PostgresBaselineAdapter,
    snapshot_id: &str,
    file_groups: &[PublishedFileGroup],
) -> Result<(), SearchError> {
    let delete = format!("DELETE FROM {} WHERE snapshot_id = $1", adapter.table("serving_lexical"));
    tx.execute(&delete, &[&snapshot_id])?;

    let mut rows = Vec::new();
    for file_group in file_groups {
        for (ordinal, document) in file_group.documents.iter().enumerate() {
            rows.push(ServingLexicalRow {
                snapshot_id: snapshot_id.to_owned(),
                collection: file_group.collection.clone(),
                root_id: file_group.root_id.clone(),
                path: file_group.path.clone(),
                ordinal: ordinal as i32,
                symbol_name: document.symbol_name.clone(),
                kind: document.kind.clone(),
                line_start: document.line_start as i32,
                line_end: document.line_end as i32,
                text: document.text.clone(),
            });
        }
    }

    for batch in rows.chunks(SERVING_LEXICAL_BATCH_SIZE) {
        let mut values = Vec::with_capacity(batch.len());
        let mut params: Vec<&(dyn postgres::types::ToSql + Sync)> =
            Vec::with_capacity(batch.len() * 10);
        for (index, row) in batch.iter().enumerate() {
            let base = index * 10;
            values.push(format!(
                "(${}, ${}, ${}, ${}, ${}, ${}, ${}, ${}, ${}, ${}, to_tsvector('simple', ${}))",
                base + 1,
                base + 2,
                base + 3,
                base + 4,
                base + 5,
                base + 6,
                base + 7,
                base + 8,
                base + 9,
                base + 10,
                base + 10
            ));
            params.push(&row.snapshot_id);
            params.push(&row.collection);
            params.push(&row.root_id);
            params.push(&row.path);
            params.push(&row.ordinal);
            params.push(&row.symbol_name);
            params.push(&row.kind);
            params.push(&row.line_start);
            params.push(&row.line_end);
            params.push(&row.text);
        }
        let query = format!(
            "INSERT INTO {} (
                snapshot_id, collection, root_id, path, ordinal, symbol_name, kind,
                line_start, line_end, text, tsv
             ) VALUES {}",
            adapter.table("serving_lexical"),
            values.join(", ")
        );
        tx.execute(&query, &params)?;
    }
    Ok(())
}

pub(super) fn log_snapshot_publish_phase_timings(
    snapshot: &Snapshot,
    timings: &SnapshotPublishPhaseTimings,
    stats: &SnapshotPublishStats,
    total_documents: usize,
) {
    tracing::info!(
        snapshot_id = %snapshot.id.0,
        corpus = %snapshot.corpus.as_str(),
        total_documents,
        grouping_ms = timings.grouping.as_millis() as u64,
        normalized_content_ms = timings.normalized_content.as_millis() as u64,
        lexical_rebuild_ms = timings.lexical_rebuild.as_millis() as u64,
        final_activation_ms = timings.final_activation.as_millis() as u64,
        written_files = stats.written_files,
        reused_files = stats.reused_files,
        deleted_files = stats.deleted_files,
        written_documents = stats.written_documents,
        reused_documents = stats.reused_documents,
        "postgres snapshot publish phase timings"
    );
}

pub(super) fn log_semantic_publish_phase_timings(
    snapshot_id: &str,
    model_id: &str,
    dimension: usize,
    strategy: &SemanticPublishStrategy,
    timings: &SemanticPublishPhaseTimings,
    stats: &SemanticPublishLogStats,
) {
    let parent_snapshot_id = match strategy {
        SemanticPublishStrategy::IncrementalFromParent { parent_snapshot_id } => {
            parent_snapshot_id.as_str()
        }
        _ => "-",
    };
    tracing::info!(
        snapshot_id,
        model_id,
        dimension,
        strategy = strategy.label(),
        parent_snapshot_id,
        ancestry_materialization_ms = timings.ancestry_materialization.as_millis() as u64,
        parent_copy_ms = timings.parent_copy.as_millis() as u64,
        changed_recompute_ms = timings.changed_recompute.as_millis() as u64,
        final_sync_ms = timings.final_sync.as_millis() as u64,
        copied_rows = stats.copied_rows,
        inserted_rows = stats.inserted_rows,
        missing_embeddings = stats.missing_embeddings,
        changed_files = stats.changed_files,
        changed_rows = stats.changed_rows,
        deleted_paths = stats.deleted_paths,
        "postgres semantic publish phase timings"
    );
    if stats.missing_embeddings > 0 {
        tracing::warn!(
            snapshot_id,
            model_id,
            dimension,
            missing_embeddings = stats.missing_embeddings,
            strategy = strategy.label(),
            "semantic publish completed without readiness marker because embeddings were missing"
        );
    }
}
