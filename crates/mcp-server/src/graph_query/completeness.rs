use std::collections::{HashMap, HashSet};

use ide::NeighborsParams;
use rusqlite::{params, Connection, OptionalExtension};
use stdx::case::CaseExt;

use super::{GraphBackend, GraphDb, StoredNode};
use crate::graph_pg_overlay::PgGraphBackend;

/// Completeness signals derived from the graph store for one `neighbors` query.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct GraphCompletenessHints {
    pub(crate) unresolved_in_calls: usize,
    pub(crate) unresolved_in_methods: usize,
    pub(crate) unresolved_in_method: Option<String>,
    pub(crate) unresolved_out_calls: usize,
    pub(crate) dynamic_out_queries: usize,
    pub(crate) dynamic_in_queries: usize,
}

impl GraphCompletenessHints {
    pub(crate) fn is_incomplete(&self) -> bool {
        self.unresolved_in_calls > 0
            || self.unresolved_out_calls > 0
            || self.dynamic_out_queries > 0
            || self.dynamic_in_queries > 0
    }
}

fn has_query_target(ids: &[String]) -> bool {
    const PREFIXES: [&str; 4] = ["mdo/", "attribute/", "tabular_section/", "ts_attr/"];
    ids.iter().any(|id| PREFIXES.iter().any(|prefix| id.starts_with(prefix)))
}

pub(super) fn completeness_hints_for_neighbors(
    graph: &GraphDb,
    root: &StoredNode,
    params: &NeighborsParams<'_>,
    in_expanded: &[String],
    out_expanded: &[String],
) -> anyhow::Result<GraphCompletenessHints> {
    let wants_call =
        (params.edge_kind_filter.is_empty() || params.edge_kind_filter.iter().any(|k| k == "call"))
            && (params.provenance_filter.is_empty()
                || params.provenance_filter.iter().any(|p| {
                    matches!(p.as_str(), "resolved" | "unresolved" | "visibility_blocked")
                }));
    let wants_query = (params.edge_kind_filter.is_empty()
        || params.edge_kind_filter.iter().any(|k| k == "query_ref"))
        && (params.provenance_filter.is_empty()
            || params.provenance_filter.iter().any(|p| p == "inferred"));

    if !wants_call && !wants_query {
        return Ok(GraphCompletenessHints::default());
    }

    let in_nodes = if wants_call && !in_expanded.is_empty() {
        fetch_expanded_nodes(graph, root, in_expanded)?
    } else {
        Vec::new()
    };

    match &graph.backend {
        GraphBackend::Sqlite(conn) => sqlite_completeness_hints(
            conn,
            wants_call,
            wants_query,
            &in_nodes,
            in_expanded,
            out_expanded,
        ),
        GraphBackend::PostgresOverlay(pg) => {
            pg_completeness_hints(pg, wants_call, wants_query, &in_nodes, in_expanded, out_expanded)
        }
    }
}

fn fetch_expanded_nodes(
    graph: &GraphDb,
    root: &StoredNode,
    expanded: &[String],
) -> anyhow::Result<Vec<StoredNode>> {
    let mut nodes = Vec::with_capacity(expanded.len());
    if expanded.len() == 1 && expanded[0] == root.id {
        nodes.push(root.clone());
    } else {
        let batch = graph.fetch_nodes_batch(expanded)?;
        for id in expanded {
            if let Some(n) = batch.get(id) {
                nodes.push(n.clone());
            }
        }
    }
    Ok(nodes)
}

fn record_in_method(hints: &mut GraphCompletenessHints, name: &str, count: usize) {
    if count == 0 {
        return;
    }
    hints.unresolved_in_calls += count;
    hints.unresolved_in_methods += 1;
    if hints.unresolved_in_method.is_none() {
        hints.unresolved_in_method = Some(name.to_owned());
    }
}

