use super::*;

impl SnapshotCatalog for PostgresBaselineAdapter {
    fn resolve_baseline(&self, baseline: &BaselineRef) -> Result<Option<Snapshot>, SearchError> {
        self.check_storage_readiness()?;
        let mut client = self.connect()?;
        let corpus = baseline.corpus.as_str();

        let row = if let Some(snapshot_id) = &baseline.snapshot_id {
            let query = format!(
                "SELECT s.id, s.corpus, s.fingerprint, s.parent_snapshot_id
                 FROM {} s
                 WHERE s.id = $1 AND s.corpus = $2
                 LIMIT 1",
                self.table("snapshots")
            );
            client.query_opt(&query, &[&snapshot_id.0, &corpus])?
        } else if let (Some(branch), Some(commit)) = (&baseline.branch, &baseline.commit) {
            let query =
                self.latest_snapshot_query("s.corpus = $1 AND s.branch = $2 AND s.commit_sha = $3");
            client.query_opt(&query, &[&corpus, branch, commit])?
        } else if let Some(branch) = &baseline.branch {
            let head_query = format!(
                "SELECT s.id, s.corpus, s.fingerprint, s.parent_snapshot_id
                 FROM {} h
                 JOIN {} s ON s.id = h.snapshot_id
                 WHERE h.corpus = $1 AND h.branch = $2
                 LIMIT 1",
                self.table("snapshot_heads"),
                self.table("snapshots"),
            );
            let row = client.query_opt(&head_query, &[&corpus, branch]).ok().flatten();
            if row.is_some() {
                row
            } else {
                let fallback = self.latest_snapshot_query("s.corpus = $1 AND s.branch = $2");
                client.query_opt(&fallback, &[&corpus, branch])?
            }
        } else if let Some(commit) = &baseline.commit {
            let query = self.latest_snapshot_query("s.corpus = $1 AND s.commit_sha = $2");
            client.query_opt(&query, &[&corpus, commit])?
        } else {
            let query = self.latest_snapshot_query("s.corpus = $1");
            client.query_opt(&query, &[&corpus])?
        };

        Ok(row.map(Self::snapshot_row_to_model))
    }
}

impl SnapshotContentStore for PostgresBaselineAdapter {
    fn load_snapshot_documents(
        &self,
        snapshot: &Snapshot,
    ) -> Result<Vec<IndexedDocument>, SearchError> {
        self.check_storage_readiness()?;
        let mut client = self.connect()?;
        let visible_files = materialize_visible_snapshot_files(&mut *client, self, &snapshot.id.0)?;
        if visible_files.is_empty() {
            return Ok(Vec::new());
        }

        let file_object_ids =
            visible_files.iter().map(|file| file.file_object_id.clone()).collect::<Vec<_>>();
        let items_query = if self.token_layout_claim.is_some() {
            format!(
            "SELECT foi.file_object_id,
                    foi.ordinal,
                    foi.symbol_name,
                    foi.kind,
                    foi.line_start,
                    foi.line_end,
                    co.text,
                    foi.content_hash,
                    foi.graph_context,
                    part.parent_symbol,
                    part.byte_start,
                    part.byte_end,
                    part.parent_byte_start,
                    part.parent_byte_end,
                    part.part_index,
                    part.part_count
             FROM {} foi
             JOIN {} co ON co.content_hash = foi.content_hash
             LEFT JOIN {} part ON part.file_object_id = foi.file_object_id AND part.ordinal = foi.ordinal
             WHERE foi.file_object_id = ANY($1)
             ORDER BY foi.file_object_id, foi.ordinal",
            self.table("file_object_items"),
            self.table("content_objects"),
            self.table(TOKEN_LAYOUT_PARTS_TABLE)
            )
        } else {
            format!(
                "SELECT foi.file_object_id,
                    foi.ordinal,
                    foi.symbol_name,
                    foi.kind,
                    foi.line_start,
                    foi.line_end,
                    co.text,
                    foi.content_hash,
                    foi.graph_context
             FROM {} foi
             JOIN {} co ON co.content_hash = foi.content_hash
             WHERE foi.file_object_id = ANY($1)
             ORDER BY foi.file_object_id, foi.ordinal",
                self.table("file_object_items"),
                self.table("content_objects")
            )
        };
        // Publication requires a span only for code documents; other collections keep theirs
        // when one was published and otherwise read back without provenance.
        let code_file_objects = visible_files
            .iter()
            .filter(|file| file.collection == "code")
            .map(|file| file.file_object_id.as_str())
            .collect::<HashSet<_>>();
        let mut items_by_file_object = HashMap::<String, Vec<FileObjectItem>>::new();
        for row in client.query(&items_query, &[&file_object_ids])? {
            let file_object_id: String = row.get("file_object_id");
            let source_span = if self.token_layout_claim.is_none() {
                None
            } else if code_file_objects.contains(file_object_id.as_str())
                || row.try_get::<_, Option<String>>("parent_symbol")?.is_some()
            {
                Some(source_span_from_row(&row)?)
            } else {
                None
            };
            items_by_file_object.entry(file_object_id).or_default().push(FileObjectItem {
                symbol_name: row.get("symbol_name"),
                kind: row.get("kind"),
                line_start: row.get::<_, i32>("line_start") as u32,
                line_end: row.get::<_, i32>("line_end") as u32,
                text: row.get("text"),
                content_hash: row.get("content_hash"),
                graph_context: row.get("graph_context"),
                source_span,
            });
        }

        let mut documents = Vec::new();
        for file in visible_files {
            if let Some(items) = items_by_file_object.get(&file.file_object_id) {
                for item in items {
                    documents.push(IndexedDocument {
                        collection: file.collection.clone(),
                        root_id: file.root_id.clone(),
                        path: file.path.clone(),
                        symbol_name: item.symbol_name.clone(),
                        kind: item.kind.clone(),
                        line_start: item.line_start,
                        line_end: item.line_end,
                        text: item.text.clone(),
                        content_hash: item.content_hash.clone(),
                        graph_context: item.graph_context.clone(),
                        source_span: item.source_span.clone(),
                    });
                }
            }
        }
        documents.sort_by(|lhs, rhs| {
            (
                lhs.collection.as_str(),
                lhs.path.as_str(),
                lhs.line_start,
                lhs.line_end,
                lhs.symbol_name.as_str(),
            )
                .cmp(&(
                    rhs.collection.as_str(),
                    rhs.path.as_str(),
                    rhs.line_start,
                    rhs.line_end,
                    rhs.symbol_name.as_str(),
                ))
        });
        if self.token_layout_claim.is_some() {
            crate::publish::validate_source_span_layout(&documents, true)?;
        }
        Ok(documents)
    }
}

