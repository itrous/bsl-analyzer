use std::collections::{HashMap, HashSet};
use std::io::Write;

use postgres::Transaction;

use crate::error::SearchError;

use super::{
    io_err, pg_err, push_copy_text, retention, GraphDynamicCallRecord, GraphDynamicQueryRecord,
    PostgresGraphBaselineAdapter,
};

pub(super) fn migrate_completeness_tables(
    adapter: &PostgresGraphBaselineAdapter,
    tx: &mut Transaction<'_>,
) -> Result<(), SearchError> {
    let snapshots = adapter.table("graph_snapshots");
    let nodes = adapter.table("graph_nodes");
    let dynamic_calls = adapter.table("graph_dynamic_calls");
    let dynamic_queries = adapter.table("graph_dynamic_queries");

    tx.batch_execute(&format!(
        "\
        ALTER TABLE {nodes} ADD COLUMN IF NOT EXISTS name_lower TEXT NOT NULL DEFAULT '';\
        UPDATE {nodes} \
            SET name_lower = lower(translate(name, \
                'ABCDEFGHIJKLMNOPQRSTUVWXYZАБВГДЕЁЖЗИЙКЛМНОПРСТУФХЦЧШЩЪЫЬЭЮЯ', \
                'abcdefghijklmnopqrstuvwxyzабвгдеёжзийклмнопрстуфхцчшщъыьэюя')) \
            WHERE name_lower = '';\
        CREATE INDEX IF NOT EXISTS idx_gn_export_name_lower \
            ON {nodes} (snapshot_id, name_lower) WHERE kind = 'method' AND is_export = 1;\
        CREATE TABLE IF NOT EXISTS {dynamic_calls} (\
            snapshot_id TEXT NOT NULL REFERENCES {snapshots}(snapshot_id) ON DELETE CASCADE,\
            caller_id TEXT NOT NULL,\
            method_lower TEXT NOT NULL,\
            caller_root_id TEXT NOT NULL,\
            caller_path TEXT NOT NULL,\
            count BIGINT NOT NULL,\
            PRIMARY KEY (snapshot_id, caller_id, method_lower, caller_root_id, caller_path)\
        );\
        CREATE TABLE IF NOT EXISTS {dynamic_queries} (\
            snapshot_id TEXT NOT NULL REFERENCES {snapshots}(snapshot_id) ON DELETE CASCADE,\
            node_id TEXT NOT NULL,\
            file_root_id TEXT NOT NULL,\
            file_path TEXT NOT NULL,\
            PRIMARY KEY (snapshot_id, node_id, file_root_id, file_path)\
        );\
        CREATE INDEX IF NOT EXISTS idx_gdc_method \
            ON {dynamic_calls} (snapshot_id, method_lower);\
        CREATE INDEX IF NOT EXISTS idx_gdc_caller \
            ON {dynamic_calls} (snapshot_id, caller_id);\
        CREATE INDEX IF NOT EXISTS idx_gdq_node \
            ON {dynamic_queries} (snapshot_id, node_id);\
        "
    ))
    .map_err(|e| pg_err("creating graph completeness tables and indexes", e))
}

