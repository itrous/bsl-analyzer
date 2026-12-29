use super::{
    pg_err, row_to_node, GraphGcReport, GraphNodeRecord, ModuleFirstMember,
    PostgresGraphBaselineAdapter,
};
use crate::error::SearchError;
use postgres::{IsolationLevel, Transaction};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GraphPrunePlan {
    pub(super) kept_heads: usize,
    pub(super) kept_non_heads: usize,
    pub(super) to_prune: Vec<String>,
}

pub(super) fn missing_graph_snapshot_error(snapshot_id: &str) -> SearchError {
    SearchError::ExternalBaseline(format!(
        "graph_snapshot_missing: pg graph baseline snapshot '{snapshot_id}' is no longer present \
         (pruned or superseded); reload graph"
    ))
}

pub(super) fn fetch_node_consistent(
    adapter: &PostgresGraphBaselineAdapter,
    snapshot_id: &str,
    id: &str,
) -> Result<Option<GraphNodeRecord>, SearchError> {
    let mut client = adapter.conn()?;
    let snapshots = adapter.table("graph_snapshots");
    let nodes = adapter.table("graph_nodes");
    let row = client
        .query_one(
            &format!(
                "SELECT n.id, n.kind, n.name, n.qualified, n.module, n.file_root_id, n.file_path, \
                        n.name_offset, n.sig_end, n.src_start, n.src_end, n.dispatch, n.is_export, n.addressable, \
                        EXISTS(SELECT 1 FROM {snapshots} WHERE snapshot_id = $1) AS snap_exists \
                 FROM (SELECT 1) _probe \
                 LEFT JOIN {nodes} n ON n.snapshot_id = $1 AND n.id = $2"
            ),
            &[&snapshot_id, &id],
        )
        .map_err(|e| pg_err("fetching graph node", e))?;
    if !row.get::<_, bool>(14) {
        return Err(missing_graph_snapshot_error(snapshot_id));
    }
    if row.get::<_, Option<String>>(0).is_none() {
        return Ok(None);
    }
    Ok(Some(row_to_node(&row)))
}

pub(super) fn synthesize_module_first_member_consistent(
    adapter: &PostgresGraphBaselineAdapter,
    snapshot_id: &str,
    lo: &str,
    hi: &str,
) -> Result<Option<ModuleFirstMember>, SearchError> {
    let mut client = adapter.conn()?;
    let snapshots = adapter.table("graph_snapshots");
    let nodes = adapter.table("graph_nodes");
    let row = client
        .query_one(
            &format!(
                "SELECT m.file_root_id, m.file_path, m.module, \
                        (m.id IS NOT NULL) AS has_row, \
                        EXISTS(SELECT 1 FROM {snapshots} WHERE snapshot_id = $1) AS snap_exists \
                 FROM (SELECT 1) _probe \
                 LEFT JOIN LATERAL ( \
                     SELECT id, file_root_id, file_path, module FROM {nodes} \
                     WHERE snapshot_id = $1 AND kind = 'method' AND id >= $2 AND id < $3 \
                     ORDER BY id LIMIT 1 \
                 ) m ON true"
            ),
            &[&snapshot_id, &lo, &hi],
        )
        .map_err(|e| pg_err("probing module first member", e))?;
    if !row.get::<_, bool>(4) {
        return Err(missing_graph_snapshot_error(snapshot_id));
    }
    if !row.get::<_, bool>(3) {
        return Ok(None);
    }
    Ok(Some((row.get(0), row.get(1), row.get(2))))
}

