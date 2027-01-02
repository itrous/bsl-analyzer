use super::*;

impl PostgresBaselineAdapter {
    pub fn populate_serving_semantic(
        &self,
        snapshot_id: &str,
        model_id: &str,
        dimension: usize,
    ) -> Result<usize, SearchError> {
        self.populate_serving_semantic_with_progress(snapshot_id, model_id, dimension, None)
    }

    pub fn populate_serving_semantic_with_progress(
        &self,
        snapshot_id: &str,
        model_id: &str,
        dimension: usize,
        progress: Option<&dyn Fn(SemanticPublishProgress)>,
    ) -> Result<usize, SearchError> {
        self.check_embedding_claim_model(model_id)?;
        self.check_storage_readiness()?;
        let mut client = self.connect()?;
        if !self.storage_table_exists(&mut *client, "serving_semantic")? {
            return Err(SearchError::ExternalBaseline(
                "serving_semantic_unavailable: semantic serving table is not initialized"
                    .to_owned(),
            ));
        }

        let planning_started = Instant::now();
        // Everything the plan is decided from is read in ONE snapshot of the data, explicitly at
        // REPEATABLE READ. Under the server default of READ COMMITTED each statement takes its
        // own snapshot, so "the same transaction" would guarantee nothing: a concurrent
        // republish of this very snapshot id — legal, `ON CONFLICT` on the id — could commit
        // between the parent lookup and the file rows, and the plan would describe a corpus that
        // never existed.
        let mut tx = client
            .build_transaction()
            .isolation_level(postgres::IsolationLevel::RepeatableRead)
            .start()?;
        #[cfg(test)]
        observe_planning_isolation(&mut tx)?;

        let parent_snapshot_id = snapshot_parent_id(&mut tx, self, snapshot_id)?;
        let current_snapshot_files = load_snapshot_file_rows(&mut tx, self, snapshot_id)?;
        let deleted_paths = load_snapshot_deletion_keys(&mut tx, self, snapshot_id)?;
        let parent_complete = match parent_snapshot_id.as_deref() {
            Some(parent_snapshot_id) => {
                semantic_publication_complete(
                    &mut tx,
                    self,
                    parent_snapshot_id,
                    model_id,
                    dimension,
                )? && !serving_cleanup::is_superseded_serving_pruned_in(
                    &mut tx,
                    self,
                    parent_snapshot_id,
                )?
            }
            None => false,
        };
        let plan = semantic_publish_plan(
            parent_snapshot_id.clone(),
            parent_complete,
            &current_snapshot_files,
            &deleted_paths,
        );
        // Which snapshots the plan is READ FROM, decided by the strategy: a full rebuild folds
        // the whole ancestry into its visible set, an incremental copy reads exactly one parent,
        // and a standalone publish reads nobody but itself. The final transaction locks this set
        // and re-checks it, so lock and check answer for the same snapshots by construction.
        let mut plan_dependencies = vec![snapshot_id.to_owned()];
        match &plan.strategy {
            SemanticPublishStrategy::FullRebuild => {
                plan_dependencies = snapshot_ancestry_ids(&mut tx, self, snapshot_id)?;
            }
            SemanticPublishStrategy::IncrementalFromParent { parent_snapshot_id } => {
                plan_dependencies.push(parent_snapshot_id.clone());
            }
            SemanticPublishStrategy::CurrentSnapshotOnly => {}
        }
        plan_dependencies.sort();
        plan_dependencies.dedup();

        // Materialized here, inside the same snapshot, and only for the strategy that needs it:
        // reading it later — after row preparation — would put it in a different snapshot than
        // the plan it belongs to, which is the whole reason this transaction exists.
        let materialization_started = Instant::now();
        let visible_files = match plan.strategy {
            SemanticPublishStrategy::FullRebuild => {
                Some(materialize_visible_snapshot_files(&mut tx, self, snapshot_id)?)
            }
            _ => None,
        };
        let ancestry_materialization = materialization_started.elapsed();
        // The version of every snapshot row the plan was read from, captured before the
        // transaction that read them ends and compared again under the final lock. A republish
        // that commits in between is invisible to that lock — it orders only republishes that
        // have not committed yet — and everything computed after this point describes a corpus
        // that no longer exists.
        //
        // A parent republished in that window is the WORSE case, not a lesser one: its own
        // invalidation clears its rows and never touches ours, so the copy silently brings
        // nothing and the gap is sealed under our completeness mark, with nothing left to
        // correct it later.
        let planned_versions = snapshot_row_versions(&mut tx, self, &plan_dependencies)?;
        tx.commit()?;
        let strategy = plan.strategy.clone();
        let phase_count = semantic_publish_phase_count(&strategy);
        if let Some(on_progress) = progress {
            on_progress(SemanticPublishProgress::Plan {
                strategy: strategy.label().to_owned(),
                changed_files: plan.changed_paths.len(),
                deleted_paths: plan.deleted_paths.len(),
                parent_snapshot_id: strategy.parent_snapshot_id().map(str::to_owned),
                phase_count,
            });
        }

        let mut timings = SemanticPublishPhaseTimings {
            ancestry_materialization: planning_started.elapsed(),
            ..SemanticPublishPhaseTimings::default()
        };

        let (prepared_rows, missing_embeddings) = match &strategy {
            SemanticPublishStrategy::CurrentSnapshotOnly => {
                let recompute_started = Instant::now();
                if let Some(on_progress) = progress {
                    on_progress(SemanticPublishProgress::PhaseStarted {
                        phase: SemanticPublishPhase::PrepareRows,
                        phase_index: 1,
                        phase_count,
                        detail: format!(
                            "Preparing semantic rows for {} changed files",
                            plan.changed_paths.len()
                        ),
                    });
                }
                let prepared = prepare_semantic_rows_for_files(
                    &mut *client,
                    self,
                    &current_snapshot_files,
                    model_id,
                    dimension,
                )?;
                timings.changed_recompute = recompute_started.elapsed();
                if let Some(on_progress) = progress {
                    on_progress(SemanticPublishProgress::PhaseCompleted {
                        phase: SemanticPublishPhase::PrepareRows,
                        phase_index: 1,
                        phase_count,
                        elapsed: timings.changed_recompute,
                        output_rows: prepared.rows.len(),
                    });
                }
                (prepared.rows, prepared.missing_embeddings)
            }
            SemanticPublishStrategy::IncrementalFromParent { .. } => {
                let recompute_started = Instant::now();
                if let Some(on_progress) = progress {
                    on_progress(SemanticPublishProgress::PhaseStarted {
                        phase: SemanticPublishPhase::PrepareRows,
                        phase_index: 1,
                        phase_count,
                        detail: format!(
                            "Preparing semantic rows for {} changed files",
                            plan.changed_paths.len()
                        ),
                    });
                }
                let prepared = prepare_semantic_rows_for_files(
                    &mut *client,
                    self,
                    &current_snapshot_files,
                    model_id,
                    dimension,
                )?;
                timings.changed_recompute = recompute_started.elapsed();
                if let Some(on_progress) = progress {
                    on_progress(SemanticPublishProgress::PhaseCompleted {
                        phase: SemanticPublishPhase::PrepareRows,
                        phase_index: 1,
                        phase_count,
                        elapsed: timings.changed_recompute,
                        output_rows: prepared.rows.len(),
                    });
                }
                (prepared.rows, prepared.missing_embeddings)
            }
            SemanticPublishStrategy::FullRebuild => {
                if let Some(on_progress) = progress {
                    on_progress(SemanticPublishProgress::PhaseStarted {
                        phase: SemanticPublishPhase::PrepareRows,
                        phase_index: 1,
                        phase_count,
                        detail: "Recomputing semantic rows for the full visible snapshot"
                            .to_owned(),
                    });
                }
                let visible_files = visible_files
                    .expect("the full rebuild strategy materializes its files while planning");
                // Measured where the work happens now — in planning — instead of around the
                // `expect` that merely picks it up, which would report ~0 for the one strategy
                // whose materialization this field exists to diagnose.
                timings.ancestry_materialization = ancestry_materialization;

                let recompute_started = Instant::now();
                let prepared = prepare_semantic_rows_for_files(
                    &mut *client,
                    self,
                    &visible_files,
                    model_id,
                    dimension,
                )?;
                timings.changed_recompute = recompute_started.elapsed();
                if let Some(on_progress) = progress {
                    on_progress(SemanticPublishProgress::PhaseCompleted {
                        phase: SemanticPublishPhase::PrepareRows,
                        phase_index: 1,
                        phase_count,
                        elapsed: timings.ancestry_materialization + timings.changed_recompute,
                        output_rows: prepared.rows.len(),
                    });
                }
                (prepared.rows, prepared.missing_embeddings)
            }
        };

        let changed_rows = prepared_rows.len();
        let changed_files = plan.changed_paths.len();
        let final_sync_started = Instant::now();
        let mut tx = client.transaction()?;
        // Serialized against a concurrent republish. `publish_snapshot` upserts a snapshot's row
        // as the first write of its own transaction and then clears that snapshot's semantics,
        // so holding these rows orders the two operations: a republish that has not committed
        // waits for us instead of clearing rows out from under the completeness mark we are
        // about to write, which would leave the corpus marked complete over semantics of a
        // version it no longer has.
        //
        // Exactly the snapshots the PLAN was read from. Always this one — its own file rows and
        // its own semantics are what everything here is built on — plus, for a full rebuild, the
        // ancestry it folded into its visible set, or, for an incremental copy, the one parent
        // whose rows are carried forward below.
        //
        // Not the ancestry as it stands NOW, which is a different set: the rows copied below
        // belong to the parent the plan chose, not to whoever this snapshot's parent has become
        // since planning.
        //
        // Locked in id order so two publications sharing a parent queue instead of deadlocking.
        tx.execute(
            &format!(
                "SELECT id FROM {} WHERE id = ANY($1) ORDER BY id FOR UPDATE",
                self.table("snapshots")
            ),
            &[&plan_dependencies],
        )?;
        // Asked again now that the rows are held: from here on nobody can republish any of them
        // until we commit, so versions equal to the planned ones mean the plan still describes
        // what is in the tables it was read from.
        let current_versions = snapshot_row_versions(&mut tx, self, &plan_dependencies)?;
        // Absence counts as movement, and it is reported as ITSELF. Two identical absences would
        // otherwise compare equal and let a plan read from a snapshot that was already gone sail
        // through; and an operator told "republished" about a snapshot that is simply not there
        // would go looking through the catalogue for a publication that never happened.
        let moved = plan_dependencies.iter().find_map(|id| {
            match (planned_versions.get(id), current_versions.get(id)) {
                (Some(planned), Some(current)) if planned == current => None,
                (Some(_), Some(_)) => Some((id, "was republished")),
                (Some(_), None) => Some((id, "was deleted")),
                (None, _) => Some((id, "was already gone when the plan was read")),
            }
        });
        if let Some((moved_snapshot, what_happened)) = moved {
            return Err(SearchError::named(
                reason::SNAPSHOT_REPUBLISHED_WHILE_PUBLISHING,
                format!(
                    "snapshot '{moved_snapshot}' {what_happened} while the semantics of \
                     '{snapshot_id}' were being computed; nothing was written, publish them again"
                ),
            ));
        }
        // If another publish already superseded and pruned this snapshot while embeddings were
        // being computed, do not repopulate `serving_semantic` or write a completion marker.
        if serving_cleanup::is_superseded_serving_pruned_in(&mut tx, self, snapshot_id)? {
            tx.commit()?;
            return Ok(0);
        }
        clear_semantic_publication_complete(&mut tx, self, snapshot_id, model_id, dimension)?;
        delete_serving_semantic_rows(&mut tx, self, snapshot_id, model_id, dimension)?;

        let copied_rows = match &strategy {
            SemanticPublishStrategy::IncrementalFromParent { parent_snapshot_id } => {
                let copy_started = Instant::now();
                if let Some(on_progress) = progress {
                    on_progress(SemanticPublishProgress::PhaseStarted {
                        phase: SemanticPublishPhase::CopyParentRows,
                        phase_index: 2,
                        phase_count,
                        detail: format!(
                            "Copying unchanged rows from parent snapshot {}",
                            parent_snapshot_id
                        ),
                    });
                }
                let copied = copy_parent_serving_semantic_rows(
                    &mut tx,
                    self,
                    snapshot_id,
                    parent_snapshot_id,
                    model_id,
                    dimension,
                )?;
                timings.parent_copy = copy_started.elapsed();
                if let Some(on_progress) = progress {
                    on_progress(SemanticPublishProgress::PhaseCompleted {
                        phase: SemanticPublishPhase::CopyParentRows,
                        phase_index: 2,
                        phase_count,
                        elapsed: timings.parent_copy,
                        output_rows: copied,
                    });
                }
                copied
            }
            _ => 0,
        };
        if let Some(on_progress) = progress {
            on_progress(SemanticPublishProgress::PhaseStarted {
                phase: SemanticPublishPhase::WriteServingRows,
                phase_index: phase_count,
                phase_count,
                detail: format!(
                    "Writing {} changed rows into serving_semantic",
                    prepared_rows.len()
                ),
            });
        }
        let inserted_rows = insert_serving_semantic_rows(
            &mut tx,
            self,
            snapshot_id,
            model_id,
            dimension,
            &prepared_rows,
        )?;
        if missing_embeddings == 0 {
            mark_semantic_publication_complete(&mut tx, self, snapshot_id, model_id, dimension)?;
        }
        tx.commit()?;
        timings.final_sync = final_sync_started.elapsed();
        if let Some(on_progress) = progress {
            on_progress(SemanticPublishProgress::PhaseCompleted {
                phase: SemanticPublishPhase::WriteServingRows,
                phase_index: phase_count,
                phase_count,
                elapsed: timings.final_sync,
                output_rows: inserted_rows,
            });
            on_progress(SemanticPublishProgress::Completed {
                total_rows: copied_rows + inserted_rows,
                copied_rows,
                inserted_rows,
                missing_embeddings,
                total_elapsed: planning_started.elapsed(),
            });
        }

        log_semantic_publish_phase_timings(
            snapshot_id,
            model_id,
            dimension,
            &strategy,
            &timings,
            &SemanticPublishLogStats {
                copied_rows,
                inserted_rows,
                missing_embeddings,
                changed_files,
                changed_rows,
                deleted_paths: plan.deleted_paths.len(),
            },
        );
        Ok(copied_rows + inserted_rows)
    }
}

