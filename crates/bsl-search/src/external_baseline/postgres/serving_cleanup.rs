use std::collections::BTreeSet;

use postgres::{GenericClient, Transaction};

use super::{
    effective_snapshot_summary, read_embedding_identity_in, semantic_publication_setting,
    PostgresBaselineAdapter, SCHEMA_METADATA_TABLE, SEMANTIC_PUBLICATION_COMPLETE_PREFIX,
};
use crate::domain::CorpusId;
use crate::error::{reason, SearchError};
use crate::external_baseline::SupersededServingCleanupReport;

/// Atomically switches `snapshot_heads` for `(corpus, branch)` to `snapshot_id`, serialized
/// per `(schema, corpus, branch)` via a transaction-scoped advisory lock so concurrent first
/// publishes on a brand-new branch also observe the exact head they displace.
///
/// Returns `Some((previous_head_id, previous_head_xmin))` when this publish displaced a different
/// head snapshot.
pub(super) fn activate_branch_head(
    tx: &mut Transaction<'_>,
    adapter: &PostgresBaselineAdapter,
    corpus: &CorpusId,
    branch: &str,
    snapshot_id: &str,
) -> Result<Option<(String, String)>, SearchError> {
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtext($1), hashtext('bsl-search-head:' || $2 || ':' || $3))",
        &[&adapter.schema, &corpus.as_str(), &branch],
    )?;
    let previous_head: Option<(String, String)> = tx
        .query_opt(
            &format!(
                "SELECT h.snapshot_id, s.xmin::TEXT \
                 FROM {} h \
                 JOIN {} s ON s.id = h.snapshot_id \
                 WHERE h.corpus = $1 AND h.branch = $2 \
                 FOR UPDATE OF h",
                adapter.table("snapshot_heads"),
                adapter.table("snapshots"),
            ),
            &[&corpus.as_str(), &branch],
        )?
        .map(|row| (row.get(0), row.get(1)));
    let upsert_head = format!(
        "INSERT INTO {heads} (corpus, branch, snapshot_id, updated_at)
         VALUES ($1, $2, $3, NOW())
         ON CONFLICT (corpus, branch) DO UPDATE SET
            snapshot_id = EXCLUDED.snapshot_id,
            updated_at = NOW()
         WHERE (SELECT created_at FROM {snaps} WHERE id = {heads}.snapshot_id)
               < (SELECT created_at FROM {snaps} WHERE id = EXCLUDED.snapshot_id)",
        heads = adapter.table("snapshot_heads"),
        snaps = adapter.table("snapshots"),
    );
    let switched = tx.execute(&upsert_head, &[&corpus.as_str(), &branch, &snapshot_id])?;
    if switched > 0 {
        return Ok(previous_head.filter(|(prev, _)| prev != snapshot_id));
    }
    Ok(None)
}