/// Executes a read query inside a read-only `REPEATABLE READ` transaction and verifies that
/// `snapshot_id` still exists in `graph_snapshots` in the exact same MVCC snapshot whenever
/// the query returns an empty result.
///
/// Non-empty results prove the snapshot existed (all child tables reference `graph_snapshots`
/// with `ON DELETE CASCADE`), so the hot path pays zero extra existence queries while empty
/// results never suffer a TOCTOU race with concurrent snapshot deletion.
pub(super) fn read_snapshot_consistent<T>(
    adapter: &PostgresGraphBaselineAdapter,
    snapshot_id: &str,
    is_empty: impl FnOnce(&T) -> bool,
    query: impl FnOnce(&mut Transaction<'_>) -> Result<T, SearchError>,
) -> Result<T, SearchError> {
    let mut client = adapter.conn()?;
    let mut tx = client
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .map_err(|e| pg_err("starting repeatable-read graph snapshot transaction", e))?;
    let out = query(&mut tx)?;
    if is_empty(&out) {
        let snapshots = adapter.table("graph_snapshots");
        let exists = tx
            .query_opt(
                &format!("SELECT 1 FROM {snapshots} WHERE snapshot_id = $1"),
                &[&snapshot_id],
            )
            .map_err(|e| pg_err("checking graph snapshot existence", e))?
            .is_some();
        if !exists {
            return Err(missing_graph_snapshot_error(snapshot_id));
        }
    }
    tx.commit().map_err(|e| pg_err("committing read-only graph transaction", e))?;
    Ok(out)
}

/// Plans which non-head graph snapshots to prune.
///
/// Active branch heads (`is_head == true`) are never pruned, and they count toward the
/// `keep_last` total budget so `--keep-last 2` with two active branches keeps only those
/// two heads (and `--keep-last 0` keeps active heads only).
pub(super) fn plan_graph_prune(rows: &[(String, bool)], keep_last: usize) -> GraphPrunePlan {
    let kept_heads = rows.iter().filter(|(_, is_head)| *is_head).count();
    let non_head_budget = keep_last.saturating_sub(kept_heads);
    let mut kept_non_heads = 0usize;
    let mut to_prune = Vec::new();
    for (id, is_head) in rows {
        if *is_head {
            continue;
        }
        if kept_non_heads < non_head_budget {
            kept_non_heads += 1;
        } else {
            to_prune.push(id.clone());
        }
    }
    GraphPrunePlan { kept_heads, kept_non_heads, to_prune }
}

/// Acquires a schema-wide transaction-scoped advisory lock serializing graph publish and prune
/// mutations before any `graph_snapshots` / `graph_snapshot_heads` row locks are taken.
///
/// Readers never take this lock, and acquiring one fixed key at transaction start makes
/// lock-order inversion deadlocks between republishing a snapshot id, switching branch heads,
/// and pruning non-head snapshots impossible.
pub(super) fn lock_graph_publish_schema(
    adapter: &PostgresGraphBaselineAdapter,
    tx: &mut Transaction<'_>,
) -> Result<(), SearchError> {
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtext($1), hashtext('bsl-graph-publish'))",
        &[&adapter.schema],
    )
    .map_err(|e| pg_err("acquiring graph schema publish advisory lock", e))?;
    Ok(())
}