pub(super) fn load_embeddings_from_client(
    client: &mut impl GenericClient,
    adapter: &PostgresBaselineAdapter,
    embedding_keys: &[String],
    model_id: &str,
    dimension: usize,
) -> Result<HashMap<String, Vec<f32>>, SearchError> {
    if embedding_keys.is_empty() {
        return Ok(HashMap::new());
    }

    let query = format!(
        "SELECT embedding_key, embedding
         FROM {}
         WHERE model_id = $1 AND dimension = $2 AND embedding_key = ANY($3)",
        adapter.table("semantic_embeddings")
    );
    let rows = client.query(&query, &[&model_id, &(dimension as i32), &embedding_keys])?;

    let mut result = HashMap::new();
    for row in rows {
        let key: String = row.get("embedding_key");
        let blob: Vec<u8> = row.get("embedding");
        if blob.len() != dimension * 4 {
            continue;
        }
        let embedding =
            blob.as_chunks::<4>().0.iter().copied().map(f32::from_le_bytes).collect::<Vec<_>>();
        result.insert(key, embedding);
    }
    Ok(result)
}

pub(super) fn read_embedding_identity_in(
    client: &mut impl GenericClient,
    adapter: &PostgresBaselineAdapter,
) -> Result<Option<(String, usize)>, SearchError> {
    let model = client
        .query_opt(
            &format!(
                "SELECT value FROM {} WHERE setting = $1 LIMIT 1",
                adapter.table(SCHEMA_METADATA_TABLE)
            ),
            &[&EMBEDDING_MODEL_SETTING],
        )?
        .map(|row| row.get::<_, String>(0));
    let dimension = client
        .query_opt(
            &format!(
                "SELECT value::INTEGER FROM {} WHERE setting = $1 LIMIT 1",
                adapter.table(SCHEMA_METADATA_TABLE)
            ),
            &[&EMBEDDING_DIMENSION_SETTING],
        )?
        .map(|row| row.get::<_, i32>(0));
    match (model, dimension) {
        (Some(model), Some(dimension)) => Ok(Some((model, dimension as usize))),
        _ => Ok(None),
    }
}