pub(super) fn copy_completeness_tables(
    adapter: &PostgresGraphBaselineAdapter,
    tx: &mut Transaction<'_>,
    snapshot_id: &str,
    dynamic_calls: &[GraphDynamicCallRecord],
    dynamic_queries: &[GraphDynamicQueryRecord],
) -> Result<(), SearchError> {
    if !dynamic_calls.is_empty() {
        let tbl = adapter.table("graph_dynamic_calls");
        let mut writer = tx
            .copy_in(&format!(
                "COPY {tbl} (snapshot_id, caller_id, method_lower, caller_root_id, caller_path, count) FROM STDIN"
            ))
            .map_err(|e| pg_err("starting COPY graph_dynamic_calls", e))?;
        let mut line = String::with_capacity(256);
        for d in dynamic_calls {
            line.clear();
            push_copy_text(&mut line, snapshot_id);
            line.push('\t');
            push_copy_text(&mut line, &d.caller_id);
            line.push('\t');
            push_copy_text(&mut line, &d.method_lower);
            line.push('\t');
            push_copy_text(&mut line, &d.caller_root_id);
            line.push('\t');
            push_copy_text(&mut line, &d.caller_path);
            line.push('\t');
            line.push_str(&d.count.to_string());
            line.push('\n');
            writer
                .write_all(line.as_bytes())
                .map_err(|err| io_err("writing COPY graph_dynamic_calls row", err))?;
        }
        writer.finish().map_err(|e| pg_err("finishing COPY graph_dynamic_calls", e))?;
    }

    if !dynamic_queries.is_empty() {
        let tbl = adapter.table("graph_dynamic_queries");
        let mut writer = tx
            .copy_in(&format!(
                "COPY {tbl} (snapshot_id, node_id, file_root_id, file_path) FROM STDIN"
            ))
            .map_err(|e| pg_err("starting COPY graph_dynamic_queries", e))?;
        let mut line = String::with_capacity(256);
        for q in dynamic_queries {
            line.clear();
            push_copy_text(&mut line, snapshot_id);
            line.push('\t');
            push_copy_text(&mut line, &q.node_id);
            line.push('\t');
            push_copy_text(&mut line, &q.file_root_id);
            line.push('\t');
            push_copy_text(&mut line, &q.file_path);
            line.push('\n');
            writer
                .write_all(line.as_bytes())
                .map_err(|err| io_err("writing COPY graph_dynamic_queries row", err))?;
        }
        writer.finish().map_err(|e| pg_err("finishing COPY graph_dynamic_queries", e))?;
    }

    Ok(())
}

impl PostgresGraphBaselineAdapter {
    /// Sum dynamic call counts targeting each exported `method_lower` in `methods`,
    /// excluding callers in `masked_files`.
    pub fn dynamic_calls_to_exported_methods(
        &self,
        snapshot_id: &str,
        methods: &[String],
        masked_files: &[(String, String)],
    ) -> Result<HashMap<String, usize>, SearchError> {
        if methods.is_empty() {
            return Ok(HashMap::new());
        }
        let tbl = self.table("graph_dynamic_calls");
        let masked_roots: Vec<&str> = masked_files.iter().map(|(r, _)| r.as_str()).collect();
        let masked_paths: Vec<&str> = masked_files.iter().map(|(_, p)| p.as_str()).collect();
        retention::read_snapshot_consistent(self, snapshot_id, HashMap::is_empty, |tx| {
            let rows = tx
                .query(
                    &format!(
                        "SELECT dc.method_lower, COALESCE(SUM(dc.count), 0)::BIGINT \
                         FROM {tbl} dc \
                         WHERE dc.snapshot_id = $1 \
                           AND dc.method_lower = ANY($2) \
                           AND NOT EXISTS ( \
                               SELECT 1 FROM unnest($3::text[], $4::text[]) AS m(root_id, path) \
                               WHERE m.root_id = dc.caller_root_id AND m.path = dc.caller_path \
                           ) \
                         GROUP BY dc.method_lower"
                    ),
                    &[&snapshot_id, &methods, &masked_roots, &masked_paths],
                )
                .map_err(|e| pg_err("querying dynamic calls to exported methods", e))?;
            Ok(rows.into_iter().map(|r| (r.get(0), r.get::<_, i64>(1).max(0) as usize)).collect())
        })
    }