/// Drops `serving_lexical` and `serving_semantic` rows (and exact semantic completion markers
/// for every removed `(model_id, dimension)`) belonging to the branch head displaced by this
/// publication once the new head is populated.
///
/// When `expected_previous_xmin` is provided, cleanup skips if the `snapshots` row version has
/// changed (e.g. the snapshot id was republished with new content after being displaced).
///
/// The snapshot header, `snapshot_files`, `snapshot_deletions`, `file_objects`, and
/// `semantic_embeddings` remain intact so parent-chain integrity and deduplication are preserved.
pub(super) fn prune_superseded_serving(
    adapter: &PostgresBaselineAdapter,
    corpus: &CorpusId,
    branch: &str,
    active_snapshot_id: &str,
    previous_head_id: &str,
    expected_previous_xmin: Option<&str>,
) -> Result<Option<SupersededServingCleanupReport>, SearchError> {
    let branch = branch.trim();
    if branch.is_empty() || previous_head_id.is_empty() || previous_head_id == active_snapshot_id {
        return Ok(None);
    }
    adapter.check_storage_readiness()?;
    let mut client = adapter.connect()?;
    let mut tx = client.transaction()?;

    // Lock the superseded snapshot row first so concurrent semantic publications
    // sharing this snapshot as a parent observe a consistent state.
    let existing = tx.query_opt(
        &format!(
            "SELECT xmin::TEXT FROM {} WHERE id = $1 AND corpus = $2 FOR UPDATE",
            adapter.table("snapshots")
        ),
        &[&previous_head_id, &corpus.as_str()],
    )?;
    let Some(existing_row) = existing else {
        tx.commit()?;
        return Ok(None);
    };
    if let Some(expected_xmin) = expected_previous_xmin {
        let actual_xmin: String = existing_row.get(0);
        if actual_xmin != expected_xmin {
            tx.commit()?;
            return Ok(None);
        }
    }

    // Never clear serving rows if any branch head still points at the superseded snapshot.
    // Even if another publish already advanced this branch beyond `active_snapshot_id`,
    // `previous_head_id` was atomically displaced by this publish (verified by `xmin` above)
    // and is safe to clean as long as no branch head references it.
    let still_head = tx.query_opt(
        &format!(
            "SELECT 1 FROM {} WHERE snapshot_id = $1 LIMIT 1",
            adapter.table("snapshot_heads")
        ),
        &[&previous_head_id],
    )?;
    if still_head.is_some() {
        tx.commit()?;
        return Ok(None);
    }

    let lexical_rows_deleted = tx.execute(
        &format!("DELETE FROM {} WHERE snapshot_id = $1", adapter.table("serving_lexical")),
        &[&previous_head_id],
    )?;

    // Collect every `(model_id, dimension)` whose serving rows are about to be removed, plus
    // the schema's global embedding identity (if set), so exact completion markers are cleared
    // for all models without using prefix matching (snapshot ids may contain `:`).
    let mut marker_identities: BTreeSet<(String, usize)> = BTreeSet::new();
    if let Some(identity) = read_embedding_identity_in(&mut tx, adapter)? {
        marker_identities.insert(identity);
    }

    let has_semantic = adapter.storage_table_exists(&mut tx, "serving_semantic")?;
    let semantic_rows_deleted = if has_semantic {
        let semantic_table = adapter.table("serving_semantic");
        let model_rows = tx.query(
            &format!(
                "SELECT DISTINCT model_id, dimension FROM {semantic_table} WHERE snapshot_id = $1"
            ),
            &[&previous_head_id],
        )?;
        for row in model_rows {
            let model_id: String = row.get(0);
            let dimension: i32 = row.get(1);
            if dimension > 0 {
                marker_identities.insert((model_id, dimension as usize));
            }
        }
        tx.execute(
            &format!("DELETE FROM {semantic_table} WHERE snapshot_id = $1"),
            &[&previous_head_id],
        )?
    } else {
        0
    };

    // Delete each exact completion marker only when no remaining `serving_semantic` row from
    // another snapshot encodes to the same colon-delimited key (e.g. `(u, "m:", 4)` vs `(u:m, "", 4)`).
    let metadata_table = adapter.table(SCHEMA_METADATA_TABLE);
    for (model_id, dimension) in &marker_identities {
        let setting = semantic_publication_setting(previous_head_id, model_id, *dimension);
        if has_semantic {
            let semantic_table = adapter.table("serving_semantic");
            tx.execute(
                &format!(
                    "DELETE FROM {metadata_table} \
                     WHERE setting = $1 \
                       AND NOT EXISTS ( \
                           SELECT 1 FROM {semantic_table} sem \
                           WHERE ('{SEMANTIC_PUBLICATION_COMPLETE_PREFIX}' \
                                  || sem.snapshot_id || ':' || sem.model_id || ':' \
                                  || sem.dimension::TEXT) = $1 \
                       )"
                ),
                &[&setting],
            )?;
        } else {
            tx.execute(&format!("DELETE FROM {metadata_table} WHERE setting = $1"), &[&setting])?;
        }
    }

    // Bump the snapshot row xmin when serving data was removed so any concurrent
    // `populate_serving_semantic` that planned to copy from this snapshot retries cleanly.
    if lexical_rows_deleted > 0 || semantic_rows_deleted > 0 {
        tx.execute(
            &format!(
                "UPDATE {} SET fingerprint = fingerprint WHERE id = $1",
                adapter.table("snapshots")
            ),
            &[&previous_head_id],
        )?;
    }

    tx.commit()?;
    Ok(Some(SupersededServingCleanupReport {
        snapshot_id: previous_head_id.to_owned(),
        lexical_rows_deleted,
        semantic_rows_deleted,
    }))
}