pub(super) fn has_sql_state(error: &SearchError, code: &str) -> bool {
    matches!(error, SearchError::Postgres(error)
        if error.as_db_error().is_some_and(|db| db.code().code() == code))
}

pub(super) fn semantic_publication_setting(
    snapshot_id: &str,
    model_id: &str,
    dimension: usize,
) -> String {
    format!("{SEMANTIC_PUBLICATION_COMPLETE_PREFIX}{snapshot_id}:{model_id}:{dimension}")
}

pub(super) fn semantic_publication_complete(
    client: &mut impl GenericClient,
    adapter: &PostgresBaselineAdapter,
    snapshot_id: &str,
    model_id: &str,
    dimension: usize,
) -> Result<bool, SearchError> {
    let setting = semantic_publication_setting(snapshot_id, model_id, dimension);
    Ok(client
        .query_opt(
            &format!(
                "SELECT 1 FROM {} WHERE setting = $1 AND value = 'complete' LIMIT 1",
                adapter.table(SCHEMA_METADATA_TABLE)
            ),
            &[&setting],
        )?
        .is_some())
}

pub(super) fn clear_semantic_publication_complete(
    tx: &mut Transaction<'_>,
    adapter: &PostgresBaselineAdapter,
    snapshot_id: &str,
    model_id: &str,
    dimension: usize,
) -> Result<(), SearchError> {
    let setting = semantic_publication_setting(snapshot_id, model_id, dimension);
    tx.execute(
        &format!("DELETE FROM {} WHERE setting = $1", adapter.table(SCHEMA_METADATA_TABLE)),
        &[&setting],
    )?;
    Ok(())
}