    /// Sum dynamic call counts targeting private `(method_lower, root_id, path)` tuples.
    pub fn dynamic_calls_to_private_methods(
        &self,
        snapshot_id: &str,
        targets: &[(String, String, String)],
    ) -> Result<HashMap<(String, String, String), usize>, SearchError> {
        if targets.is_empty() {
            return Ok(HashMap::new());
        }
        let tbl = self.table("graph_dynamic_calls");
        let methods: Vec<&str> = targets.iter().map(|(m, _, _)| m.as_str()).collect();
        let roots: Vec<&str> = targets.iter().map(|(_, r, _)| r.as_str()).collect();
        let paths: Vec<&str> = targets.iter().map(|(_, _, p)| p.as_str()).collect();
        retention::read_snapshot_consistent(self, snapshot_id, HashMap::is_empty, |tx| {
            let rows = tx
                .query(
                    &format!(
                        "SELECT dc.method_lower, dc.caller_root_id, dc.caller_path, \
                                COALESCE(SUM(dc.count), 0)::BIGINT \
                         FROM {tbl} dc \
                         JOIN unnest($2::text[], $3::text[], $4::text[]) AS t(m, r, p) \
                           ON dc.method_lower = t.m AND dc.caller_root_id = t.r AND dc.caller_path = t.p \
                         WHERE dc.snapshot_id = $1 \
                         GROUP BY dc.method_lower, dc.caller_root_id, dc.caller_path"
                    ),
                    &[&snapshot_id, &methods, &roots, &paths],
                )
                .map_err(|e| pg_err("querying dynamic calls to private methods", e))?;
            Ok(rows
                .into_iter()
                .map(|r| ((r.get(0), r.get(1), r.get(2)), r.get::<_, i64>(3).max(0) as usize))
                .collect())
        })
    }

    /// Sum outgoing dynamic calls from `caller_ids` grouped by `method_lower`,
    /// excluding callers in `masked_files`.
    pub fn dynamic_calls_from_callers(
        &self,
        snapshot_id: &str,
        caller_ids: &[String],
        masked_files: &[(String, String)],
    ) -> Result<HashMap<String, usize>, SearchError> {
        if caller_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let tbl = self.table("graph_dynamic_calls");
        let masked_roots: Vec<&str> = masked_files.iter().map(|(r, _)| r.as_str()).collect();
        let masked_paths: Vec<&str> = masked_files.iter().map(|(_, p)| p.as_str()).collect();
        retention::read_snapshot_consistent(self, snapshot_id, HashMap::is_empty, |tx| {
            let rows = tx
                .query(
                    &format!(
                        "SELECT dc.method_lower, COALESCE(SUM(dc.count), 0)::BIGINT \
                         FROM {tbl} dc \
                         WHERE dc.snapshot_id = $1 \
                           AND dc.caller_id = ANY($2) \
                           AND NOT EXISTS ( \
                               SELECT 1 FROM unnest($3::text[], $4::text[]) AS m(root_id, path) \
                               WHERE m.root_id = dc.caller_root_id AND m.path = dc.caller_path \
                           ) \
                         GROUP BY dc.method_lower"
                    ),
                    &[&snapshot_id, &caller_ids, &masked_roots, &masked_paths],
                )
                .map_err(|e| pg_err("querying outgoing dynamic calls from callers", e))?;
            Ok(rows.into_iter().map(|r| (r.get(0), r.get::<_, i64>(1).max(0) as usize)).collect())
        })
    }

    /// Return the subset of `methods` that match at least one unmasked exported method
    /// in `graph_nodes`.
    pub fn existing_export_method_names(
        &self,
        snapshot_id: &str,
        methods: &[String],
        masked_files: &[(String, String)],
    ) -> Result<HashSet<String>, SearchError> {
        if methods.is_empty() {
            return Ok(HashSet::new());
        }
        let nodes = self.table("graph_nodes");
        let masked_roots: Vec<&str> = masked_files.iter().map(|(r, _)| r.as_str()).collect();
        let masked_paths: Vec<&str> = masked_files.iter().map(|(_, p)| p.as_str()).collect();
        retention::read_snapshot_consistent(self, snapshot_id, HashSet::is_empty, |tx| {
            let rows = tx
                .query(
                    &format!(
                        "SELECT DISTINCT n.name_lower \
                         FROM {nodes} n \
                         WHERE n.snapshot_id = $1 \
                           AND n.kind = 'method' \
                           AND n.is_export = 1 \
                           AND n.name_lower = ANY($2) \
                           AND NOT EXISTS ( \
                               SELECT 1 FROM unnest($3::text[], $4::text[]) AS m(root_id, path) \
                               WHERE m.root_id = n.file_root_id AND m.path = n.file_path \
                           )"
                    ),
                    &[&snapshot_id, &methods, &masked_roots, &masked_paths],
                )
                .map_err(|e| pg_err("checking unmasked exported method names", e))?;
            Ok(rows.into_iter().map(|r| r.get(0)).collect())
        })
    }