pub(super) type ServingRowKey = (String, String, String, i32);

pub(super) fn serving_row_key(row: &Row) -> ServingRowKey {
    (row.get("collection"), row.get("root_id"), row.get("path"), row.get("ordinal"))
}

pub(super) fn source_spans_for_serving_rows(
    adapter: &PostgresBaselineAdapter,
    client: &mut impl GenericClient,
    snapshot_id: &str,
    rows: &[Row],
) -> Result<HashMap<ServingRowKey, SourceSpan>, SearchError> {
    if adapter.token_layout_claim.is_none() || rows.is_empty() {
        return Ok(HashMap::new());
    }
    let visible = materialize_visible_snapshot_file_map(client, adapter, snapshot_id)?;
    let query = format!(
        "SELECT parent_symbol, byte_start, byte_end, parent_byte_start,
                parent_byte_end, part_index, part_count
         FROM {} WHERE file_object_id = $1 AND ordinal = $2",
        adapter.table(TOKEN_LAYOUT_PARTS_TABLE)
    );
    let mut spans = HashMap::new();
    for row in rows {
        let key = serving_row_key(row);
        if key.0 != "code" {
            continue;
        }
        let file =
            visible.get(&(key.0.clone(), key.1.clone(), key.2.clone())).ok_or_else(|| {
                SearchError::ExternalBaseline(
                    "token_layout_provenance_missing: serving row has no visible file object"
                        .to_owned(),
                )
            })?;
        let part = client.query_opt(&query, &[&file.file_object_id, &key.3])?.ok_or_else(|| {
            SearchError::ExternalBaseline(
                "token_layout_provenance_missing: serving document has no part metadata".to_owned(),
            )
        })?;
        spans.insert(key, source_span_from_row(&part)?);
    }
    Ok(spans)
}