/// Updates `graph_snapshot_heads` for `branch` (when present), optionally deletes the
/// superseded head of that branch if no other branch head points at it, and returns
/// `(pruned_superseded_snapshot_id, remaining_non_head_snapshots)`.
///
/// Caller must already hold [`lock_graph_publish_schema`] in `tx`.
pub(super) fn switch_head_and_prune_superseded(
    adapter: &PostgresGraphBaselineAdapter,
    tx: &mut Transaction<'_>,
    branch: Option<&str>,
    snapshot_id: &str,
    prune_superseded: bool,
) -> Result<(Option<String>, usize), SearchError> {
    let snapshots = adapter.table("graph_snapshots");
    let heads = adapter.table("graph_snapshot_heads");

    let mut pruned_superseded = None;
    if let Some(branch) = branch.map(str::trim).filter(|b| !b.is_empty()) {
        let previous_head: Option<String> = tx
            .query_opt(
                &format!("SELECT snapshot_id FROM {heads} WHERE branch = $1 FOR UPDATE"),
                &[&branch],
            )
            .map_err(|e| pg_err("reading previous graph branch head", e))?
            .map(|row| row.get(0));

        tx.execute(
            &format!(
                "INSERT INTO {heads} (branch, snapshot_id, updated_at) VALUES ($1, $2, now()) \
                 ON CONFLICT (branch) DO UPDATE SET snapshot_id = EXCLUDED.snapshot_id, updated_at = now()"
            ),
            &[&branch, &snapshot_id],
        )
        .map_err(|e| pg_err("updating graph_snapshot_heads", e))?;

        if prune_superseded {
            if let Some(prev) = previous_head.filter(|prev| prev != snapshot_id) {
                let deleted = delete_non_head_graph_snapshot(tx, &snapshots, &heads, &prev)?;
                if deleted {
                    pruned_superseded = Some(prev);
                }
            }
        }
    }

    let non_head_count: i64 = tx
        .query_one(
            &format!(
                "SELECT COUNT(*)::BIGINT FROM {snapshots} s \
                 WHERE NOT EXISTS (SELECT 1 FROM {heads} h WHERE h.snapshot_id = s.snapshot_id)"
            ),
            &[],
        )
        .map_err(|e| pg_err("counting non-head graph snapshots", e))?
        .get(0);

    Ok((pruned_superseded, non_head_count.max(0) as usize))
}

/// Atomically deletes a graph snapshot only if no branch head currently points to it,
/// clearing any `parent_snapshot_id` pointers referencing it so `inspect` never shows dangling links.
fn delete_non_head_graph_snapshot(
    tx: &mut Transaction<'_>,
    snapshots: &str,
    heads: &str,
    snapshot_id: &str,
) -> Result<bool, SearchError> {
    let locked = tx
        .query_opt(
            &format!("SELECT 1 FROM {snapshots} WHERE snapshot_id = $1 FOR UPDATE"),
            &[&snapshot_id],
        )
        .map_err(|e| pg_err("locking graph snapshot for prune", e))?;
    if locked.is_none() {
        return Ok(false);
    }
    let is_head = tx
        .query_opt(
            &format!("SELECT 1 FROM {heads} WHERE snapshot_id = $1 LIMIT 1"),
            &[&snapshot_id],
        )
        .map_err(|e| pg_err("rechecking graph head before delete", e))?;
    if is_head.is_some() {
        return Ok(false);
    }
    tx.execute(
        &format!("UPDATE {snapshots} SET parent_snapshot_id = NULL WHERE parent_snapshot_id = $1"),
        &[&snapshot_id],
    )
    .map_err(|e| pg_err("clearing parent_snapshot_id before graph delete", e))?;
    let deleted = tx
        .execute(
            &format!(
                "DELETE FROM {snapshots} \
                 WHERE snapshot_id = $1 \
                   AND NOT EXISTS (SELECT 1 FROM {heads} h WHERE h.snapshot_id = $1)"
            ),
            &[&snapshot_id],
        )
        .map_err(|e| pg_err("deleting non-head graph snapshot", e))?;
    Ok(deleted > 0)
}

