use std::collections::{HashMap, HashSet};
use std::path::Path;

use bsl_search::{
    GraphDynamicCallRecord, GraphDynamicQueryRecord, GraphEdgeRecord, GraphNodeRecord,
    GraphSnapshotRecord, PostgresGraphBaselineAdapter, WorkspaceRoots,
};
use rusqlite::Connection;
use stdx::case::CaseExt;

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

/// Pure aux-object casing check against baseline `casing_variants` and the masked outgoing edges.
/// Returns `Err(fallback_reason)` when incremental overlay reprojection could split an undeclared
/// or inconsistently-cased aux object instead of matching a cold rebuild.
pub(super) fn check_overlay_aux_casing_local(
    casing_variants: &[String],
    rows: &ide::ReprojectedRows,
    masked_pg_edges: &[GraphEdgeRecord],
) -> Result<(), String> {
    if !rows.casing_variant_objects.is_empty() {
        return Err(format!(
            "overlay reprojection introduced casing-variant objects: {}",
            rows.casing_variant_objects.join(", ")
        ));
    }

    let variant_keys: HashSet<&str> =
        casing_variants.iter().map(String::as_str).filter(|s| !s.is_empty()).collect();
    let aux_key = |etype: &str, obj: &str| format!("{}/{}", etype.fold_lower(), obj.fold_lower());
    let touches_variant = |id: &str| -> bool {
        crate::graph_db::aux_object(id)
            .is_some_and(|(etype, obj)| variant_keys.contains(aux_key(etype, obj).as_str()))
    };

    let mut masked_obj: HashMap<(String, String), &str> = HashMap::new();
    for edge in masked_pg_edges {
        if touches_variant(&edge.to_id) {
            return Err(format!("overlay drops/keeps casing-variant object {}", edge.to_id));
        }
        if let Some((etype, obj)) = crate::graph_db::aux_object(&edge.to_id) {
            masked_obj.entry((etype.fold_lower(), obj.fold_lower())).or_insert(obj);
        }
    }

    let reprojected_aux = rows
        .nodes
        .iter()
        .map(|n| n.id.as_str())
        .chain(rows.edges.iter().flat_map(|e| [e.from_id.as_str(), e.to_id.as_str()]));
    for id in reprojected_aux {
        if touches_variant(id) {
            return Err(format!("overlay touches casing-variant object {id}"));
        }
        if let Some((etype, obj)) = crate::graph_db::aux_object(id) {
            if let Some(&stored) = masked_obj.get(&(etype.fold_lower(), obj.fold_lower())) {
                if stored != obj {
                    return Err(format!(
                        "overlay aux object casing drift ({obj} vs stored {stored})"
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Fetch existing PG aux node IDs for `rows` and mirror SQLite's `incremental_safety_check`
/// for aux-object casing so PG overlay never splits an undeclared object into two nodes.
pub(super) fn existing_aux_and_check_casing(
    adapter: &PostgresGraphBaselineAdapter,
    snapshot: &GraphSnapshotRecord,
    rows: &ide::ReprojectedRows,
    masked_pg_edges: &[GraphEdgeRecord],
    is_body_node_kind: fn(&str) -> bool,
) -> anyhow::Result<Result<HashSet<String>, String>> {
    if let Err(reason) =
        check_overlay_aux_casing_local(&snapshot.casing_variants, rows, masked_pg_edges)
    {
        return Ok(Err(reason));
    }

    let mut aux_ids: Vec<String> = Vec::new();
    for row in &rows.nodes {
        if row.file.is_none() || !is_body_node_kind(row.kind) {
            aux_ids.push(row.id.clone());
        }
    }
    aux_ids.sort();
    aux_ids.dedup();
    let existing_aux = adapter
        .existing_node_ids(&snapshot.snapshot_id, &aux_ids)
        .map_err(|e| anyhow::anyhow!("checking existing PG aux nodes: {e}"))?;

    // Check whether reprojection drops the last incoming edge to an undeclared aux node
    // (`file_path.is_none()`): PG overlay only masks `method`/`module` nodes, so keeping an
    // orphaned undeclared aux node would diverge from a cold rebuild.
    let mut dropped_aux_counts: HashMap<&str, usize> = HashMap::new();
    for edge in masked_pg_edges {
        if crate::graph_db::aux_object(&edge.to_id).is_some() {
            *dropped_aux_counts.entry(edge.to_id.as_str()).or_insert(0) += 1;
        }
    }
    for edge in &rows.edges {
        dropped_aux_counts.remove(edge.to_id.as_str());
    }
    if !dropped_aux_counts.is_empty() {
        let mut dropped_ids: Vec<String> =
            dropped_aux_counts.keys().map(|id| (*id).to_owned()).collect();
        dropped_ids.sort();
        let in_degrees = adapter
            .in_degree_batch(&snapshot.snapshot_id, &dropped_ids)
            .map_err(|e| anyhow::anyhow!("checking PG in-degree for dropped aux nodes: {e}"))?;
        let zeroed: Vec<String> = dropped_ids
            .into_iter()
            .filter(|id| {
                let dropped = dropped_aux_counts.get(id.as_str()).copied().unwrap_or(0);
                in_degrees.get(id).copied().unwrap_or(0) <= dropped
            })
            .collect();
        if !zeroed.is_empty() {
            let nodes = adapter.fetch_nodes_batch(&snapshot.snapshot_id, &zeroed).map_err(|e| {
                anyhow::anyhow!("checking PG metadata ownership for aux nodes: {e}")
            })?;
            if let Some(orphan) = orphaned_undeclared_aux(&zeroed, &nodes) {
                return Ok(Err(format!("overlay drops last edge to undeclared aux node {orphan}")));
            }
        }
    }

    // For brand-new aux IDs not exact-matched in PG baseline, verify no differently-cased
    // object of the same MDO type already lives in PG baseline across `mdo`/`attribute`/`ts_attr`.
    let mut new_aux_by_type: HashMap<&str, Vec<&str>> = HashMap::new();
    let reprojected_aux = rows
        .nodes
        .iter()
        .map(|n| n.id.as_str())
        .chain(rows.edges.iter().flat_map(|e| [e.from_id.as_str(), e.to_id.as_str()]));
    for id in reprojected_aux {
        if !existing_aux.contains(id) {
            if let Some((etype, obj)) = crate::graph_db::aux_object(id) {
                new_aux_by_type.entry(etype).or_default().push(obj);
            }
        }
    }
    for (etype, objs) in new_aux_by_type {
        let mut baseline_nodes: Vec<GraphNodeRecord> = Vec::new();
        for (sql_kind, prefix) in crate::graph_db::aux_kind_prefixes(etype) {
            let existing = adapter
                .fetch_nodes_by_kind_prefix(&snapshot.snapshot_id, sql_kind, &prefix)
                .map_err(|e| anyhow::anyhow!("checking PG aux casing for {prefix}: {e}"))?;
            baseline_nodes.extend(existing);
        }
        if let Err(reason) = check_prefix_aux_casing(&objs, &baseline_nodes) {
            return Ok(Err(reason));
        }
    }

    Ok(Ok(existing_aux))
}

fn check_prefix_aux_casing(
    objs: &[&str],
    baseline_nodes: &[GraphNodeRecord],
) -> Result<(), String> {
    let mut stored_by_folded: HashMap<String, &str> = HashMap::new();
    for node in baseline_nodes {
        if let Some((_, obj)) = crate::graph_db::aux_object(&node.id) {
            stored_by_folded.entry(obj.fold_lower()).or_insert(obj);
        }
    }
    for &obj in objs {
        if let Some(&stored) = stored_by_folded.get(&obj.fold_lower()) {
            if stored != obj {
                return Err(format!(
                    "overlay aux object casing drift ({obj} vs PG baseline {stored})"
                ));
            }
        }
    }
    Ok(())
}

fn orphaned_undeclared_aux<'a>(
    zeroed: &'a [String],
    nodes: &HashMap<String, GraphNodeRecord>,
) -> Option<&'a str> {
    zeroed
        .iter()
        .find(|id| nodes.get(id.as_str()).is_some_and(|node| node.file_path.is_none()))
        .map(String::as_str)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_rows() -> ide::ReprojectedRows {
        ide::ReprojectedRows {
            declared_names: Default::default(),
            nodes: Vec::new(),
            edges: Vec::new(),
            sig_hashes: Default::default(),
            casing_variant_objects: Vec::new(),
            unresolved_calls: Vec::new(),
            dynamic_calls: Vec::new(),
            dynamic_queries: Vec::new(),
        }
    }

    fn edge_to(to_id: &str) -> ide::graph_index::EdgeRow {
        ide::graph_index::EdgeRow {
            from_id: "method/common/МодульБ/Б".to_owned(),
            to_id: to_id.to_owned(),
            kind: "manager_access",
            provenance: "static",
            call_start: None,
            call_end: None,
            call_site_absent: None,
            crosses: false,
        }
    }

    fn pg_edge_to(to_id: &str) -> GraphEdgeRecord {
        GraphEdgeRecord {
            from_id: "method/common/МодульБ/Б".to_owned(),
            to_id: to_id.to_owned(),
            kind: "manager_access".to_owned(),
            provenance: "static".to_owned(),
            call_start: None,
            call_end: None,
            call_absent: None,
            crosses: false,
        }
    }

    #[test]
    fn overlay_casing_check_rejects_baseline_casing_variant_and_masked_drift() {
        let mut rows = empty_rows();
        rows.edges.push(edge_to("mdo/Catalog/НЕОБЪЯВЛЕННЫЙ"));

        let err = check_overlay_aux_casing_local(&["catalog/необъявленный".to_owned()], &rows, &[])
            .unwrap_err();
        assert!(err.contains("casing-variant"), "{err}");

        let err =
            check_overlay_aux_casing_local(&[], &rows, &[pg_edge_to("mdo/Catalog/Необъявленный")])
                .unwrap_err();
        assert!(err.contains("casing drift"), "{err}");

        let ok_rows = ide::ReprojectedRows {
            edges: vec![edge_to("mdo/Catalog/Товары")],
            ..empty_rows()
        };
        assert!(check_overlay_aux_casing_local(
            &["catalog/необъявленный".to_owned()],
            &ok_rows,
            &[pg_edge_to("mdo/Catalog/Товары")],
        )
        .is_ok());
    }

    fn pg_node(id: &str, kind: &str, file_path: Option<&str>) -> GraphNodeRecord {
        GraphNodeRecord {
            id: id.to_owned(),
            kind: kind.to_owned(),
            name: String::new(),
            qualified: String::new(),
            module: None,
            file_root_id: file_path.map(|_| "base".to_owned()),
            file_path: file_path.map(str::to_owned),
            name_offset: None,
            sig_end: None,
            src_start: None,
            src_end: None,
            dispatch: None,
            is_export: None,
            addressable: true,
        }
    }

    #[test]
    fn prefix_casing_catches_ts_attr_and_cross_kind_drift() {
        let prefixes = crate::graph_db::aux_kind_prefixes("Catalog");
        assert!(prefixes.iter().any(|(k, p)| *k == "attribute" && p == "ts_attr/Catalog/"));

        let ts_node = pg_node("ts_attr/Catalog/Товары/ТС/Колонка", "attribute", None);
        let err = check_prefix_aux_casing(&["ТОВАРЫ"], &[ts_node]).unwrap_err();
        assert!(err.contains("PG baseline Товары"), "{err}");

        let mdo_node = pg_node("mdo/Catalog/Необъявленный", "mdo", None);
        let err = check_prefix_aux_casing(&["НЕОБЪЯВЛЕННЫЙ"], &[mdo_node]).unwrap_err();
        assert!(err.contains("PG baseline Необъявленный"), "{err}");
    }

    #[test]
    fn orphaned_undeclared_aux_triggers_only_for_unowned_nodes() {
        let id = "mdo/Catalog/Товары".to_owned();
        let undeclared: HashMap<_, _> = [(id.clone(), pg_node(&id, "mdo", None))].into();
        assert_eq!(
            orphaned_undeclared_aux(std::slice::from_ref(&id), &undeclared),
            Some(id.as_str())
        );

        let declared: HashMap<_, _> =
            [(id.clone(), pg_node(&id, "mdo", Some("Catalogs/Товары.xml")))].into();
        assert_eq!(orphaned_undeclared_aux(&[id], &declared), None);
    }
}