impl BaselineLexicalSearch for PostgresBaselineAdapter {
    fn lexical_search_baseline(
        &self,
        snapshot_id: &str,
        query: &str,
        collection: Option<&str>,
        limit: usize,
    ) -> Result<Vec<LexicalHit>, SearchError> {
        // OR the per-term `plainto_tsquery`s instead of passing the whole query to a single
        // `plainto_tsquery` (which ANDs every lexeme): a multi-word query must surface a chunk
        // that contains any term, with `ts_rank` lifting chunks that contain more of them. Each
        // term is a bound parameter, so no tsquery operator can be injected.
        let terms: Vec<String> =
            crate::lexical::query_terms(query).into_iter().map(str::to_owned).collect();
        if terms.is_empty() {
            return Ok(Vec::new());
        }

        self.check_storage_readiness()?;
        let collection =
            collection.map(str::trim).filter(|value| !value.is_empty()).map(ToOwned::to_owned);
        let limit = limit.clamp(1, 200) as i64;
        let mut client = self.connect()?;

        let snapshot_id = snapshot_id.to_owned();
        let mut params: Vec<&(dyn postgres::types::ToSql + Sync)> = vec![&snapshot_id];
        let tsquery_expr = format!(
            "({})",
            terms
                .iter()
                .map(|term| {
                    params.push(term);
                    format!("plainto_tsquery('simple', ${})", params.len())
                })
                .collect::<Vec<_>>()
                .join(" || ")
        );
        let mut sql = format!(
            "SELECT collection,
                    root_id,
                    path,
                    ordinal,
                    symbol_name,
                    kind,
                    line_start,
                    line_end,
                    text,
                    ts_rank(tsv, {tsquery_expr}, 32) AS rank
             FROM {}
             WHERE snapshot_id = $1
               AND tsv @@ {tsquery_expr}",
            self.table("serving_lexical")
        );

        if let Some(collection) = collection.as_ref() {
            sql.push_str(&format!(" AND collection = ${}", params.len() + 1));
            params.push(collection);
        }
        sql.push_str(" ORDER BY rank DESC, collection, root_id, path, ordinal");
        sql.push_str(&format!(" LIMIT ${}", params.len() + 1));
        params.push(&limit);

        let rows = client.query(&sql, &params)?;
        if rows.is_empty()
            && !self.lexical_serving_rows_exist(
                &mut *client,
                &snapshot_id,
                collection.as_deref(),
            )?
        {
            if serving_cleanup::is_superseded_serving_pruned_in(&mut *client, self, &snapshot_id)? {
                return Err(serving_cleanup::serving_pruned_error(&snapshot_id));
            }
            return Err(SearchError::ExternalBaseline(
                "serving_lexical_unavailable: snapshot has no serving rows for lexical search"
                    .to_owned(),
            ));
        }

        let source_spans = source_spans_for_serving_rows(self, &mut *client, &snapshot_id, &rows)?;
        Ok(rows
            .into_iter()
            .map(|row| LexicalHit {
                source_span: source_spans.get(&serving_row_key(&row)).cloned(),
                collection: row.get("collection"),
                root_id: row.get("root_id"),
                path: row.get("path"),
                symbol_name: row.get("symbol_name"),
                kind: row.get("kind"),
                line_start: row.get::<_, i32>("line_start") as u32,
                line_end: row.get::<_, i32>("line_end") as u32,
                text: row.get("text"),
                rank: row.get::<_, f32>("rank"),
            })
            .collect())
    }

    fn find_code_definitions_baseline(
        &self,
        snapshot_id: &str,
        symbol_name: &str,
        path_segment: &str,
        limit: usize,
    ) -> Result<Vec<LexicalHit>, SearchError> {
        definitions::find_code_definitions_baseline(
            self,
            snapshot_id,
            symbol_name,
            path_segment,
            limit,
        )
    }
}

impl PostgresBaselineAdapter {
    /// The ANN candidate query.
    ///
    /// Every filter sits inside the CTE, before `LIMIT`; the outer sort re-orders what relaxed
    /// iterative scan returned. Only the verified dimension and limit are literals — without
    /// them a generic plan cannot match the partial expression index.
    pub(super) fn semantic_search_sql(
        &self,
        dimension: i32,
        limit: i64,
        has_collection: bool,
    ) -> String {
        let collection = if has_collection { " AND collection = $4" } else { "" };
        format!(
            "WITH candidates AS MATERIALIZED (
                SELECT collection, root_id, path, ordinal, symbol_name, kind, line_start, line_end,
                       embedding::vector({dimension}) <=> $1::text::vector({dimension}) AS distance
                  FROM {table}
                 WHERE snapshot_id = $2 AND model_id = $3 AND dimension = {dimension}{collection}
                 ORDER BY embedding::vector({dimension}) <=> $1::text::vector({dimension})
                 LIMIT {limit}
             )
             SELECT collection, root_id, path, ordinal, symbol_name, kind, line_start, line_end,
                    1.0 - distance AS score
               FROM candidates
              ORDER BY distance + 0",
            table = self.table("serving_semantic"),
        )
    }

    /// The pre-existing exact query: uncast vector comparison, bind-parameter dimension and
    /// limit. Serves as the fallback below `K` and as the only plan above the HNSW limit.
    pub(super) fn semantic_search_exact_sql(&self, has_collection: bool) -> String {
        let mut sql = format!(
            "SELECT collection, root_id, path, ordinal, symbol_name, kind, line_start, line_end,
                    1.0 - (embedding <=> $1::text::vector) AS score
               FROM {}
              WHERE snapshot_id = $2 AND model_id = $3 AND dimension = $4",
            self.table("serving_semantic")
        );
        if has_collection {
            sql.push_str(" AND collection = $5");
        }
        let limit_position = if has_collection { 6 } else { 5 };
        sql.push_str(&format!(" ORDER BY embedding <=> $1::text::vector LIMIT ${limit_position}"));
        sql
    }
}