pub(super) fn prune_snapshots(
    adapter: &PostgresGraphBaselineAdapter,
    keep_last: usize,
    execute: bool,
) -> Result<GraphGcReport, SearchError> {
    let mut client = adapter.conn()?;
    let snapshots = adapter.table("graph_snapshots");
    let heads = adapter.table("graph_snapshot_heads");
    let scan_sql = format!(
        "SELECT s.snapshot_id, EXISTS(SELECT 1 FROM {heads} h WHERE h.snapshot_id = s.snapshot_id) AS is_head \
         FROM {snapshots} s ORDER BY s.created_at DESC, s.snapshot_id DESC"
    );

    let (kept_heads, kept_non_heads, pruned_snapshot_ids) = if execute {
        // Plan and execute under the same schema publish lock so a concurrent republish of an
        // existing snapshot_id cannot make a newly published snapshot look stale to prune.
        let mut tx =
            client.transaction().map_err(|e| pg_err("starting graph prune transaction", e))?;
        lock_graph_publish_schema(adapter, &mut tx)?;
        let rows =
            tx.query(&scan_sql, &[]).map_err(|e| pg_err("scanning snapshots for prune", e))?;
        let ordered: Vec<(String, bool)> =
            rows.into_iter().map(|row| (row.get::<_, String>(0), row.get::<_, bool>(1))).collect();
        let plan = plan_graph_prune(&ordered, keep_last);
        let mut deleted = Vec::new();
        for id in &plan.to_prune {
            if delete_non_head_graph_snapshot(&mut tx, &snapshots, &heads, id)? {
                deleted.push(id.clone());
            }
        }
        let post_row = tx
            .query_one(
                &format!(
                    "SELECT \
                        COUNT(*) FILTER (WHERE EXISTS (SELECT 1 FROM {heads} h WHERE h.snapshot_id = s.snapshot_id))::BIGINT, \
                        COUNT(*) FILTER (WHERE NOT EXISTS (SELECT 1 FROM {heads} h WHERE h.snapshot_id = s.snapshot_id))::BIGINT \
                     FROM {snapshots} s"
                ),
                &[],
            )
            .map_err(|e| pg_err("counting remaining graph snapshots after prune", e))?;
        let kept_heads = post_row.get::<_, i64>(0).max(0) as usize;
        let kept_non_heads = post_row.get::<_, i64>(1).max(0) as usize;
        tx.commit().map_err(|e| pg_err("committing graph prune", e))?;
        (kept_heads, kept_non_heads, deleted)
    } else {
        let rows =
            client.query(&scan_sql, &[]).map_err(|e| pg_err("scanning snapshots for prune", e))?;
        let ordered: Vec<(String, bool)> =
            rows.into_iter().map(|row| (row.get::<_, String>(0), row.get::<_, bool>(1))).collect();
        let plan = plan_graph_prune(&ordered, keep_last);
        (plan.kept_heads, plan.kept_non_heads, plan.to_prune)
    };

    Ok(GraphGcReport {
        executed: execute,
        kept_snapshots: kept_heads + kept_non_heads,
        kept_heads,
        kept_non_heads,
        pruned_snapshot_ids,
    })
}

#[cfg(test)]
mod tests {
    use super::plan_graph_prune;

    fn sample_rows() -> Vec<(String, bool)> {
        vec![
            ("dev-3".to_owned(), true),
            ("dev-2".to_owned(), false),
            ("vendor-2".to_owned(), true),
            ("dev-1".to_owned(), false),
            ("vendor-1".to_owned(), false),
        ]
    }

    #[test]
    fn keep_last_counts_active_heads_in_total_budget() {
        let rows = sample_rows();

        // Two active heads + keep_last=2 => 0 non-heads kept, all 3 historical pruned.
        let p2 = plan_graph_prune(&rows, 2);
        assert_eq!(p2.kept_heads, 2);
        assert_eq!(p2.kept_non_heads, 0);
        assert_eq!(p2.to_prune, vec!["dev-2", "dev-1", "vendor-1"]);

        // Two active heads + keep_last=3 => 1 newest non-head kept.
        let p3 = plan_graph_prune(&rows, 3);
        assert_eq!(p3.kept_heads, 2);
        assert_eq!(p3.kept_non_heads, 1);
        assert_eq!(p3.to_prune, vec!["dev-1", "vendor-1"]);
    }

    #[test]
    fn keep_last_zero_or_smaller_than_heads_never_prunes_active_heads() {
        let rows = sample_rows();

        for keep_last in [0, 1] {
            let plan = plan_graph_prune(&rows, keep_last);
            assert_eq!(plan.kept_heads, 2);
            assert_eq!(plan.kept_non_heads, 0);
            assert_eq!(plan.to_prune, vec!["dev-2", "dev-1", "vendor-1"]);
        }
    }
}