fn sqlite_completeness_hints(
    conn: &Connection,
    wants_call: bool,
    wants_query: bool,
    in_nodes: &[StoredNode],
    in_expanded: &[String],
    out_expanded: &[String],
) -> anyhow::Result<GraphCompletenessHints> {
    let mut hints = GraphCompletenessHints::default();

    if wants_call && !in_nodes.is_empty() {
        let mut seen_export_names: HashSet<String> = HashSet::new();
        let mut stmt_export = conn.prepare_cached(
            "SELECT COALESCE(SUM(count), 0) FROM dynamic_calls WHERE method_lower = ?1",
        )?;
        let mut stmt_private = conn.prepare_cached(
            "SELECT COALESCE(SUM(count), 0) FROM dynamic_calls \
             WHERE method_lower = ?1 AND caller_root_id = ?2 AND caller_path = ?3",
        )?;
        for n in in_nodes {
            if n.kind != "method" {
                continue;
            }
            let lower = n.name.fold_lower();
            let count: i64 = if n.is_export == Some(true) {
                if !seen_export_names.insert(lower.clone()) {
                    continue;
                }
                stmt_export.query_row(params![lower], |r| r.get(0))?
            } else if let Some(file) = &n.file {
                stmt_private.query_row(params![lower, file.root_id, file.path], |r| r.get(0))?
            } else {
                0
            };
            record_in_method(&mut hints, &n.name, count.max(0) as usize);
        }
    }

    if wants_call && !out_expanded.is_empty() {
        let mut stmt = conn.prepare_cached(
            "SELECT COALESCE(SUM(dc.count), 0) FROM dynamic_calls dc \
             WHERE dc.caller_id = ?1 \
               AND EXISTS ( \
                   SELECT 1 FROM nodes n \
                   WHERE n.kind = 'method' AND n.is_export = 1 AND n.name_lower = dc.method_lower \
               )",
        )?;
        for id in out_expanded {
            let count: i64 = stmt.query_row(params![id], |r| r.get(0))?;
            hints.unresolved_out_calls += count.max(0) as usize;
        }
    }

    if wants_query && !out_expanded.is_empty() {
        let mut stmt =
            conn.prepare_cached("SELECT 1 FROM dynamic_queries WHERE node_id = ?1 LIMIT 1")?;
        for id in out_expanded {
            if stmt.query_row(params![id], |_| Ok(())).optional()?.is_some() {
                hints.dynamic_out_queries += 1;
            }
        }
    }

    if wants_query && has_query_target(in_expanded) {
        let count: i64 =
            conn.query_row("SELECT COUNT(DISTINCT node_id) FROM dynamic_queries", [], |r| {
                r.get(0)
            })?;
        hints.dynamic_in_queries = count.max(0) as usize;
    }

    Ok(hints)
}