/// Counts distinct branched snapshots of `corpus` that still retain rows in `serving_lexical` or
/// `serving_semantic` even though no entry in `snapshot_heads` points to them.
///
/// Iterates the small `snapshots` catalog and probes serving tables via `EXISTS` so PostgreSQL
/// uses the `snapshot_id` indexes instead of scanning millions of serving rows.
pub(super) fn count_non_head_serving_snapshots(
    adapter: &PostgresBaselineAdapter,
    corpus: &CorpusId,
) -> Result<usize, SearchError> {
    adapter.check_storage_readiness()?;
    let mut client = adapter.connect()?;
    let has_semantic = adapter.storage_table_exists(&mut *client, "serving_semantic")?;
    let snapshots = adapter.table("snapshots");
    let heads = adapter.table("snapshot_heads");
    let lexical = adapter.table("serving_lexical");
    let sql = if has_semantic {
        let semantic = adapter.table("serving_semantic");
        format!(
            "SELECT COUNT(*)::BIGINT FROM {snapshots} s \
             WHERE s.corpus = $1 \
               AND s.branch IS NOT NULL AND btrim(s.branch) <> '' \
               AND NOT EXISTS (SELECT 1 FROM {heads} h WHERE h.snapshot_id = s.id) \
               AND (EXISTS (SELECT 1 FROM {lexical} l WHERE l.snapshot_id = s.id) \
                    OR EXISTS (SELECT 1 FROM {semantic} sem WHERE sem.snapshot_id = s.id))"
        )
    } else {
        format!(
            "SELECT COUNT(*)::BIGINT FROM {snapshots} s \
             WHERE s.corpus = $1 \
               AND s.branch IS NOT NULL AND btrim(s.branch) <> '' \
               AND NOT EXISTS (SELECT 1 FROM {heads} h WHERE h.snapshot_id = s.id) \
               AND EXISTS (SELECT 1 FROM {lexical} l WHERE l.snapshot_id = s.id)"
        )
    };
    let count: i64 = client.query_one(&sql, &[&corpus.as_str()])?.get(0);
    Ok(count.max(0) as usize)
}

/// Returns `true` when `snapshot_id` is a non-empty snapshot (of any corpus, regardless of its
/// current `snapshots.branch` metadata) that is no longer an active branch head and has no
/// `serving_lexical` rows — i.e., its serving index was pruned.
///
/// Intentionally empty snapshots (`total_documents == 0`, including empty deltas that delete all
/// parent files) return `false`.
pub(super) fn is_superseded_serving_pruned_in(
    client: &mut impl GenericClient,
    adapter: &PostgresBaselineAdapter,
    snapshot_id: &str,
) -> Result<bool, SearchError> {
    let sql = format!(
        "SELECT 1 FROM {snapshots} s \
         WHERE s.id = $1 \
           AND NOT EXISTS (SELECT 1 FROM {heads} h WHERE h.snapshot_id = s.id) \
           AND NOT EXISTS (SELECT 1 FROM {lexical} l WHERE l.snapshot_id = s.id) \
         LIMIT 1",
        snapshots = adapter.table("snapshots"),
        heads = adapter.table("snapshot_heads"),
        lexical = adapter.table("serving_lexical"),
    );
    if client.query_opt(&sql, &[&snapshot_id])?.is_none() {
        return Ok(false);
    }
    Ok(effective_snapshot_summary(client, adapter, snapshot_id)?.total_documents > 0)
}

pub(super) fn is_superseded_serving_pruned(
    adapter: &PostgresBaselineAdapter,
    snapshot_id: &str,
) -> Result<bool, SearchError> {
    adapter.check_storage_readiness()?;
    let mut client = adapter.connect()?;
    is_superseded_serving_pruned_in(&mut *client, adapter, snapshot_id)
}

pub(super) fn serving_pruned_error(snapshot_id: &str) -> SearchError {
    SearchError::named(
        reason::SERVING_PRUNED,
        format!(
            "snapshot '{snapshot_id}' is no longer an active branch head and its serving index \
             was pruned; select a branch head or republish with --keep-superseded-serving"
        ),
    )
}