pub(super) fn mark_semantic_publication_complete(
    tx: &mut Transaction<'_>,
    adapter: &PostgresBaselineAdapter,
    snapshot_id: &str,
    model_id: &str,
    dimension: usize,
) -> Result<(), SearchError> {
    let setting = semantic_publication_setting(snapshot_id, model_id, dimension);
    let value = "complete".to_owned();
    tx.execute(
        &format!(
            "INSERT INTO {} (setting, value)
             VALUES ($1, $2)
             ON CONFLICT (setting) DO UPDATE SET value = EXCLUDED.value",
            adapter.table(SCHEMA_METADATA_TABLE)
        ),
        &[&setting, &value],
    )?;
    Ok(())
}

pub(super) fn invalidate_semantic_publication_for_snapshot(
    tx: &mut Transaction<'_>,
    adapter: &PostgresBaselineAdapter,
    snapshot_id: &str,
) -> Result<(), SearchError> {
    let settings_prefix = format!("{SEMANTIC_PUBLICATION_COMPLETE_PREFIX}{snapshot_id}:%");
    tx.execute(
        &format!("DELETE FROM {} WHERE setting LIKE $1", adapter.table(SCHEMA_METADATA_TABLE)),
        &[&settings_prefix],
    )?;
    if adapter.storage_table_exists(tx, "serving_semantic")? {
        tx.execute(
            &format!("DELETE FROM {} WHERE snapshot_id = $1", adapter.table("serving_semantic")),
            &[&snapshot_id],
        )?;
    }
    Ok(())
}