    /// Return unmasked `node_id`s from `node_ids` that appear in `graph_dynamic_queries`.
    pub fn dynamic_query_nodes_in(
        &self,
        snapshot_id: &str,
        node_ids: &[String],
        masked_files: &[(String, String)],
    ) -> Result<HashSet<String>, SearchError> {
        if node_ids.is_empty() {
            return Ok(HashSet::new());
        }
        let tbl = self.table("graph_dynamic_queries");
        let masked_roots: Vec<&str> = masked_files.iter().map(|(r, _)| r.as_str()).collect();
        let masked_paths: Vec<&str> = masked_files.iter().map(|(_, p)| p.as_str()).collect();
        retention::read_snapshot_consistent(self, snapshot_id, HashSet::is_empty, |tx| {
            let rows = tx
                .query(
                    &format!(
                        "SELECT DISTINCT dq.node_id \
                         FROM {tbl} dq \
                         WHERE dq.snapshot_id = $1 \
                           AND dq.node_id = ANY($2) \
                           AND NOT EXISTS ( \
                               SELECT 1 FROM unnest($3::text[], $4::text[]) AS m(root_id, path) \
                               WHERE m.root_id = dq.file_root_id AND m.path = dq.file_path \
                           )"
                    ),
                    &[&snapshot_id, &node_ids, &masked_roots, &masked_paths],
                )
                .map_err(|e| pg_err("querying dynamic query nodes", e))?;
            Ok(rows.into_iter().map(|r| r.get(0)).collect())
        })
    }

    /// Count distinct unmasked `node_id`s in `graph_dynamic_queries` excluding `exclude_node_ids`
    /// (which the caller already counts from the local overlay).
    pub fn dynamic_query_distinct_count_excluding(
        &self,
        snapshot_id: &str,
        masked_files: &[(String, String)],
        exclude_node_ids: &[String],
    ) -> Result<usize, SearchError> {
        let tbl = self.table("graph_dynamic_queries");
        let masked_roots: Vec<&str> = masked_files.iter().map(|(r, _)| r.as_str()).collect();
        let masked_paths: Vec<&str> = masked_files.iter().map(|(_, p)| p.as_str()).collect();
        retention::read_snapshot_consistent(
            self,
            snapshot_id,
            |count: &usize| *count == 0,
            |tx| {
                let row = tx
                    .query_one(
                        &format!(
                            "SELECT COUNT(DISTINCT dq.node_id)::BIGINT \
                             FROM {tbl} dq \
                             WHERE dq.snapshot_id = $1 \
                               AND NOT (dq.node_id = ANY($2)) \
                               AND NOT EXISTS ( \
                                   SELECT 1 FROM unnest($3::text[], $4::text[]) AS m(root_id, path) \
                                   WHERE m.root_id = dq.file_root_id AND m.path = dq.file_path \
                               )"
                        ),
                        &[&snapshot_id, &exclude_node_ids, &masked_roots, &masked_paths],
                    )
                    .map_err(|e| pg_err("counting distinct dynamic query nodes", e))?;
                Ok(row.get::<_, i64>(0).max(0) as usize)
            },
        )
    }
}