/// Whether pgvector 0.8.7 can serve this dimension through an HNSW index.
pub(super) fn hnsw_supported_dimension(dimension: i32) -> bool {
    (1..=SEMANTIC_HNSW_MAX_DIMENSION).contains(&dimension)
}

#[cfg(test)]
thread_local! {
    /// Text of the last serving SQL this thread sent, for tests that need to see the real
    /// statement rather than a reconstruction of it.
    pub(super) static SEMANTIC_SEARCH_SQL: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

pub(super) fn record_semantic_search_sql(sql: &str) {
    #[cfg(test)]
    SEMANTIC_SEARCH_SQL.with(|recorded| *recorded.borrow_mut() = Some(sql.to_owned()));
    #[cfg(not(test))]
    let _ = sql;
}

pub(super) fn run_semantic_search_sql(
    client: &mut impl GenericClient,
    sql: &str,
    params: &[&(dyn postgres::types::ToSql + Sync)],
) -> Result<Vec<Row>, SearchError> {
    record_semantic_search_sql(sql);
    Ok(client.query(sql, params)?)
}

impl BaselineSemanticSearch for PostgresBaselineAdapter {
    fn semantic_search_baseline(
        &self,
        snapshot_id: &str,
        query_embedding: &[f32],
        model_id: &str,
        dimension: usize,
        collection: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SemanticHit>, SearchError> {
        if query_embedding.is_empty() {
            return Ok(Vec::new());
        }
        if dimension < 1 || dimension > i32::MAX as usize {
            return Err(SearchError::ExternalBaseline(format!(
                "semantic_search_invalid_dimension: query dimension {dimension} is not in 1..={}",
                i32::MAX
            )));
        }
        if query_embedding.len() != dimension {
            // A shorter or longer query vector is an input error, never something to truncate
            // or pad: a padded vector is a different question with a plausible-looking answer.
            return Err(SearchError::ExternalBaseline(format!(
                "semantic_search_embedding_dimension_mismatch: query embedding has {} values but \
                 the declared dimension is {dimension}",
                query_embedding.len()
            )));
        }

        self.check_embedding_claim_model(model_id)?;
        self.check_storage_readiness()?;
        let collection =
            collection.map(str::trim).filter(|value| !value.is_empty()).map(ToOwned::to_owned);
        let limit = limit.clamp(1, 200) as i64;
        let dimension = dimension as i32;
        let snapshot_id = snapshot_id.to_owned();
        let model_id = model_id.to_owned();
        let vector_text = format!(
            "[{}]",
            query_embedding.iter().map(|v| v.to_string()).collect::<Vec<_>>().join(",")
        );

        let mut client = self.connect()?;
        if !self.storage_table_exists(&mut *client, "serving_semantic")? {
            if serving_cleanup::is_superseded_serving_pruned_in(&mut *client, self, &snapshot_id)? {
                return Err(serving_cleanup::serving_pruned_error(&snapshot_id));
            }
            return Err(SearchError::ExternalBaseline(
                "serving_semantic_unavailable: semantic serving table is not initialized"
                    .to_owned(),
            ));
        }

        let has_collection = collection.is_some();
        let rows = if hnsw_supported_dimension(dimension) {
            // The verified dimension and limit are literals, so a generic plan still matches
            // the partial index; everything else stays a bind parameter.
            let candidates_sql = self.semantic_search_sql(dimension, limit, has_collection);
            let mut candidates_params: Vec<&(dyn postgres::types::ToSql + Sync)> =
                vec![&vector_text, &snapshot_id, &model_id];
            if let Some(collection) = collection.as_ref() {
                candidates_params.push(collection);
            }

            // `SET LOCAL` lives exactly as long as this transaction, so the next request from
            // the pool sees the server defaults again.
            let mut tx = client.transaction()?;
            tx.batch_execute("SET LOCAL hnsw.ef_search = 100")?;
            tx.batch_execute("SET LOCAL hnsw.iterative_scan = relaxed_order")?;
            let candidates = run_semantic_search_sql(&mut tx, &candidates_sql, &candidates_params)?;
            let rows = if (candidates.len() as i64) < limit {
                // Iterative scan is still bounded by `hnsw.max_scan_tuples`; when it comes up
                // short the whole previous exact query answers instead of a partial list.
                let exact_sql = self.semantic_search_exact_sql(has_collection);
                let mut exact_params: Vec<&(dyn postgres::types::ToSql + Sync)> =
                    vec![&vector_text, &snapshot_id, &model_id, &dimension];
                if let Some(collection) = collection.as_ref() {
                    exact_params.push(collection);
                }
                exact_params.push(&limit);
                run_semantic_search_sql(&mut tx, &exact_sql, &exact_params)?
            } else {
                candidates
            };
            tx.commit()?;
            rows
        } else {
            // Above pgvector's HNSW limit there is no index to match: the legacy exact query.
            let exact_sql = self.semantic_search_exact_sql(has_collection);
            let mut params: Vec<&(dyn postgres::types::ToSql + Sync)> =
                vec![&vector_text, &snapshot_id, &model_id, &dimension];
            if let Some(collection) = collection.as_ref() {
                params.push(collection);
            }
            params.push(&limit);
            run_semantic_search_sql(&mut *client, &exact_sql, &params)?
        };

        if rows.is_empty()
            && !self.semantic_serving_rows_exist(
                &mut *client,
                &snapshot_id,
                &model_id,
                dimension,
                collection.as_deref(),
            )?
        {
            if serving_cleanup::is_superseded_serving_pruned_in(&mut *client, self, &snapshot_id)? {
                return Err(serving_cleanup::serving_pruned_error(&snapshot_id));
            }
            return Err(SearchError::ExternalBaseline(
                "serving_semantic_unavailable: snapshot has no semantic serving rows".to_owned(),
            ));
        }

        let source_spans = source_spans_for_serving_rows(self, &mut *client, &snapshot_id, &rows)?;
        Ok(rows
            .into_iter()
            .map(|row| SemanticHit {
                source_span: source_spans.get(&serving_row_key(&row)).cloned(),
                collection: row.get("collection"),
                root_id: row.get("root_id"),
                path: row.get("path"),
                symbol_name: row.get("symbol_name"),
                kind: row.get("kind"),
                line_start: row.get::<_, i32>("line_start") as u32,
                line_end: row.get::<_, i32>("line_end") as u32,
                score: row.get::<_, f64>("score") as f32,
            })
            .collect())
    }
}

impl WorkspaceBaselineManifestStore for PostgresBaselineAdapter {
    fn load_baseline_manifest(
        &self,
        snapshot_id: &str,
    ) -> Result<crate::ports::WorkspaceBaselineManifest, SearchError> {
        self.check_storage_readiness()?;
        let mut client = self.connect()?;

        let meta_query = format!(
            "SELECT id, fingerprint FROM {} WHERE id = $1 LIMIT 1",
            self.table("snapshots")
        );
        let Some(meta_row) = client.query_opt(&meta_query, &[&snapshot_id])? else {
            return Err(SearchError::ExternalBaseline(format!(
                "snapshot '{}' not found for manifest loading",
                snapshot_id
            )));
        };
        let snapshot_fingerprint: Option<String> = meta_row.get("fingerprint");

        let visible_files = materialize_visible_snapshot_files(&mut *client, self, snapshot_id)?;

        let files = visible_files
            .into_iter()
            .filter(|f| f.collection == "code")
            .map(|f| crate::ports::BaselineManifestFile {
                collection: f.collection,
                root_id: f.root_id,
                path: f.path,
                file_fingerprint: f.file_fingerprint,
                document_count: f.document_count,
                file_object_id: f.file_object_id,
            })
            .collect();

        Ok(crate::ports::WorkspaceBaselineManifest {
            snapshot_id: snapshot_id.to_owned(),
            snapshot_fingerprint,
            files,
        })
    }
}