/// How many times each snapshot's own row has been written, as PostgreSQL counts it.
///
/// `publish_snapshot` upserts a snapshot's row as the first write of its own transaction, so the
/// value changes on every republish of that id — whether the corpus changed its bytes, its roots
/// or nothing at all. That is stricter than comparing file sets and deliberately so: the cost of
/// a false alarm is one loud, repeatable refusal, while the cost of a missed one is a stale
/// corpus wearing a completeness mark.
///
/// A snapshot that is not there is reported by its ABSENCE from the map rather than as an error.
/// The caller treats absence on either side as movement, which it has to: two identical absences
/// would otherwise compare equal, and a plan read from a snapshot that was already gone — the
/// completeness mark of a parent outlives the parent, since it lives in the metadata table — is
/// exactly as stale as one read from a snapshot since replaced.
pub(super) fn snapshot_row_versions(
    client: &mut impl GenericClient,
    adapter: &PostgresBaselineAdapter,
    snapshot_ids: &[String],
) -> Result<HashMap<String, String>, SearchError> {
    let query =
        format!("SELECT id, xmin::TEXT FROM {} WHERE id = ANY($1)", adapter.table("snapshots"));
    Ok(client
        .query(&query, &[&snapshot_ids])?
        .into_iter()
        .map(|row| (row.get("id"), row.get("xmin")))
        .collect())
}