fn pg_completeness_hints(
    pg: &PgGraphBackend,
    wants_call: bool,
    wants_query: bool,
    in_nodes: &[StoredNode],
    in_expanded: &[String],
    out_expanded: &[String],
) -> anyhow::Result<GraphCompletenessHints> {
    let adapter = pg.adapter();
    let snapshot_id = &pg.snapshot().snapshot_id;
    let overlay = pg.overlay();
    let masked_files: Vec<(String, String)> = overlay.masked_files.iter().cloned().collect();
    let mut hints = GraphCompletenessHints::default();

    if wants_call && !in_nodes.is_empty() {
        let mut export_methods: Vec<(String, String)> = Vec::new();
        let mut seen_export_names: HashSet<String> = HashSet::new();
        let mut private_targets: Vec<(String, String, String, String)> = Vec::new();
        for n in in_nodes {
            if n.kind != "method" {
                continue;
            }
            let lower = n.name.fold_lower();
            if n.is_export == Some(true) {
                if seen_export_names.insert(lower.clone()) {
                    export_methods.push((n.name.clone(), lower));
                }
            } else if let Some(file) = &n.file {
                private_targets.push((
                    n.name.clone(),
                    lower,
                    file.root_id.clone(),
                    file.path.clone(),
                ));
            }
        }

        if !export_methods.is_empty() {
            let names: Vec<String> = export_methods.iter().map(|(_, l)| l.clone()).collect();
            let pg_counts = adapter
                .dynamic_calls_to_exported_methods(snapshot_id, &names, &masked_files)
                .map_err(|e| anyhow::anyhow!("pg dynamic_calls_to_exported_methods: {e}"))?;
            for (display_name, lower) in export_methods {
                let mut total = pg_counts.get(&lower).copied().unwrap_or(0);
                for dc in &overlay.dynamic_calls {
                    if dc.method_lower == lower {
                        total += dc.count.max(0) as usize;
                    }
                }
                record_in_method(&mut hints, &display_name, total);
            }
        }

        if !private_targets.is_empty() {
            let pg_query_targets: Vec<(String, String, String)> = private_targets
                .iter()
                .filter(|(_, _, r, p)| !overlay.masked_files.contains(&(r.clone(), p.clone())))
                .map(|(_, l, r, p)| (l.clone(), r.clone(), p.clone()))
                .collect();
            let pg_counts = adapter
                .dynamic_calls_to_private_methods(snapshot_id, &pg_query_targets)
                .map_err(|e| anyhow::anyhow!("pg dynamic_calls_to_private_methods: {e}"))?;
            for (display_name, lower, root_id, path) in private_targets {
                let mut total = pg_counts
                    .get(&(lower.clone(), root_id.clone(), path.clone()))
                    .copied()
                    .unwrap_or(0);
                for dc in &overlay.dynamic_calls {
                    if dc.method_lower == lower
                        && dc.caller_root_id == root_id
                        && dc.caller_path == path
                    {
                        total += dc.count.max(0) as usize;
                    }
                }
                record_in_method(&mut hints, &display_name, total);
            }
        }
    }

    if wants_call && !out_expanded.is_empty() {
        let mut counts_by_method: HashMap<String, usize> = adapter
            .dynamic_calls_from_callers(snapshot_id, out_expanded, &masked_files)
            .map_err(|e| anyhow::anyhow!("pg dynamic_calls_from_callers: {e}"))?;
        let out_set: HashSet<&str> = out_expanded.iter().map(String::as_str).collect();
        for dc in &overlay.dynamic_calls {
            if out_set.contains(dc.caller_id.as_str()) {
                *counts_by_method.entry(dc.method_lower.clone()).or_default() +=
                    dc.count.max(0) as usize;
            }
        }
        if !counts_by_method.is_empty() {
            let overlay_exports: HashSet<String> = overlay
                .nodes
                .values()
                .filter(|n| n.kind == "method" && n.is_export == Some(true))
                .map(|n| n.name.fold_lower())
                .collect();
            let need_pg: Vec<String> = counts_by_method
                .keys()
                .filter(|m| !overlay_exports.contains(*m))
                .cloned()
                .collect();
            let pg_exports = adapter
                .existing_export_method_names(snapshot_id, &need_pg, &masked_files)
                .map_err(|e| anyhow::anyhow!("pg existing_export_method_names: {e}"))?;
            for (method, count) in counts_by_method {
                if overlay_exports.contains(&method) || pg_exports.contains(&method) {
                    hints.unresolved_out_calls += count;
                }
            }
        }
    }

    if wants_query && !out_expanded.is_empty() {
        let mut matched: HashSet<String> = adapter
            .dynamic_query_nodes_in(snapshot_id, out_expanded, &masked_files)
            .map_err(|e| anyhow::anyhow!("pg dynamic_query_nodes_in: {e}"))?;
        let out_set: HashSet<&str> = out_expanded.iter().map(String::as_str).collect();
        for dq in &overlay.dynamic_queries {
            if out_set.contains(dq.node_id.as_str()) {
                matched.insert(dq.node_id.clone());
            }
        }
        hints.dynamic_out_queries = matched.len();
    }

    if wants_query && has_query_target(in_expanded) {
        let overlay_ids: Vec<String> = overlay
            .dynamic_queries
            .iter()
            .map(|dq| dq.node_id.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let pg_only = adapter
            .dynamic_query_distinct_count_excluding(snapshot_id, &masked_files, &overlay_ids)
            .map_err(|e| anyhow::anyhow!("pg dynamic_query_distinct_count_excluding: {e}"))?;
        hints.dynamic_in_queries = pg_only + overlay_ids.len();
    }

    Ok(hints)
}
