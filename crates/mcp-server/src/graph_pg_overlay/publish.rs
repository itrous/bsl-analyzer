use std::path::Path;

use anyhow::Context;
use bsl_search::{
    GraphEdgeRecord, GraphFileRecord, GraphNodeRecord, GraphPublishInput, GraphPublishReport,
    GraphUnresolvedCallRecord, PostgresGraphBaselineAdapter,
};
use rusqlite::{Connection, OpenFlags};

use super::completeness;

/// Publish an already-built local SQLite `bsl-graph.db` directly to PostgreSQL
/// using bulk `COPY FROM STDIN` (strictly DML-only, `writer` role).
pub fn publish_sqlite_graph_to_postgres(
    sqlite_path: &Path,
    adapter: &PostgresGraphBaselineAdapter,
    snapshot_id: &str,
    branch: Option<&str>,
    commit_sha: Option<&str>,
    parent_snapshot_id: Option<&str>,
    prune_superseded: bool,
) -> anyhow::Result<GraphPublishReport> {
    let conn = Connection::open_with_flags(sqlite_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("opening SQLite graph database at {}", sqlite_path.display()))?;

    let read_meta = |key: &str| -> anyhow::Result<Option<String>> {
        use rusqlite::OptionalExtension;
        conn.query_row("SELECT value FROM meta WHERE key = ?1", rusqlite::params![key], |r| {
            r.get(0)
        })
        .optional()
        .with_context(|| format!("reading SQLite meta.{key}"))
    };

    let sqlite_schema_version: u32 = read_meta("schema_version")?
        .and_then(|v| v.parse().ok())
        .unwrap_or(crate::graph_db::SCHEMA_VERSION);
    let fingerprint: u64 = read_meta("fingerprint")?.and_then(|v| v.parse().ok()).unwrap_or(0);
    let topology_fp: u64 = read_meta("topology_fp")?.and_then(|v| v.parse().ok()).unwrap_or(0);
    let platform_help_fp: u64 =
        read_meta("platform_help_fp")?.and_then(|v| v.parse().ok()).unwrap_or(0);
    let casing_variants: Vec<String> = read_meta("casing_variants")?
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    let unread_paths_json = read_meta("unread_paths")?.unwrap_or_else(|| "[]".to_owned());

    let nodes: Vec<GraphNodeRecord> = {
        let mut stmt = conn.prepare(
            "SELECT id, kind, name, qualified, module, file_root_id, file_path, \
                    name_offset, sig_end, src_start, src_end, dispatch, is_export, addressable \
             FROM nodes",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(GraphNodeRecord {
                id: r.get(0)?,
                kind: r.get(1)?,
                name: r.get(2)?,
                qualified: r.get(3)?,
                module: r.get(4)?,
                file_root_id: r.get(5)?,
                file_path: r.get(6)?,
                name_offset: r.get(7)?,
                sig_end: r.get(8)?,
                src_start: r.get(9)?,
                src_end: r.get(10)?,
                dispatch: r.get(11)?,
                is_export: r.get::<_, Option<i64>>(12)?.map(|v| v != 0),
                addressable: r.get::<_, i64>(13)? != 0,
            })
        })?;
        rows.collect::<rusqlite::Result<_>>()?
    };

    let edges: Vec<GraphEdgeRecord> = {
        let mut stmt = conn.prepare(
            "SELECT from_id, to_id, kind, provenance, call_start, call_end, call_absent, crosses FROM edges",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(GraphEdgeRecord {
                from_id: r.get(0)?,
                to_id: r.get(1)?,
                kind: r.get(2)?,
                provenance: r.get(3)?,
                call_start: r.get(4)?,
                call_end: r.get(5)?,
                call_absent: r.get(6)?,
                crosses: r.get::<_, i64>(7)? != 0,
            })
        })?;
        rows.collect::<rusqlite::Result<_>>()?
    };

    let in_degrees: Vec<(String, usize)> = {
        let mut stmt = conn.prepare("SELECT id, degree FROM in_degree")?;
        let rows =
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };

    let files: Vec<GraphFileRecord> = {
        let mut stmt =
            conn.prepare("SELECT root_id, path, content_hash, fingerprint, sig_hash FROM files")?;
        let rows = stmt.query_map([], |r| {
            let blob: Vec<u8> = r.get(2)?;
            let mut content_hash = [0u8; 32];
            if blob.len() == 32 {
                content_hash.copy_from_slice(&blob);
            }
            Ok(GraphFileRecord {
                root_id: r.get(0)?,
                path: r.get(1)?,
                content_hash,
                fingerprint: r.get::<_, i64>(3)? as u64,
                sig_hash: r.get::<_, Option<i64>>(4)?.map(|v| v as u64),
            })
        })?;
        rows.collect::<rusqlite::Result<_>>()?
    };

    let unresolved_calls: Vec<GraphUnresolvedCallRecord> = {
        let mut stmt = conn.prepare(
            "SELECT target_scope, method_lower, caller_root_id, caller_path FROM unresolved_calls",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(GraphUnresolvedCallRecord {
                target_scope: r.get(0)?,
                method_lower: r.get(1)?,
                caller_root_id: r.get(2)?,
                caller_path: r.get(3)?,
            })
        })?;
        rows.collect::<rusqlite::Result<_>>()?
    };

    let (dynamic_calls, dynamic_queries) = completeness::read_sqlite_completeness(&conn)?;

    let input = GraphPublishInput {
        snapshot_id,
        sqlite_schema_version,
        branch,
        commit_sha,
        parent_snapshot_id,
        fingerprint,
        topology_fp,
        platform_help_fp,
        casing_variants: &casing_variants,
        unread_paths_json: &unread_paths_json,
        nodes: &nodes,
        edges: &edges,
        in_degrees: &in_degrees,
        files: &files,
        unresolved_calls: &unresolved_calls,
        dynamic_calls: &dynamic_calls,
        dynamic_queries: &dynamic_queries,
        prune_superseded,
    };

    adapter
        .publish_snapshot(&input)
        .map_err(|e| anyhow::anyhow!("publishing SQLite graph to PostgreSQL: {e}"))
}