pub(super) fn snapshot_parent_id(
    client: &mut impl GenericClient,
    adapter: &PostgresBaselineAdapter,
    snapshot_id: &str,
) -> Result<Option<String>, SearchError> {
    let query = format!(
        "SELECT parent_snapshot_id FROM {} WHERE id = $1 LIMIT 1",
        adapter.table("snapshots")
    );
    let Some(row) = client.query_opt(&query, &[&snapshot_id])? else {
        return Err(SearchError::ExternalBaseline(format!(
            "snapshot '{}' was not found",
            snapshot_id
        )));
    };
    Ok(row.get("parent_snapshot_id"))
}

/// `created_at` is formatted on the server in UTC, not cast to text: the cast follows the
/// session's `TimeZone` and `DateStyle`, and `+00`, `+03` or `16/10/2026 … MSK` are not what
/// `parse_timestamp_utc` reads — a snapshot whose age cannot be read looks expired.
pub(super) fn load_snapshot_catalog(
    client: &mut impl GenericClient,
    adapter: &PostgresBaselineAdapter,
) -> Result<BaselineSnapshotCatalog, SearchError> {
    let snapshots = client
        .query(
            &format!(
                "SELECT id, corpus, branch, parent_snapshot_id,
                        to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"')
                 FROM {}",
                adapter.table("snapshots")
            ),
            &[],
        )?
        .into_iter()
        .map(|row| BaselineCatalogSnapshot {
            snapshot_id: row.get(0),
            corpus: row.get(1),
            branch: row.get(2),
            parent_snapshot_id: row.get(3),
            created_at: row.get(4),
        })
        .collect();
    let heads = client
        .query(
            &format!("SELECT corpus, branch, snapshot_id FROM {}", adapter.table("snapshot_heads")),
            &[],
        )?
        .into_iter()
        .map(|row| BaselineHeadRecord {
            corpus: row.get(0),
            branch: row.get(1),
            snapshot_id: row.get(2),
        })
        .collect();
    Ok(BaselineSnapshotCatalog { snapshots, heads })
}

pub(super) fn semantic_publish_phase_count(strategy: &SemanticPublishStrategy) -> usize {
    match strategy {
        SemanticPublishStrategy::IncrementalFromParent { .. } => 3,
        SemanticPublishStrategy::CurrentSnapshotOnly | SemanticPublishStrategy::FullRebuild => 2,
    }
}

pub(super) fn semantic_publish_strategy(
    parent_snapshot_id: Option<String>,
    parent_complete: bool,
) -> SemanticPublishStrategy {
    match parent_snapshot_id {
        Some(parent_snapshot_id) if parent_complete => {
            SemanticPublishStrategy::IncrementalFromParent { parent_snapshot_id }
        }
        Some(_) => SemanticPublishStrategy::FullRebuild,
        None => SemanticPublishStrategy::CurrentSnapshotOnly,
    }
}

