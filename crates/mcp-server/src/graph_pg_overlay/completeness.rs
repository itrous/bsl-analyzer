use std::path::Path;

use bsl_search::{GraphDynamicCallRecord, GraphDynamicQueryRecord, WorkspaceRoots};
use rusqlite::Connection;

pub(super) fn read_sqlite_completeness(
    conn: &Connection,
) -> rusqlite::Result<(Vec<GraphDynamicCallRecord>, Vec<GraphDynamicQueryRecord>)> {
    let dynamic_calls = {
        let mut stmt = conn.prepare(
            "SELECT caller_id, method_lower, caller_root_id, caller_path, count FROM dynamic_calls",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(GraphDynamicCallRecord {
                caller_id: r.get(0)?,
                method_lower: r.get(1)?,
                caller_root_id: r.get(2)?,
                caller_path: r.get(3)?,
                count: r.get(4)?,
            })
        })?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let dynamic_queries = {
        let mut stmt =
            conn.prepare("SELECT node_id, file_root_id, file_path FROM dynamic_queries")?;
        let rows = stmt.query_map([], |r| {
            Ok(GraphDynamicQueryRecord {
                node_id: r.get(0)?,
                file_root_id: r.get(1)?,
                file_path: r.get(2)?,
            })
        })?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    Ok((dynamic_calls, dynamic_queries))
}

pub(super) fn collect_overlay_completeness(
    roots: &WorkspaceRoots,
    dynamic_calls: &[(String, String, String, u32)],
    dynamic_queries: &[(String, String)],
) -> Result<(Vec<GraphDynamicCallRecord>, Vec<GraphDynamicQueryRecord>), String> {
    let mut calls = Vec::with_capacity(dynamic_calls.len());
    for (caller_id, method_lower, file, count) in dynamic_calls {
        let fk = roots
            .key_of_path(Path::new(file))
            .ok_or_else(|| format!("reprojected dynamic call file outside roots: {file}"))?;
        calls.push(GraphDynamicCallRecord {
            caller_id: caller_id.clone(),
            method_lower: method_lower.clone(),
            caller_root_id: fk.root_id,
            caller_path: fk.path,
            count: i64::from(*count),
        });
    }
    let mut queries = Vec::with_capacity(dynamic_queries.len());
    for (node_id, file) in dynamic_queries {
        let fk = roots
            .key_of_path(Path::new(file))
            .ok_or_else(|| format!("reprojected dynamic query file outside roots: {file}"))?;
        queries.push(GraphDynamicQueryRecord {
            node_id: node_id.clone(),
            file_root_id: fk.root_id,
            file_path: fk.path,
        });
    }
    Ok((calls, queries))
}

/// Build a portable SQLite call-graph database for `workspace_root` at `out_path` for CLI
/// baseline publishing (`bsl-analyzer graph baseline publish`). Returns the number of `.bsl`
/// modules indexed.
pub fn build_sqlite_graph_for_cli(
    workspace_root: &Path,
    out_path: &Path,
    platform: bsl_platform::ProcessPlatform,
) -> anyhow::Result<usize> {
    let exclusions = crate::project::at(workspace_root)
        .ok()
        .and_then(|proj| {
            crate::cache::WorkspaceCacheLayout::for_project(&proj, None, workspace_root, None).ok()
        })
        .map(|layout| layout.exclusions(workspace_root))
        .unwrap_or_default();
    let project = crate::graph::ProjectSnapshot::load_excluding(workspace_root, &exclusions);
    let universe = crate::graph::universe::ScannedUniverse::scan_project(&project);
    let fp = crate::graph::scan::fingerprint_of_project(
        &universe.stats,
        &project,
        platform.snapshot_fingerprint(),
    )
    .ok_or_else(|| anyhow::anyhow!("incomplete portable workspace fingerprint"))?;
    let meta = crate::graph_db::GraphMeta {
        revision: 1,
        fingerprint: fp,
        files: universe.files.len(),
        built_at: chrono::Utc::now().to_rfc3339(),
        publication_id: format!("cli-publish-{}", std::process::id()),
    };
    let summary = crate::graph_db::build_graph_database_inner(
        &project,
        &universe,
        out_path,
        crate::graph::build::GRAPH_BUILD_BATCH,
        &meta,
        None,
        None,
    )?;
    Ok(summary.modules)
}