pub(super) fn semantic_publish_plan(
    parent_snapshot_id: Option<String>,
    parent_complete: bool,
    current_snapshot_files: &[VisibleSnapshotFile],
    deleted_paths: &[VisibleFileKey],
) -> SemanticPublishPlan {
    SemanticPublishPlan {
        strategy: semantic_publish_strategy(parent_snapshot_id, parent_complete),
        changed_paths: current_snapshot_files.iter().map(VisibleSnapshotFile::key).collect(),
        deleted_paths: deleted_paths.iter().cloned().collect(),
    }
}

pub(super) fn prepare_semantic_rows_for_files(
    client: &mut impl GenericClient,
    adapter: &PostgresBaselineAdapter,
    visible_files: &[VisibleSnapshotFile],
    model_id: &str,
    dimension: usize,
) -> Result<PreparedSemanticRows, SearchError> {
    if visible_files.is_empty() {
        return Ok(PreparedSemanticRows::default());
    }

    // Deduplicated: two files with identical content under two roots share ONE file object, and
    // that is deliberate — the object describes content, so they also share one embedding.
    let file_object_ids = visible_files
        .iter()
        .map(|file| file.file_object_id.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let items_query = format!(
        "SELECT foi.file_object_id, foi.ordinal, foi.symbol_name, foi.kind,
                foi.line_start, foi.line_end, foi.graph_context, co.text
         FROM {} foi
         JOIN {} co ON co.content_hash = foi.content_hash
         WHERE foi.file_object_id = ANY($1)
         ORDER BY foi.file_object_id, foi.ordinal",
        adapter.table("file_object_items"),
        adapter.table("content_objects"),
    );
    let item_rows = client.query(&items_query, &[&file_object_ids])?;

    let mut items_by_object: HashMap<String, Vec<postgres::Row>> = HashMap::new();
    for row in item_rows {
        items_by_object.entry(row.get("file_object_id")).or_default().push(row);
    }

    // Walked from the FILES, not from the objects. `file_object_id` is derived from content, so
    // it stops being one-to-one the moment two roots hold the same bytes at the same relative
    // path — and rebuilding identity backwards from it drops one of those files entirely rather
    // than merely mislabelling it.
    let mut pending_rows = Vec::new();
    let mut embedding_keys = Vec::new();
    let mut seen_keys = HashSet::new();
    for file in visible_files {
        let Some(items) = items_by_object.get(&file.file_object_id) else {
            continue;
        };
        for row in items {
            let graph_context: Option<String> = row.get("graph_context");
            let embedding_key = crate::document::semantic_key_from_parts(
                &file.path,
                row.get("kind"),
                row.get("symbol_name"),
                graph_context.as_deref().unwrap_or(""),
                row.get("text"),
            );
            if seen_keys.insert(embedding_key.clone()) {
                embedding_keys.push(embedding_key.clone());
            }
            pending_rows.push(PendingSemanticRow {
                collection: file.collection.clone(),
                root_id: file.root_id.clone(),
                path: file.path.clone(),
                ordinal: row.get("ordinal"),
                symbol_name: row.get("symbol_name"),
                kind: row.get("kind"),
                line_start: row.get("line_start"),
                line_end: row.get("line_end"),
                embedding_key,
            });
        }
    }

    let embeddings =
        load_embeddings_from_client(client, adapter, &embedding_keys, model_id, dimension)?;
    let mut prepared_rows = PreparedSemanticRows::default();
    prepared_rows.rows.reserve(pending_rows.len());
    for pending_row in pending_rows {
        if let Some(embedding) = embeddings.get(&pending_row.embedding_key) {
            prepared_rows.rows.push(ServingSemanticRow {
                collection: pending_row.collection,
                root_id: pending_row.root_id,
                path: pending_row.path,
                ordinal: pending_row.ordinal,
                symbol_name: pending_row.symbol_name,
                kind: pending_row.kind,
                line_start: pending_row.line_start,
                line_end: pending_row.line_end,
                vector_text: format_pgvector_text(embedding),
            });
        } else {
            prepared_rows.missing_embeddings += 1;
        }
    }
    Ok(prepared_rows)
}

pub(super) fn delete_serving_semantic_rows(
    tx: &mut Transaction<'_>,
    adapter: &PostgresBaselineAdapter,
    snapshot_id: &str,
    model_id: &str,
    dimension: usize,
) -> Result<(), SearchError> {
    tx.execute(
        &format!(
            "DELETE FROM {} WHERE snapshot_id = $1 AND model_id = $2 AND dimension = $3",
            adapter.table("serving_semantic")
        ),
        &[&snapshot_id, &model_id, &(dimension as i32)],
    )?;
    Ok(())
}

pub(super) fn copy_parent_serving_semantic_rows(
    tx: &mut Transaction<'_>,
    adapter: &PostgresBaselineAdapter,
    snapshot_id: &str,
    parent_snapshot_id: &str,
    model_id: &str,
    dimension: usize,
) -> Result<usize, SearchError> {
    let query = format!(
        "INSERT INTO {} (
            snapshot_id, collection, root_id, path, ordinal, symbol_name, kind,
            line_start, line_end, model_id, dimension, embedding
         )
         SELECT $1, parent.collection, parent.root_id, parent.path, parent.ordinal,
                parent.symbol_name, parent.kind, parent.line_start, parent.line_end,
                parent.model_id, parent.dimension, parent.embedding
         FROM {} parent
         WHERE parent.snapshot_id = $2
           AND parent.model_id = $3
           AND parent.dimension = $4
           AND NOT EXISTS (
               SELECT 1 FROM {} sf
               WHERE sf.snapshot_id = $1
                 AND sf.collection = parent.collection
                 AND sf.root_id = parent.root_id
                 AND sf.path = parent.path
           )
           AND NOT EXISTS (
               SELECT 1 FROM {} sd
               WHERE sd.snapshot_id = $1
                 AND sd.collection = parent.collection
                 AND sd.root_id = parent.root_id
                 AND sd.path = parent.path
           )",
        adapter.table("serving_semantic"),
        adapter.table("serving_semantic"),
        adapter.table("snapshot_files"),
        adapter.table("snapshot_deletions"),
    );
    Ok(tx.execute(&query, &[&snapshot_id, &parent_snapshot_id, &model_id, &(dimension as i32)])?
        as usize)
}

pub(super) fn insert_serving_semantic_rows(
    tx: &mut Transaction<'_>,
    adapter: &PostgresBaselineAdapter,
    snapshot_id: &str,
    model_id: &str,
    dimension: usize,
    rows: &[ServingSemanticRow],
) -> Result<usize, SearchError> {
    if rows.is_empty() {
        return Ok(0);
    }

    let dimension = dimension as i32;
    let mut inserted = 0usize;
    for batch in rows.chunks(SERVING_SEMANTIC_BATCH_SIZE) {
        let mut values = Vec::with_capacity(batch.len());
        let mut params: Vec<&(dyn postgres::types::ToSql + Sync)> =
            Vec::with_capacity(batch.len() * 12);
        for (index, row) in batch.iter().enumerate() {
            let base = index * 12;
            values.push(format!(
                "(${}, ${}, ${}, ${}, ${}, ${}, ${}, ${}, ${}, ${}, ${}, ${}::text::vector)",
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
                base + 11,
                base + 12
            ));
            params.push(&snapshot_id);
            params.push(&row.collection);
            params.push(&row.root_id);
            params.push(&row.path);
            params.push(&row.ordinal);
            params.push(&row.symbol_name);
            params.push(&row.kind);
            params.push(&row.line_start);
            params.push(&row.line_end);
            params.push(&model_id);
            params.push(&dimension);
            params.push(&row.vector_text);
        }
        let query = format!(
            "INSERT INTO {} (
                snapshot_id, collection, root_id, path, ordinal, symbol_name, kind,
                line_start, line_end, model_id, dimension, embedding
             ) VALUES {}",
            adapter.table("serving_semantic"),
            values.join(", ")
        );
        inserted += tx.execute(&query, &params)? as usize;
    }
    Ok(inserted)
}

pub(super) fn format_pgvector_text(embedding: &[f32]) -> String {
    format!("[{}]", embedding.iter().map(|value| value.to_string()).collect::<Vec<_>>().join(","))
}
