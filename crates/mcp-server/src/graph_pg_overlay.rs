//! Composite PostgreSQL Graph Baseline + Local Overlay backend and SQLite→PG
//! bulk publisher for `mcp-server`.
//!
//! Model:
//!   `resolved graph view = PG graph baseline (selected snapshot) + local overlay (changed_files ∪ affected_callers)`
//!
//! All query operations execute batched SQL against PostgreSQL (no N+1 roundtrips)
//! and merge local overlay nodes, edges, file masks, and `in_degree` deltas so
//! responses match a cold local SQLite build.

mod completeness;
mod publish;

pub use publish::publish_sqlite_graph_to_postgres;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use bsl_search::{
    FileKey, GraphDynamicCallRecord, GraphDynamicQueryRecord, GraphEdgeRecord, GraphFileRecord,
    GraphNodeRecord, GraphSnapshotRecord, PostgresGraphBaselineAdapter,
};
use ide::Direction;

use crate::graph_db::GraphFp;
use crate::graph_query::{
    edge_kind, method_id_range, node_kind, provenance, StoredEdge, StoredNode,
};

/// Immutable local overlay applied on top of a PostgreSQL baseline snapshot.
/// Built for `changed_files ∪ affected_callers`; empty on a clean checkout.
#[derive(Debug, Clone, Default)]
pub struct PgGraphOverlay {
    /// `(root_id, path)` file keys whose PG baseline nodes and outgoing edges are masked.
    pub masked_files: HashSet<(String, String)>,
    /// PG baseline node IDs belonging to `masked_files`.
    pub masked_node_ids: HashSet<String>,
    /// Reprojected nodes from `changed_files ∪ affected_callers` (keyed by canonical node `id`).
    pub(crate) nodes: HashMap<String, StoredNode>,
    /// Reprojected outgoing edges grouped by `from_id`.
    pub(crate) edges_by_from: HashMap<String, Vec<StoredEdge>>,
    /// Reprojected incoming edges grouped by `to_id`.
    pub(crate) edges_by_to: HashMap<String, Vec<StoredEdge>>,
    /// Net delta to apply on top of PG `graph_in_degree` for affected target nodes:
    /// `delta = overlay_in_count - masked_pg_outgoing_count`.
    pub in_degree_delta: HashMap<String, i64>,
    /// Node count delta relative to PG baseline (`overlay_new_nodes - masked_pg_nodes`).
    pub node_count_delta_by_kind: HashMap<String, i64>,
    /// Distinct module count delta relative to PG baseline (accounts for both explicit
    /// `module` rows and synthesized module owners of `method` rows).
    pub module_count_delta: i64,
    /// Edge count delta relative to PG baseline (`overlay_edges - masked_pg_edges`).
    pub edge_count_delta: i64,
    /// Client-to-server edge count delta.
    pub crosses_delta: i64,
    /// Provenance edge count delta.
    pub provenance_delta: HashMap<String, i64>,
    /// Reprojected dynamic calls for masked files.
    pub(crate) dynamic_calls: Vec<GraphDynamicCallRecord>,
    /// Reprojected dynamic query nodes for masked files.
    pub(crate) dynamic_queries: Vec<GraphDynamicQueryRecord>,
}

fn is_body_node_kind(kind: &str) -> bool {
    matches!(kind, "method" | "module")
}

impl PgGraphOverlay {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.masked_files.is_empty()
            && self.masked_node_ids.is_empty()
            && self.nodes.is_empty()
            && self.edges_by_from.is_empty()
            && self.dynamic_calls.is_empty()
            && self.dynamic_queries.is_empty()
    }

    /// Construct an overlay from the masked PG subset and freshly reprojected local rows.
    pub(crate) fn from_reprojected(
        masked_files: HashSet<(String, String)>,
        masked_pg_nodes: &[GraphNodeRecord],
        masked_pg_edges: &[GraphEdgeRecord],
        new_nodes: Vec<StoredNode>,
        new_edges: Vec<StoredEdge>,
    ) -> Self {
        let mut masked_node_ids = HashSet::with_capacity(masked_pg_nodes.len());
        let mut node_count_delta_by_kind: HashMap<String, i64> = HashMap::new();
        let mut masked_modules: HashSet<String> = HashSet::new();
        for n in masked_pg_nodes {
            masked_node_ids.insert(n.id.clone());
            *node_count_delta_by_kind.entry(n.kind.clone()).or_default() -= 1;
            if n.kind == "module" {
                masked_modules.insert(n.id.clone());
            } else if n.kind == "method" {
                if let Some(m) = ide::module_id_of_method(&n.id) {
                    masked_modules.insert(m);
                }
            }
        }

        let mut in_degree_delta: HashMap<String, i64> = HashMap::new();
        let mut provenance_delta: HashMap<String, i64> = HashMap::new();
        let mut edge_count_delta: i64 = 0;
        let mut crosses_delta: i64 = 0;
        for e in masked_pg_edges {
            *in_degree_delta.entry(e.to_id.clone()).or_default() -= 1;
            *provenance_delta.entry(e.provenance.clone()).or_default() -= 1;
            edge_count_delta -= 1;
            if e.crosses {
                crosses_delta -= 1;
            }
        }

        let mut nodes = HashMap::with_capacity(new_nodes.len());
        let mut new_modules: HashSet<String> = HashSet::new();
        for n in new_nodes {
            *node_count_delta_by_kind.entry(n.kind.clone()).or_default() += 1;
            if n.kind == "module" {
                new_modules.insert(n.id.clone());
            } else if n.kind == "method" {
                if let Some(m) = ide::module_id_of_method(&n.id) {
                    new_modules.insert(m);
                }
            }
            nodes.insert(n.id.clone(), n);
        }
        let module_count_delta = new_modules.len() as i64 - masked_modules.len() as i64;

        let mut edges_by_from: HashMap<String, Vec<StoredEdge>> = HashMap::new();
        let mut edges_by_to: HashMap<String, Vec<StoredEdge>> = HashMap::new();
        for e in new_edges {
            *in_degree_delta.entry(e.to.clone()).or_default() += 1;
            *provenance_delta.entry(e.provenance.clone()).or_default() += 1;
            edge_count_delta += 1;
            if e.crosses {
                crosses_delta += 1;
            }
            edges_by_from.entry(e.from.clone()).or_default().push(e.clone());
            edges_by_to.entry(e.to.clone()).or_default().push(e);
        }

        Self {
            masked_files,
            masked_node_ids,
            nodes,
            edges_by_from,
            edges_by_to,
            in_degree_delta,
            node_count_delta_by_kind,
            module_count_delta,
            edge_count_delta,
            crosses_delta,
            provenance_delta,
            dynamic_calls: Vec::new(),
            dynamic_queries: Vec::new(),
        }
    }

    pub fn is_pg_node_masked(&self, node: &GraphNodeRecord) -> bool {
        if self.masked_node_ids.contains(&node.id) || self.nodes.contains_key(&node.id) {
            return true;
        }
        if is_body_node_kind(&node.kind) {
            if let (Some(ref rid), Some(ref path)) = (&node.file_root_id, &node.file_path) {
                return self.masked_files.contains(&(rid.clone(), path.clone()));
            }
        }
        false
    }
}

/// Composite read-only backend combining a PostgreSQL baseline snapshot with a local overlay.
#[derive(Debug, Clone)]
pub struct PgGraphBackend {
    adapter: PostgresGraphBaselineAdapter,
    snapshot: GraphSnapshotRecord,
    overlay: Arc<PgGraphOverlay>,
}

impl PgGraphBackend {
    pub fn new(
        adapter: PostgresGraphBaselineAdapter,
        snapshot: GraphSnapshotRecord,
        overlay: PgGraphOverlay,
    ) -> Self {
        Self { adapter, snapshot, overlay: Arc::new(overlay) }
    }

    pub fn snapshot(&self) -> &GraphSnapshotRecord {
        &self.snapshot
    }

    pub fn adapter(&self) -> &PostgresGraphBaselineAdapter {
        &self.adapter
    }

    pub fn overlay(&self) -> &PgGraphOverlay {
        &self.overlay
    }

    pub fn freshness_token(&self) -> (u64, GraphFp, bool) {
        (
            1,
            GraphFp {
                files: self.snapshot.fingerprint,
                topology: self.snapshot.topology_fp,
                platform_help: self.snapshot.platform_help_fp,
            },
            false,
        )
    }

    pub fn publication_id(&self) -> String {
        format!("pg:{}:{}", self.adapter.schema(), self.snapshot.snapshot_id)
    }

    pub fn file_count(&self) -> usize {
        self.snapshot.file_count
    }

    pub(crate) fn fetch_node(&self, id: &str) -> anyhow::Result<Option<StoredNode>> {
        if let Some(local) = self.overlay.nodes.get(id) {
            return Ok(Some(local.clone()));
        }
        if self.overlay.masked_node_ids.contains(id) {
            return Ok(None);
        }
        let pg = self
            .adapter
            .fetch_node(&self.snapshot.snapshot_id, id)
            .map_err(|e| anyhow::anyhow!("pg fetch_node({id}): {e}"))?;
        match pg {
            Some(rec) if !self.overlay.is_pg_node_masked(&rec) => {
                Ok(Some(pg_record_to_stored(rec)))
            }
            _ => Ok(None),
        }
    }

    /// The local overlay masks base rows before they can be offered as a verified
    /// contribution to another workspace. Its own reprojected rows lack a paired file
    /// digest, so this path only lends immutable rows from the selected snapshot.
    fn hashed_methods(
        &self,
        query: &str,
        exact_id: bool,
        mut visit: impl FnMut(StoredNode, [u8; 32]),
    ) -> anyhow::Result<()> {
        self.adapter
            .visit_hashed_methods(&self.snapshot.snapshot_id, query, exact_id, |row, hash| {
                if !self.overlay.is_pg_node_masked(&row) {
                    visit(pg_record_to_stored(row), hash);
                }
            })
            .map_err(|error| anyhow::anyhow!("reading verified graph methods: {error}"))
    }

    pub(crate) fn worktree_method(
        &self,
        id: &str,
    ) -> anyhow::Result<Option<(StoredNode, Vec<u8>)>> {
        let mut result = None;
        self.hashed_methods(id, true, |row, hash| result = Some((row, hash.to_vec())))?;
        Ok(result)
    }

    pub(crate) fn visit_worktree_methods(
        &self,
        query: &str,
        mut visit: impl FnMut(&str, FileKey, &[u8]),
    ) -> anyhow::Result<()> {
        self.hashed_methods(query, false, |row, hash| {
            if let Some(key) = row.file {
                visit(&row.id, key, &hash);
            }
        })
    }

    pub(crate) fn fetch_nodes_batch(
        &self,
        ids: &[String],
    ) -> anyhow::Result<HashMap<String, StoredNode>> {
        let mut out = HashMap::with_capacity(ids.len());
        let mut missing = Vec::new();
        for id in ids {
            if let Some(local) = self.overlay.nodes.get(id) {
                out.insert(id.clone(), local.clone());
            } else if !self.overlay.masked_node_ids.contains(id) {
                missing.push(id.clone());
            }
        }
        if !missing.is_empty() {
            let pg_map = self
                .adapter
                .fetch_nodes_batch(&self.snapshot.snapshot_id, &missing)
                .map_err(|e| anyhow::anyhow!("pg fetch_nodes_batch: {e}"))?;
            for (id, rec) in pg_map {
                if !self.overlay.is_pg_node_masked(&rec) {
                    out.insert(id, pg_record_to_stored(rec));
                }
            }
        }
        Ok(out)
    }

    pub(crate) fn fetch_nodes_by_kind_prefix(
        &self,
        sql_kind: &str,
        prefix: &str,
    ) -> anyhow::Result<Vec<StoredNode>> {
        let pg_rows = self
            .adapter
            .fetch_nodes_by_kind_prefix(&self.snapshot.snapshot_id, sql_kind, prefix)
            .map_err(|e| anyhow::anyhow!("pg fetch_nodes_by_kind_prefix: {e}"))?;
        let mut out: Vec<StoredNode> = pg_rows
            .into_iter()
            .filter(|rec| !self.overlay.is_pg_node_masked(rec))
            .map(pg_record_to_stored)
            .collect();
        for node in self.overlay.nodes.values() {
            if node.kind == sql_kind && node.id.starts_with(prefix) {
                out.push(node.clone());
            }
        }
        Ok(out)
    }

    pub(crate) fn synthesize_module_node(&self, id: &str) -> anyhow::Result<Option<StoredNode>> {
        let Some((lo, hi)) = method_id_range(id) else { return Ok(None) };
        let mut candidate: Option<(Option<String>, Option<String>, Option<String>)> = None;

        // Check local overlay methods first.
        let mut local_matches: Vec<&StoredNode> = self
            .overlay
            .nodes
            .values()
            .filter(|n| {
                n.kind == "method" && n.id.as_str() >= lo.as_str() && n.id.as_str() < hi.as_str()
            })
            .collect();
        local_matches.sort_by(|a, b| a.id.cmp(&b.id));
        if let Some(first) = local_matches.first() {
            candidate = Some((
                first.file.as_ref().map(|f| f.root_id.clone()),
                first.file.as_ref().map(|f| f.path.clone()),
                first.module.clone(),
            ));
        }

        if candidate.is_none() {
            if let Some((rid, path, module_display)) = self
                .adapter
                .synthesize_module_first_member(&self.snapshot.snapshot_id, &lo, &hi)
                .map_err(|e| anyhow::anyhow!("pg synthesize_module_node: {e}"))?
            {
                let masked = match (&rid, &path) {
                    (Some(r), Some(p)) => {
                        self.overlay.masked_files.contains(&(r.clone(), p.clone()))
                    }
                    _ => false,
                };
                if !masked {
                    candidate = Some((rid, path, module_display));
                }
            }
        }

        let Some((file_root_id, file_path, module_display)) = candidate else {
            return Ok(None);
        };
        let file = match (file_root_id, file_path) {
            (Some(root_id), Some(path)) => Some(FileKey::new(root_id, path)),
            _ => None,
        };
        let name = module_display.clone().unwrap_or_else(|| id.to_string());
        Ok(Some(StoredNode {
            id: id.to_string(),
            kind: "module".to_string(),
            name: name.clone(),
            qualified: name,
            module: module_display,
            file,
            name_offset: None,
            sig_end: None,
            src_start: None,
            src_end: None,
            dispatch: None,
            is_export: None,
            addressable: true,
        }))
    }

    pub(crate) fn module_members(&self, module_id: &str) -> anyhow::Result<Vec<ide::ModuleMethod>> {
        let Some((lo, hi)) = method_id_range(module_id) else { return Ok(Vec::new()) };
        let pg_members = self
            .adapter
            .module_members(&self.snapshot.snapshot_id, &lo, &hi)
            .map_err(|e| anyhow::anyhow!("pg module_members: {e}"))?;
        let mut by_id: HashMap<String, ide::ModuleMethod> = HashMap::new();
        for (id, name, is_export) in pg_members {
            if !self.overlay.masked_node_ids.contains(&id) && !self.overlay.nodes.contains_key(&id)
            {
                by_id.insert(id.clone(), ide::ModuleMethod { id, name, is_export });
            }
        }
        for n in self.overlay.nodes.values() {
            if n.kind == "method" && n.id.as_str() >= lo.as_str() && n.id.as_str() < hi.as_str() {
                by_id.insert(
                    n.id.clone(),
                    ide::ModuleMethod {
                        id: n.id.clone(),
                        name: n.name.clone(),
                        is_export: n.is_export,
                    },
                );
            }
        }
        let mut list: Vec<ide::ModuleMethod> = by_id.into_values().collect();
        list.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        Ok(list)
    }

    pub(crate) fn directed_edges_batch(
        &self,
        frontier: &[String],
        dir: Direction,
        provenance_filter: &[String],
        kind_filter: &[String],
    ) -> anyhow::Result<Vec<StoredEdge>> {
        if frontier.is_empty() {
            return Ok(Vec::new());
        }
        let include_out = matches!(dir, Direction::Out | Direction::Both);
        let include_in = matches!(dir, Direction::In | Direction::Both);

        let mut pg_out_frontier = Vec::new();
        let mut out_edges: Vec<StoredEdge> = Vec::new();

        if include_out {
            for id in frontier {
                if let Some(local) = self.overlay.edges_by_from.get(id) {
                    out_edges.extend(local.iter().cloned());
                } else if !self.overlay.masked_node_ids.contains(id) {
                    pg_out_frontier.push(id.clone());
                }
            }
        }

        // Non-`"call"` kinds map 1:1 to stored `graph_edges.kind`, so push down to PG.
        let pg_kinds: &[String] =
            if kind_filter.iter().any(|k| k == "call") { &[] } else { kind_filter };
        let snap = &self.snapshot.snapshot_id;

        if include_out && !pg_out_frontier.is_empty() {
            let pg_edges = self
                .adapter
                .directed_edges_batch(snap, &pg_out_frontier, true, false, pg_kinds)
                .map_err(|e| anyhow::anyhow!("pg directed_edges_batch(out): {e}"))?;
            out_edges.extend(pg_edges.into_iter().map(pg_edge_to_stored));
        }

        if include_in {
            let pg_edges = self
                .adapter
                .directed_edges_batch(snap, frontier, false, true, pg_kinds)
                .map_err(|e| anyhow::anyhow!("pg directed_edges_batch(in): {e}"))?;
            for e in pg_edges {
                if !self.overlay.masked_node_ids.contains(&e.from_id)
                    && !self.overlay.edges_by_from.contains_key(&e.from_id)
                {
                    out_edges.push(pg_edge_to_stored(e));
                }
            }
            for id in frontier {
                if let Some(local) = self.overlay.edges_by_to.get(id) {
                    out_edges.extend(local.iter().cloned());
                }
            }
        }

        if !provenance_filter.is_empty() || !kind_filter.is_empty() {
            out_edges.retain(|edge| {
                let prov_ok = provenance_filter.is_empty()
                    || provenance_filter.iter().any(|p| *p == provenance(&edge.provenance));
                let kind_ok = kind_filter.is_empty()
                    || kind_filter.iter().any(|k| *k == edge_kind(&edge.kind));
                prov_ok && kind_ok
            });
        }

        Ok(out_edges)
    }

    pub(crate) fn in_degree_batch(&self, ids: &[String]) -> anyhow::Result<HashMap<String, usize>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let pg_deg = self
            .adapter
            .in_degree_batch(&self.snapshot.snapshot_id, ids)
            .map_err(|e| anyhow::anyhow!("pg in_degree_batch: {e}"))?;
        let mut out = HashMap::with_capacity(ids.len());
        for id in ids {
            let base = if self.overlay.masked_node_ids.contains(id)
                && !self.overlay.nodes.contains_key(id)
            {
                0i64
            } else {
                pg_deg.get(id).copied().unwrap_or(0) as i64
            };
            let delta = self.overlay.in_degree_delta.get(id).copied().unwrap_or(0);
            out.insert(id.clone(), (base + delta).max(0) as usize);
        }
        Ok(out)
    }

    pub(crate) fn overview_raw(
        &self,
        top_n: usize,
    ) -> anyhow::Result<(bsl_search::GraphOverviewCounts, Vec<StoredNode>)> {
        let fetch_cap = top_n.saturating_add(self.overlay.in_degree_delta.len().min(200));
        let mut counts = self
            .adapter
            .overview_counts(&self.snapshot.snapshot_id, fetch_cap)
            .map_err(|e| anyhow::anyhow!("pg overview_counts: {e}"))?;

        // Apply overlay node/edge deltas.
        let apply_delta =
            |base: usize, delta: i64| -> usize { (base as i64 + delta).max(0) as usize };
        let mut total_node_delta: i64 = 0;
        for (kind, delta) in &self.overlay.node_count_delta_by_kind {
            total_node_delta += *delta;
            match kind.as_str() {
                "method" => counts.methods = apply_delta(counts.methods, *delta),
                "mdo" => counts.mdos = apply_delta(counts.mdos, *delta),
                "attribute" => counts.attributes = apply_delta(counts.attributes, *delta),
                "tabular_section" => {
                    counts.tabular_sections = apply_delta(counts.tabular_sections, *delta)
                }
                "form" => counts.forms = apply_delta(counts.forms, *delta),
                "form_item" => counts.form_items = apply_delta(counts.form_items, *delta),
                "form_attribute" => {
                    counts.form_attributes = apply_delta(counts.form_attributes, *delta)
                }
                _ => {}
            }
        }
        counts.nodes = apply_delta(counts.nodes, total_node_delta);
        counts.modules = apply_delta(counts.modules, self.overlay.module_count_delta);
        counts.edges = apply_delta(counts.edges, self.overlay.edge_count_delta);
        counts.client_to_server_edges =
            apply_delta(counts.client_to_server_edges, self.overlay.crosses_delta);
        for (prov, delta) in &self.overlay.provenance_delta {
            let cur = counts.edge_provenance.get(prov).copied().unwrap_or(0);
            let next = apply_delta(cur, *delta);
            if next == 0 {
                counts.edge_provenance.remove(prov);
            } else {
                counts.edge_provenance.insert(prov.clone(), next);
            }
        }

        // Re-rank top_n centrality incorporating overlay deltas.
        let mut deg_map: HashMap<String, usize> =
            counts.top_in_degree_ids.iter().cloned().collect();
        if !self.overlay.in_degree_delta.is_empty() {
            let delta_ids: Vec<String> = self.overlay.in_degree_delta.keys().cloned().collect();
            let refreshed = self.in_degree_batch(&delta_ids)?;
            for (id, deg) in refreshed {
                if deg > 0 {
                    deg_map.insert(id, deg);
                } else {
                    deg_map.remove(&id);
                }
            }
        }
        for masked_id in &self.overlay.masked_node_ids {
            if !self.overlay.nodes.contains_key(masked_id) {
                deg_map.remove(masked_id);
            }
        }
        let mut ranked: Vec<(String, usize)> = deg_map.into_iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        ranked.truncate(top_n);
        counts.top_in_degree_ids = ranked;

        let top_ids: Vec<String> =
            counts.top_in_degree_ids.iter().map(|(id, _)| id.clone()).collect();
        let node_map = self.fetch_nodes_batch(&top_ids)?;
        let mut top_nodes = Vec::with_capacity(top_ids.len());
        for id in &top_ids {
            if let Some(n) = node_map.get(id) {
                top_nodes.push(n.clone());
            }
        }
        Ok((counts, top_nodes))
    }

    pub(crate) fn resolve(&self, query: &str, limit: usize) -> anyhow::Result<ide::ResolveResult> {
        if query.is_empty() {
            return Ok(ide::ResolveResult::new(query, Vec::new(), 0));
        }
        let pg_candidates = self
            .adapter
            .resolve_candidates(&self.snapshot.snapshot_id, query, None)
            .map_err(|e| anyhow::anyhow!("pg resolve_candidates: {e}"))?;

        let mut ranker = ide::ResolveRanker::new(query, limit);
        let mut matched_stored: rustc_hash::FxHashSet<String> = rustc_hash::FxHashSet::default();
        let mut matched_synth_modules: rustc_hash::FxHashSet<String> =
            rustc_hash::FxHashSet::default();
        let mut module_buf = String::new();

        let mut consider = |id: &str, kind_raw: &str| {
            if let Some((rank, match_kind)) = ranker.match_id(id) {
                if !matched_stored.contains(id) {
                    let owned = id.to_owned();
                    matched_stored.insert(owned.clone());
                    ranker.push_matched(owned, node_kind(kind_raw), rank, match_kind);
                }
            }
            if kind_raw == "method"
                && ide::write_module_id_of_method(id, &mut module_buf)
                && !matched_stored.contains(module_buf.as_str())
                && !matched_synth_modules.contains(module_buf.as_str())
                && ranker.match_id(&module_buf).is_some()
            {
                matched_synth_modules.insert(module_buf.clone());
            }
        };

        for (id, kind_raw) in &pg_candidates {
            if self.overlay.masked_node_ids.contains(id) || self.overlay.nodes.contains_key(id) {
                continue;
            }
            consider(id, kind_raw);
        }
        for node in self.overlay.nodes.values() {
            consider(&node.id, &node.kind);
        }
        for module in matched_synth_modules {
            if !matched_stored.contains(&module) {
                if let Some((rank, match_kind)) = ranker.match_id(&module) {
                    ranker.push_matched(module, node_kind("module"), rank, match_kind);
                }
            }
        }
        let (candidates, total) = ranker.finish();
        Ok(ide::ResolveResult::new(query, candidates, total))
    }

    pub(crate) fn referencing_files_keys(
        &self,
        mdo_id: &str,
        attr_lo: &str,
        attr_hi: &str,
    ) -> anyhow::Result<Vec<(String, String)>> {
        let mut files: HashSet<(String, String)> = self
            .adapter
            .referencing_files(&self.snapshot.snapshot_id, mdo_id, attr_lo, attr_hi)
            .map_err(|e| anyhow::anyhow!("pg referencing_files: {e}"))?
            .into_iter()
            .filter(|k| !self.overlay.masked_files.contains(k))
            .collect();

        // Add any overlay edges targeting `mdo_id` or `[attr_lo, attr_hi)`.
        for (to_id, edges) in &self.overlay.edges_by_to {
            let matches =
                to_id == mdo_id || (to_id.as_str() >= attr_lo && to_id.as_str() < attr_hi);
            if !matches {
                continue;
            }
            for e in edges {
                if let Some(from_node) = self.overlay.nodes.get(&e.from) {
                    if is_body_node_kind(&from_node.kind) {
                        if let Some(ref fk) = from_node.file {
                            files.insert((fk.root_id.clone(), fk.path.clone()));
                        }
                    }
                }
            }
        }

        let mut sorted: Vec<(String, String)> = files.into_iter().collect();
        sorted.sort();
        Ok(sorted)
    }

    pub(crate) fn edge_provenance_map(
        counts: &bsl_search::GraphOverviewCounts,
    ) -> BTreeMap<&'static str, usize> {
        let mut out = BTreeMap::new();
        for (prov, cnt) in &counts.edge_provenance {
            *out.entry(provenance(prov)).or_default() += *cnt;
        }
        out
    }
}

fn pg_record_to_stored(r: GraphNodeRecord) -> StoredNode {
    StoredNode {
        id: r.id,
        kind: r.kind,
        name: r.name,
        qualified: r.qualified,
        module: r.module,
        file: match (r.file_root_id, r.file_path) {
            (Some(root_id), Some(path)) => Some(FileKey::new(root_id, path)),
            _ => None,
        },
        name_offset: r.name_offset.map(|v| v as u32),
        sig_end: r.sig_end.map(|v| v as u32),
        src_start: r.src_start.map(|v| v as u32),
        src_end: r.src_end.map(|v| v as u32),
        dispatch: r.dispatch,
        is_export: r.is_export,
        addressable: r.addressable,
    }
}

fn pg_edge_to_stored(e: GraphEdgeRecord) -> StoredEdge {
    StoredEdge {
        from: e.from_id,
        to: e.to_id,
        kind: e.kind,
        provenance: e.provenance,
        call_start: e.call_start.map(|v| v as u32),
        call_end: e.call_end.map(|v| v as u32),
        call_absent: e.call_absent,
        crosses: e.crosses,
    }
}

/// Cap on directly modified/added/deleted `.bsl` files handled by the local overlay before
/// falling back to a full local SQLite graph build.
const MAX_OVERLAY_DIRTY_FILES: usize = 250;
/// Cap on total reprojected modules (`changed_files ∪ affected_callers`) handled by the overlay.
const MAX_OVERLAY_REPROJECT_FILES: usize = 500;

/// Outcome of attempting to construct a local overlay on top of a PG graph baseline snapshot.
#[derive(Debug)]
pub(crate) enum PgOverlayOutcome {
    Ready(Box<PgGraphOverlay>),
    Fallback(String),
}

#[derive(serde::Deserialize)]
struct StoredUnreadFileKey {
    root_id: String,
    path: String,
}

fn path_is_bsl(path: &str) -> bool {
    bsl_conventions::str_has_extension(path, bsl_conventions::BSL_EXTENSION)
}

/// Validates snapshot-level invariants before querying PostgreSQL files.
/// Returns `Some(reason)` when the caller must fall back to a local SQLite build.
fn check_snapshot_compatibility(
    snapshot: &GraphSnapshotRecord,
    expected_fp: GraphFp,
) -> Option<String> {
    if snapshot.schema_version != crate::graph_db::SCHEMA_VERSION {
        return Some(format!(
            "schema_version differs from PG baseline (local={} vs pg={})",
            crate::graph_db::SCHEMA_VERSION,
            snapshot.schema_version
        ));
    }
    if snapshot.topology_fp != expected_fp.topology {
        return Some(format!(
            "topology_fp differs from PG baseline (local={} vs pg={})",
            expected_fp.topology, snapshot.topology_fp
        ));
    }
    if snapshot.platform_help_fp != expected_fp.platform_help {
        return Some(format!(
            "platform_help_fp differs from PG baseline (local={} vs pg={})",
            expected_fp.platform_help, snapshot.platform_help_fp
        ));
    }
    None
}

/// Build a local overlay for `workspace_root` on top of the selected PostgreSQL baseline
/// `snapshot`.
///
/// - Clean checkout (`0` changed files, matching `schema_version`, `topology_fp` &
///   `platform_help_fp`): returns `PgOverlayOutcome::Ready(PgGraphOverlay::empty())` with
///   zero Salsa work.
/// - Dirty `.bsl` files only (body edits, signature edits, added/deleted `.bsl` modules):
///   computes `sig_hash` deltas, queries PG `affected_callers` (`graph_edges` +
///   `graph_unresolved_calls`), reprojects `changed_files ∪ affected_callers` via
///   `ide::reproject_changed_modules`, and returns an exact `PgGraphOverlay`.
/// - Structural `.xml` metadata drift, schema/topology/platform-help mismatch, collisions,
///   unread barriers, form-module add/delete, or excessive dirty file counts safely return
///   `PgOverlayOutcome::Fallback(reason)` so the caller falls back to a local SQLite build.
pub(crate) fn build_pg_graph_overlay(
    adapter: &PostgresGraphBaselineAdapter,
    snapshot: &GraphSnapshotRecord,
    project: &crate::graph::ProjectSnapshot,
    universe: &crate::graph::universe::ScannedUniverse,
    expected_fp: GraphFp,
    budget: stdx::batch::BatchBudget,
) -> anyhow::Result<PgOverlayOutcome> {
    if !project.validated {
        return Ok(PgOverlayOutcome::Fallback("workspace roots are not validated".to_owned()));
    }
    let Some(roots) = project.search_roots.as_ref() else {
        return Ok(PgOverlayOutcome::Fallback("missing portable workspace roots".to_owned()));
    };
    if let Some(reason) = check_snapshot_compatibility(snapshot, expected_fp) {
        return Ok(PgOverlayOutcome::Fallback(reason));
    }

    let pg_files_list = adapter
        .list_files(&snapshot.snapshot_id)
        .map_err(|e| anyhow::anyhow!("listing PG baseline files: {e}"))?;
    let pg_files: HashMap<(String, String), GraphFileRecord> =
        pg_files_list.into_iter().map(|f| ((f.root_id.clone(), f.path.clone()), f)).collect();

    let mut local_keys: HashSet<(String, String)> = HashSet::with_capacity(universe.stats.len());
    let mut key_to_canonical: HashMap<(String, String), std::path::PathBuf> =
        HashMap::with_capacity(universe.stats.len());
    let mut added_bsl: Vec<((String, String), std::path::PathBuf)> = Vec::new();
    let mut modified_bsl: Vec<((String, String), std::path::PathBuf, Option<u64>)> = Vec::new();

    for stat in &universe.stats {
        let Some(fk) = stat.key(roots) else {
            return Ok(PgOverlayOutcome::Fallback(format!(
                "file outside registered workspace roots: {}",
                stat.path
            )));
        };
        let pair = (fk.root_id.clone(), fk.path.clone());
        local_keys.insert(pair.clone());
        let is_bsl = path_is_bsl(&pair.1);
        if is_bsl {
            key_to_canonical.insert(pair.clone(), stat.canonical.clone());
        }
        let local_hash = stat.persisted_content_hash();
        match pg_files.get(&pair) {
            None => {
                if !is_bsl {
                    return Ok(PgOverlayOutcome::Fallback(format!(
                        "XML metadata file added: {}",
                        pair.1
                    )));
                }
                if ide::form_key_for_path(&stat.canonical.to_string_lossy().replace('\\', "/"))
                    .is_some()
                {
                    return Ok(PgOverlayOutcome::Fallback(format!(
                        "form module added: {}",
                        pair.1
                    )));
                }
                added_bsl.push((pair, stat.canonical.clone()));
            }
            Some(pg_file) => {
                if pg_file.content_hash != local_hash {
                    if !is_bsl {
                        return Ok(PgOverlayOutcome::Fallback(format!(
                            "XML metadata file modified: {}",
                            pair.1
                        )));
                    }
                    modified_bsl.push((pair, stat.canonical.clone(), pg_file.sig_hash));
                }
            }
        }
    }

    let mut deleted_bsl: Vec<(String, String)> = Vec::new();
    for pair in pg_files.keys() {
        if !local_keys.contains(pair) {
            if !path_is_bsl(&pair.1) {
                return Ok(PgOverlayOutcome::Fallback(format!(
                    "XML metadata file deleted: {}",
                    pair.1
                )));
            }
            if ide::form_key_for_path(&pair.1).is_some() {
                return Ok(PgOverlayOutcome::Fallback(format!("form module deleted: {}", pair.1)));
            }
            deleted_bsl.push(pair.clone());
        }
    }

    // Fast path: clean checkout matches PG baseline bit-for-bit.
    if added_bsl.is_empty() && modified_bsl.is_empty() && deleted_bsl.is_empty() {
        return Ok(PgOverlayOutcome::Ready(Box::new(PgGraphOverlay::empty())));
    }

    let dirty_total = added_bsl.len() + modified_bsl.len() + deleted_bsl.len();
    if dirty_total > MAX_OVERLAY_DIRTY_FILES {
        return Ok(PgOverlayOutcome::Fallback(format!(
            "dirty BSL file count ({dirty_total}) exceeds overlay cap ({MAX_OVERLAY_DIRTY_FILES})"
        )));
    }

    // Check unread paths recorded in baseline snapshot.
    let was_unread: HashSet<(String, String)> =
        serde_json::from_str::<Vec<StoredUnreadFileKey>>(&snapshot.unread_paths_json)
            .unwrap_or_default()
            .into_iter()
            .map(|k| (k.root_id, k.path))
            .collect();

    // Recompute signature profiles for all added & modified `.bsl` files.
    let profile_paths: Vec<std::path::PathBuf> = added_bsl
        .iter()
        .map(|(_, p)| p.clone())
        .chain(modified_bsl.iter().map(|(_, p, _)| p.clone()))
        .collect();
    let profiles = if profile_paths.is_empty() {
        rustc_hash::FxHashMap::default()
    } else {
        crate::graph_db::recompute_module_profiles_aliased(
            project,
            &universe.files,
            &profile_paths,
            &universe.walked_aliases(),
        )?
    };

    let mut sig_changed_pairs: Vec<(String, String)> = Vec::new();
    let mut sig_changed_existing: Vec<((String, String), std::path::PathBuf)> = Vec::new();
    let mut healed_scopes: Vec<String> = Vec::new();

    for (pair, canonical) in &added_bsl {
        let key_str = canonical.to_string_lossy().into_owned();
        if let Some(profile) = profiles.get(&key_str) {
            if profile.has_collision || profile.unread {
                return Ok(PgOverlayOutcome::Fallback(format!(
                    "added module {} has collision or is unread",
                    pair.1
                )));
            }
        }
        sig_changed_pairs.push(pair.clone());
        sig_changed_existing.push((pair.clone(), canonical.clone()));
    }

    for (pair, canonical, pg_sig_hash) in &modified_bsl {
        let key_str = canonical.to_string_lossy().into_owned();
        let Some(profile) = profiles.get(&key_str) else {
            return Ok(PgOverlayOutcome::Fallback(format!(
                "missing recomputed profile for modified module {}",
                pair.1
            )));
        };
        if profile.has_collision || profile.unread {
            return Ok(PgOverlayOutcome::Fallback(format!(
                "modified module {} has collision or became unread",
                pair.1
            )));
        }
        let healed = was_unread.contains(pair);
        if healed || Some(profile.sig_hash) != *pg_sig_hash {
            sig_changed_pairs.push(pair.clone());
            sig_changed_existing.push((pair.clone(), canonical.clone()));
            if healed {
                let norm = canonical.to_string_lossy().replace('\\', "/");
                let Some(scope) = ide::scope_for_path(&norm) else {
                    return Ok(PgOverlayOutcome::Fallback(format!(
                        "healed unread module {} has non-indexable scope",
                        pair.1
                    )));
                };
                healed_scopes.push(scope.clone());
                if let Some(folded) = ide::folded_scope_for_path(&norm) {
                    if folded != scope {
                        healed_scopes.push(folded);
                    }
                }
            }
        }
    }

    for pair in &deleted_bsl {
        sig_changed_pairs.push(pair.clone());
    }

    // Compute affected callers via PG reverse indexes (`graph_edges` + `graph_unresolved_calls`).
    let mut affected_caller_keys: HashSet<(String, String)> = HashSet::new();
    if !sig_changed_pairs.is_empty() {
        let sig_pg_nodes = adapter
            .nodes_for_files(&snapshot.snapshot_id, &sig_changed_pairs)
            .map_err(|e| anyhow::anyhow!("loading PG nodes for sig-changed files: {e}"))?;

        // Build per-file old exported method sets & check old name collisions.
        let mut old_methods_by_file: HashMap<(String, String), Vec<(String, bool)>> =
            HashMap::new();
        let mut changed_node_ids: Vec<String> = Vec::with_capacity(sig_pg_nodes.len());
        for n in &sig_pg_nodes {
            changed_node_ids.push(n.id.clone());
            if n.kind == "method" {
                if let (Some(ref r), Some(ref p)) = (&n.file_root_id, &n.file_path) {
                    old_methods_by_file.entry((r.clone(), p.clone())).or_default().push((
                        stdx::case::fold_lower_per_char(&n.name),
                        n.is_export.unwrap_or(false),
                    ));
                }
            }
        }

        let mut target_scopes: Vec<String> = Vec::new();
        let mut moved_method_lowers: Vec<String> = Vec::new();
        for (pair, canonical) in &sig_changed_existing {
            let mut old_declared = std::collections::BTreeSet::new();
            let mut old_exported = std::collections::BTreeSet::new();
            if let Some(old_list) = old_methods_by_file.get(pair) {
                for (lower, is_exp) in old_list {
                    if !old_declared.insert(lower.clone()) {
                        return Ok(PgOverlayOutcome::Fallback(format!(
                            "old baseline module {} had method name collision",
                            pair.1
                        )));
                    }
                    if *is_exp {
                        old_exported.insert(lower.clone());
                    }
                }
            }
            let key_str = canonical.to_string_lossy().into_owned();
            if let Some(profile) = profiles.get(&key_str) {
                // Both lost exports (unique global idle handler) and gained/lost non-exported
                // declarations (priority shadowing across extension overlay bodies) can flip
                // resolution.
                let gained = profile.exported_lower.iter().any(|m| !old_exported.contains(m));
                let moved: std::collections::BTreeSet<&String> = profile
                    .exported_lower
                    .symmetric_difference(&old_exported)
                    .chain(profile.declared_lower.symmetric_difference(&old_declared))
                    .collect();
                let norm = canonical.to_string_lossy().replace('\\', "/");
                if gained && ide::scope_for_path(&norm).is_none() {
                    return Ok(PgOverlayOutcome::Fallback(format!(
                        "sig-changed module {} added exports on non-indexable scope",
                        pair.1
                    )));
                }
                if !moved.is_empty() {
                    let scope = ide::reference_scope_for_path(&norm);
                    target_scopes.push(scope.clone());
                    if let Some(folded) = ide::folded_scope_for_path(&norm) {
                        if folded != scope {
                            target_scopes.push(folded);
                        }
                    }
                    moved_method_lowers.extend(moved.into_iter().cloned());
                }
            }
        }
        for pair in &deleted_bsl {
            let Some(old_list) = old_methods_by_file.get(pair) else { continue };
            target_scopes.extend(ide::folded_scope_for_path(&pair.1));
            target_scopes.extend(ide::scope_for_path(&pair.1));
            moved_method_lowers.extend(old_list.iter().map(|(name, _)| name.clone()));
        }
        target_scopes.sort();
        target_scopes.dedup();
        moved_method_lowers.sort();
        moved_method_lowers.dedup();
        healed_scopes.sort();
        healed_scopes.dedup();

        let callers = adapter
            .affected_callers(
                &snapshot.snapshot_id,
                &changed_node_ids,
                &target_scopes,
                &moved_method_lowers,
            )
            .map_err(|e| anyhow::anyhow!("querying PG affected callers: {e}"))?;
        let bsl_ext = bsl_conventions::BSL_EXTENSION;
        for c in callers {
            if !bsl_conventions::has_extension(std::path::Path::new(&c.1), bsl_ext) {
                return Ok(PgOverlayOutcome::Fallback(format!(
                    "sig-changed module affects non-BSL metadata caller {}",
                    c.1
                )));
            }
            if key_to_canonical.contains_key(&c) {
                affected_caller_keys.insert(c);
            }
        }
        if !healed_scopes.is_empty() {
            let healed_callers = adapter
                .unresolved_callers_for_scopes(&snapshot.snapshot_id, &healed_scopes)
                .map_err(|e| anyhow::anyhow!("querying PG healed unresolved callers: {e}"))?;
            for c in healed_callers {
                if !bsl_conventions::has_extension(std::path::Path::new(&c.1), bsl_ext) {
                    return Ok(PgOverlayOutcome::Fallback(format!(
                        "healed module affects non-BSL metadata caller {}",
                        c.1
                    )));
                }
                if key_to_canonical.contains_key(&c) {
                    affected_caller_keys.insert(c);
                }
            }
        }
    }

    // Build `reproject_keys` (existing local files) and `masked_files` (`reproject_keys ∪ deleted_bsl`).
    let mut reproject_keys: HashSet<(String, String)> = HashSet::new();
    for (pair, _) in &added_bsl {
        reproject_keys.insert(pair.clone());
    }
    for (pair, _, _) in &modified_bsl {
        reproject_keys.insert(pair.clone());
    }
    for pair in affected_caller_keys {
        reproject_keys.insert(pair);
    }

    if reproject_keys.len() > MAX_OVERLAY_REPROJECT_FILES {
        return Ok(PgOverlayOutcome::Fallback(format!(
            "reprojection set ({}) exceeds overlay cap ({MAX_OVERLAY_REPROJECT_FILES})",
            reproject_keys.len()
        )));
    }

    let mut masked_files: HashSet<(String, String)> = reproject_keys.clone();
    for pair in &deleted_bsl {
        masked_files.insert(pair.clone());
    }
    let masked_files_vec: Vec<(String, String)> = masked_files.iter().cloned().collect();

    // Fetch masked PG baseline body-derived (`method`/`module`) nodes and their outgoing edges
    // in two batched queries. Metadata (`mdo`/`form`) nodes stay unmasked, matching SQLite's
    // `WHERE n.kind IN ('method', 'module')` filter during incremental body reprojection, because
    // `reproject_changed_modules` does not re-emit subsystem/metadata structure nodes.
    let masked_pg_nodes: Vec<GraphNodeRecord> = adapter
        .nodes_for_files(&snapshot.snapshot_id, &masked_files_vec)
        .map_err(|e| anyhow::anyhow!("loading masked PG baseline nodes: {e}"))?
        .into_iter()
        .filter(|n| is_body_node_kind(&n.kind))
        .collect();
    let masked_node_ids: Vec<String> = masked_pg_nodes.iter().map(|n| n.id.clone()).collect();
    let masked_pg_edges = adapter
        .outgoing_edges_for_nodes(&snapshot.snapshot_id, &masked_node_ids)
        .map_err(|e| anyhow::anyhow!("loading masked PG baseline outgoing edges: {e}"))?;

    // Reproject `reproject_keys` locally using Salsa (identical to `compute_body_patch_with_metadata`).
    let mut new_nodes: Vec<StoredNode> = Vec::new();
    let mut new_edges: Vec<StoredEdge> = Vec::new();
    let mut new_dynamic_calls: Vec<GraphDynamicCallRecord> = Vec::new();
    let mut new_dynamic_queries: Vec<GraphDynamicQueryRecord> = Vec::new();

    if !reproject_keys.is_empty() {
        let reproject_paths: HashSet<&Path> = reproject_keys
            .iter()
            .filter_map(|k| key_to_canonical.get(k).map(|p| p.as_path()))
            .collect();
        let files = &universe.files;
        let all_modules: Vec<ide::ModuleId> =
            files.iter().map(|(f, _)| ide::ModuleId::new(*f)).collect();
        let changed_modules: Vec<ide::ModuleId> = files
            .iter()
            .filter(|(_, p)| reproject_paths.contains(p.as_path()))
            .map(|(f, _)| ide::ModuleId::new(*f))
            .collect();
        let paths: rustc_hash::FxHashMap<vfs::FileId, String> = files
            .iter()
            .map(|(f, p)| {
                let walked = universe.walked_path_for(p).unwrap_or(p);
                (*f, walked.to_string_lossy().replace('\\', "/"))
            })
            .collect();
        let file_paths: rustc_hash::FxHashMap<vfs::FileId, std::path::PathBuf> =
            files.iter().map(|(f, p)| (*f, p.clone())).collect();
        let batches = crate::graph_db::plan_batches(universe, &all_modules, &file_paths, budget);
        let mdo_files = crate::graph::mdo_files::mdo_files(
            &project.configs,
            &bsl_conventions::PathSetTree::from_files(
                universe.stats.iter().map(|stat| std::path::PathBuf::from(&stat.path)),
            ),
        );
        let source_snapshot =
            crate::graph::input::GraphBatchSnapshot::capture_from_universe(universe);
        let config_cache = Arc::new(ide::GraphConfigCache::default());
        let mut unread_count: usize = 0;
        let mut open_batch = |batch: &[ide::ModuleId]| -> ide::RootDatabaseImpl {
            let batch_files: Vec<(vfs::FileId, std::path::PathBuf)> =
                batch.iter().map(|m| (m.file_id, file_paths[&m.file_id].clone())).collect();
            let loaded = crate::graph::input::db_for_files_in_snapshot(
                &source_snapshot,
                &batch_files,
                &project.configs,
                Some(&config_cache),
            );
            unread_count += loaded.unread.len();
            loaded.db
        };

        let rows = ide::reproject_changed_modules(
            &all_modules,
            &changed_modules,
            &paths,
            Some(&project.workspace_root),
            &mdo_files,
            &batches,
            &mut open_batch,
            None,
        )
        .map_err(|e| anyhow::anyhow!("reprojecting local graph overlay: {e}"))?;

        if source_snapshot.has_drifted() || unread_count > 0 {
            return Ok(PgOverlayOutcome::Fallback(
                "workspace drifted or had unread files during overlay reprojection".to_owned(),
            ));
        }

        // Separate body-owned nodes (`method`/`module` with a file) vs aux/metadata nodes
        // (`mdo`, `attribute`, `platform`, etc.), which stay unmasked in PG baseline, and
        // verify aux-object casing invariants against PG baseline before building the overlay.
        let existing_aux = match completeness::existing_aux_and_check_casing(
            adapter,
            snapshot,
            &rows,
            &masked_pg_edges,
            is_body_node_kind,
        )? {
            Ok(existing) => existing,
            Err(reason) => return Ok(PgOverlayOutcome::Fallback(reason)),
        };

        let mut seen_new_ids: HashSet<String> = HashSet::with_capacity(rows.nodes.len());
        for row in rows.nodes {
            if (row.file.is_none() || !is_body_node_kind(row.kind))
                && existing_aux.contains(&row.id)
            {
                // Aux/metadata node already exists unmasked in PG baseline; do not duplicate or alter count.
                continue;
            }
            if !seen_new_ids.insert(row.id.clone()) {
                continue;
            }
            let file_key = match row.file.as_deref() {
                Some(file_str) => match roots.key_of_path(Path::new(file_str)) {
                    Some(fk) => Some(fk),
                    None => {
                        return Ok(PgOverlayOutcome::Fallback(format!(
                            "reprojected node file outside workspace roots: {file_str}"
                        )));
                    }
                },
                None => None,
            };
            let dispatch =
                if row.dispatch.is_empty() { None } else { Some(row.dispatch.join(",")) };
            new_nodes.push(StoredNode {
                id: row.id,
                kind: row.kind.to_owned(),
                name: row.name,
                qualified: row.qualified,
                module: row.module,
                file: file_key,
                name_offset: row.name_offset,
                sig_end: row.sig_end,
                src_start: row.src_start,
                src_end: row.src_end,
                dispatch,
                is_export: row.is_export,
                addressable: row.addressable,
            });
        }

        new_edges.reserve(rows.edges.len());
        for edge in rows.edges {
            new_edges.push(StoredEdge {
                from: edge.from_id,
                to: edge.to_id,
                kind: edge.kind.to_owned(),
                provenance: edge.provenance.to_owned(),
                call_start: edge.call_start,
                call_end: edge.call_end,
                call_absent: edge.call_site_absent.map(str::to_owned),
                crosses: edge.crosses,
            });
        }
        match completeness::collect_overlay_completeness(
            roots,
            &rows.dynamic_calls,
            &rows.dynamic_queries,
        ) {
            Ok((calls, queries)) => {
                new_dynamic_calls = calls;
                new_dynamic_queries = queries;
            }
            Err(reason) => return Ok(PgOverlayOutcome::Fallback(reason)),
        }
    }

    let mut overlay = PgGraphOverlay::from_reprojected(
        masked_files,
        &masked_pg_nodes,
        &masked_pg_edges,
        new_nodes,
        new_edges,
    );
    overlay.dynamic_calls = new_dynamic_calls;
    overlay.dynamic_queries = new_dynamic_queries;
    Ok(PgOverlayOutcome::Ready(Box::new(overlay)))
}

pub use completeness::build_sqlite_graph_for_cli;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_graph_topology_fp_matches_mcp_cache_exclusions() {
        let tmp = stdx::test_temp::tempdir().unwrap();
        let root_a = tmp.path().join("publisher-checkout");
        let root_b = tmp.path().join("container-workspace");
        for root in [&root_a, &root_b] {
            std::fs::create_dir_all(root.join("CommonModules/МодульА/Ext")).unwrap();
            std::fs::write(
                root.join("Configuration.xml"),
                r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.18">
  <Configuration uuid="11111111-1111-1111-1111-111111111111">
    <Properties>
      <Name>TestCfg</Name>
      <CompatibilityMode>Version8_3_27</CompatibilityMode>
      <DefaultRunMode>ManagedApplication</DefaultRunMode>
    </Properties>
    <ChildObjects>
      <CommonModule>МодульА</CommonModule>
    </ChildObjects>
  </Configuration>
</MetaDataObject>"#,
            )
            .unwrap();
            std::fs::write(
                root.join("CommonModules/МодульА.xml"),
                r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.18">
  <CommonModule uuid="22222222-2222-2222-2222-222222222222">
    <Properties>
      <Name>МодульА</Name>
      <Server>true</Server>
      <Global>false</Global>
    </Properties>
  </CommonModule>
</MetaDataObject>"#,
            )
            .unwrap();
            std::fs::write(
                root.join("CommonModules/МодульА/Ext/Module.bsl"),
                "Процедура Привет() Экспорт\nКонецПроцедуры\n",
            )
            .unwrap();
        }

        let db_path = tmp.path().join("cli-baseline.db");
        build_sqlite_graph_for_cli(&root_a, &db_path, bsl_platform::ProcessPlatform::instance())
            .unwrap();
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let published_topology_fp: u64 = conn
            .query_row("SELECT value FROM meta WHERE key = 'topology_fp'", [], |r| {
                r.get::<_, String>(0)
            })
            .unwrap()
            .parse()
            .unwrap();

        let mcp_exclusions =
            crate::cache::WorkspaceCacheLayout::for_workspace(&root_b).exclusions(&root_b);
        let mcp_project = crate::graph::ProjectSnapshot::load_excluding(&root_b, &mcp_exclusions);
        assert_eq!(
            published_topology_fp, mcp_project.portable_topology,
            "graph baseline publish topology_fp must match mcp serve WorkspaceCacheLayout::exclusions across checkout paths"
        );
    }

    #[test]
    fn pg_graph_overlay_computes_exact_deltas_and_masks() {
        let masked_files: HashSet<(String, String)> =
            [("".to_owned(), "CommonModules/B/Ext/Module.bsl".to_owned())].into_iter().collect();
        let masked_pg_nodes = vec![GraphNodeRecord {
            id: "method/CommonModule/B/Run".to_owned(),
            kind: "method".to_owned(),
            name: "Run".to_owned(),
            qualified: "B.Run".to_owned(),
            module: Some("CommonModule/B".to_owned()),
            file_root_id: Some("".to_owned()),
            file_path: Some("CommonModules/B/Ext/Module.bsl".to_owned()),
            name_offset: Some(10),
            sig_end: Some(20),
            src_start: Some(0),
            src_end: Some(50),
            dispatch: None,
            is_export: Some(true),
            addressable: true,
        }];
        let masked_pg_edges = vec![GraphEdgeRecord {
            from_id: "method/CommonModule/B/Run".to_owned(),
            to_id: "method/CommonModule/A/OldTarget".to_owned(),
            kind: "call".to_owned(),
            provenance: "static".to_owned(),
            call_start: Some(25),
            call_end: Some(40),
            call_absent: None,
            crosses: false,
        }];
        let new_nodes = vec![
            StoredNode {
                id: "method/CommonModule/B/Run".to_owned(),
                kind: "method".to_owned(),
                name: "Run".to_owned(),
                qualified: "B.Run".to_owned(),
                module: Some("CommonModule/B".to_owned()),
                file: Some(FileKey::new("", "CommonModules/B/Ext/Module.bsl")),
                name_offset: Some(10),
                sig_end: Some(20),
                src_start: Some(0),
                src_end: Some(60),
                dispatch: None,
                is_export: Some(true),
                addressable: true,
            },
            StoredNode {
                id: "method/CommonModule/B/Extra".to_owned(),
                kind: "method".to_owned(),
                name: "Extra".to_owned(),
                qualified: "B.Extra".to_owned(),
                module: Some("CommonModule/B".to_owned()),
                file: Some(FileKey::new("", "CommonModules/B/Ext/Module.bsl")),
                name_offset: Some(70),
                sig_end: Some(80),
                src_start: Some(65),
                src_end: Some(95),
                dispatch: None,
                is_export: Some(false),
                addressable: true,
            },
        ];
        let new_edges = vec![
            StoredEdge {
                from: "method/CommonModule/B/Run".to_owned(),
                to: "method/CommonModule/A/NewTarget".to_owned(),
                kind: "call".to_owned(),
                provenance: "static".to_owned(),
                call_start: Some(25),
                call_end: Some(45),
                call_absent: None,
                crosses: true,
            },
            StoredEdge {
                from: "method/CommonModule/B/Run".to_owned(),
                to: "method/CommonModule/B/Extra".to_owned(),
                kind: "call".to_owned(),
                provenance: "static".to_owned(),
                call_start: Some(48),
                call_end: Some(55),
                call_absent: None,
                crosses: false,
            },
        ];

        let overlay = PgGraphOverlay::from_reprojected(
            masked_files,
            &masked_pg_nodes,
            &masked_pg_edges,
            new_nodes,
            new_edges,
        );

        assert!(!overlay.is_empty());
        assert!(overlay.is_pg_node_masked(&masked_pg_nodes[0]));
        assert_eq!(overlay.node_count_delta_by_kind.get("method"), Some(&1));
        assert_eq!(overlay.edge_count_delta, 1);
        assert_eq!(overlay.crosses_delta, 1);
        assert_eq!(overlay.provenance_delta.get("static"), Some(&1));
        assert_eq!(overlay.in_degree_delta.get("method/CommonModule/A/OldTarget"), Some(&-1));
        assert_eq!(overlay.in_degree_delta.get("method/CommonModule/A/NewTarget"), Some(&1));
        assert_eq!(overlay.in_degree_delta.get("method/CommonModule/B/Extra"), Some(&1));
    }

    #[test]
    fn pg_snapshot_compatibility_rejects_mismatched_schema_version() {
        let fp = GraphFp { files: 1, topology: 42, platform_help: 99 };
        let mut snapshot = GraphSnapshotRecord {
            snapshot_id: "graph:test:v1".to_owned(),
            schema_version: crate::graph_db::SCHEMA_VERSION,
            branch: None,
            commit_sha: None,
            parent_snapshot_id: None,
            fingerprint: fp.files,
            topology_fp: fp.topology,
            platform_help_fp: fp.platform_help,
            file_count: 1,
            node_count: 1,
            edge_count: 0,
            casing_variants: Vec::new(),
            unread_paths_json: "[]".to_owned(),
            created_at: String::new(),
        };
        assert!(check_snapshot_compatibility(&snapshot, fp).is_none());

        snapshot.schema_version = crate::graph_db::SCHEMA_VERSION - 1;
        let reason = check_snapshot_compatibility(&snapshot, fp)
            .expect("older PG schema_version must fall back");
        assert!(reason.contains("schema_version"), "unexpected reason: {reason}");

        snapshot.schema_version = crate::graph_db::SCHEMA_VERSION + 1;
        let reason = check_snapshot_compatibility(&snapshot, fp)
            .expect("newer PG schema_version must fall back");
        assert!(reason.contains("schema_version"), "unexpected reason: {reason}");
    }

    fn write_test_module(root: &Path, name: &str, body: &str) {
        let dir = root.join("CommonModules").join(name).join("Ext");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Module.bsl"), body).unwrap();
    }

    fn write_test_config_xml(root: &Path, modules: &[&str]) {
        let mut child_objects = String::new();
        for m in modules {
            child_objects.push_str(&format!("<CommonModule>{m}</CommonModule>\n"));
        }
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <MetaDataObject xmlns=\"http://v8.1c.ru/8.3/MDClasses\">\n\
               <Configuration uuid=\"00000000-0000-0000-0000-000000000001\">\n\
                 <Properties><Name>TestCfg</Name></Properties>\n\
                 <ChildObjects>\n{child_objects}</ChildObjects>\n\
               </Configuration>\n\
             </MetaDataObject>\n"
        );
        std::fs::write(root.join("Configuration.xml"), xml).unwrap();
        for m in modules {
            let xml_path = root.join("CommonModules").join(format!("{m}.xml"));
            std::fs::create_dir_all(xml_path.parent().unwrap()).unwrap();
            let mod_xml = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
                 <MetaDataObject xmlns=\"http://v8.1c.ru/8.3/MDClasses\">\n\
                   <CommonModule uuid=\"00000000-0000-0000-0000-000000000002\">\n\
                     <Properties>\n\
                       <Name>{m}</Name>\n\
                       <Server>true</Server>\n\
                       <ServerCall>true</ServerCall>\n\
                     </Properties>\n\
                   </CommonModule>\n\
                 </MetaDataObject>\n"
            );
            std::fs::write(xml_path, mod_xml).unwrap();
        }
    }

    fn assert_graph_parity(
        pg_db: &crate::graph_query::GraphDb,
        sqlite_db: &crate::graph_query::GraphDb,
        roots: &bsl_search::WorkspaceRoots,
        probe_nodes: &[&str],
        resolve_queries: &[&str],
    ) {
        let pg_ov = pg_db.overview(10, Some(roots)).unwrap();
        let sq_ov = sqlite_db.overview(10, Some(roots)).unwrap();
        assert_eq!(pg_ov.nodes, sq_ov.nodes, "overview.nodes mismatch");
        assert_eq!(pg_ov.methods, sq_ov.methods, "overview.methods mismatch");
        assert_eq!(pg_ov.modules, sq_ov.modules, "overview.modules mismatch");
        assert_eq!(pg_ov.edges, sq_ov.edges, "overview.edges mismatch");
        assert_eq!(
            pg_ov.client_to_server_edges, sq_ov.client_to_server_edges,
            "overview.client_to_server_edges mismatch"
        );
        assert_eq!(
            pg_ov.edge_provenance, sq_ov.edge_provenance,
            "overview.edge_provenance mismatch"
        );

        for id in probe_nodes {
            let pg_node = pg_db.node(id, ide::GraphDetail::Signatures, Some(roots)).unwrap().ok();
            let sq_node =
                sqlite_db.node(id, ide::GraphDetail::Signatures, Some(roots)).unwrap().ok();
            assert_eq!(pg_node.is_some(), sq_node.is_some(), "node existence mismatch for {id}");
            if let (Some(a), Some(b)) = (pg_node, sq_node) {
                assert_eq!(
                    serde_json::to_value(&a.node).unwrap(),
                    serde_json::to_value(&b.node).unwrap(),
                    "node JSON mismatch for {id}"
                );
            }

            for dir in [Direction::Out, Direction::In] {
                let params = ide::NeighborsParams {
                    id,
                    dir,
                    depth: 1,
                    max_nodes: 100,
                    detail: ide::GraphDetail::Signatures,
                    provenance_filter: Vec::new(),
                    edge_kind_filter: Vec::new(),
                    call_sites: false,
                    max_call_sites: 0,
                };
                let pg_res = pg_db.neighbors_with_completeness(&params, Some(roots)).unwrap().ok();
                let sq_res =
                    sqlite_db.neighbors_with_completeness(&params, Some(roots)).unwrap().ok();
                assert_eq!(
                    pg_res.is_some(),
                    sq_res.is_some(),
                    "neighbors existence mismatch for {id}"
                );
                if let (Some((pg_r, pg_h)), Some((sq_r, sq_h))) = (pg_res, sq_res) {
                    assert_eq!(
                        pg_r.incomplete, sq_r.incomplete,
                        "neighbors.incomplete({id}, {dir:?}) mismatch"
                    );
                    assert_eq!(pg_h, sq_h, "neighbors.completeness_hints({id}, {dir:?}) mismatch");
                    let mut pg_nodes: Vec<String> = pg_r.nodes.into_iter().map(|n| n.id).collect();
                    let mut sq_nodes: Vec<String> = sq_r.nodes.into_iter().map(|n| n.id).collect();
                    pg_nodes.sort();
                    sq_nodes.sort();
                    assert_eq!(pg_nodes, sq_nodes, "neighbors.nodes({id}, {dir:?}) mismatch");

                    let mut pg_edges: Vec<(Option<String>, Option<String>, String)> =
                        pg_r.edges.into_iter().map(|e| (e.from, e.to, e.kind.to_owned())).collect();
                    let mut sq_edges: Vec<(Option<String>, Option<String>, String)> =
                        sq_r.edges.into_iter().map(|e| (e.from, e.to, e.kind.to_owned())).collect();
                    pg_edges.sort();
                    sq_edges.sort();
                    assert_eq!(pg_edges, sq_edges, "neighbors.edges({id}, {dir:?}) mismatch");
                }
            }
        }

        for q in resolve_queries {
            let mut pg_res: Vec<String> =
                pg_db.resolve(q, 20).unwrap().candidates.into_iter().map(|c| c.id).collect();
            let mut sq_res: Vec<String> =
                sqlite_db.resolve(q, 20).unwrap().candidates.into_iter().map(|c| c.id).collect();
            pg_res.sort();
            sq_res.sort();
            assert_eq!(pg_res, sq_res, "resolve({q:?}) mismatch");
        }
    }

    #[test]
    #[ignore = "requires an isolated live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn postgres_graph_baseline_and_overlay_match_cold_sqlite_across_mutations() {
        let pg_url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to an isolated live Postgres");
        let schema = format!(
            "test_graph_bl_{}_{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()
                % 100_000
        );

        struct SchemaGuard {
            url: String,
            schema: String,
        }
        impl Drop for SchemaGuard {
            fn drop(&mut self) {
                if let Ok(mut client) = postgres::Client::connect(&self.url, postgres::NoTls) {
                    let _ = client.batch_execute(&format!(
                        "DROP SCHEMA IF EXISTS \"{}\" CASCADE;",
                        self.schema
                    ));
                }
            }
        }
        let _guard = SchemaGuard { url: pg_url.clone(), schema: schema.clone() };

        let adapter = PostgresGraphBaselineAdapter::new(&pg_url, &schema, Some(2)).unwrap();
        // Verify idempotent migrations.
        adapter.migrate().unwrap();
        adapter.migrate().unwrap();
        adapter.verify_ready().unwrap();

        let tmp = stdx::test_temp::tempdir().unwrap();
        let root = tmp.path();
        write_test_config_xml(root, &["МодульА", "МодульБ", "МодульВ"]);
        write_test_module(
            root,
            "МодульА",
            "Процедура Метод1() Экспорт\nКонецПроцедуры\n\nПроцедура Метод2() Экспорт\nКонецПроцедуры\n",
        );
        write_test_module(
            root,
            "МодульБ",
            "Процедура Запуск(Х, Источник) Экспорт\n    МодульА.Метод1();\n    МодульА.НовыйМетод();\n    Х.Метод1();\n    Т = \"ВЫБРАТЬ * \" + Источник;\nКонецПроцедуры\n",
        );
        write_test_module(
            root,
            "МодульВ",
            "Процедура Служебная() Экспорт\n    МодульА.Метод1();\nКонецПроцедуры\n",
        );

        let sqlite_base = tmp.path().join(".baseline.db");
        let built_modules = build_sqlite_graph_for_cli(
            root,
            &sqlite_base,
            bsl_platform::ProcessPlatform::instance(),
        )
        .unwrap();
        assert_eq!(built_modules, 3);

        let report = publish_sqlite_graph_to_postgres(
            &sqlite_base,
            &adapter,
            "graph:develop:v1",
            Some("develop"),
            Some("111111111111"),
            None,
            false,
        )
        .unwrap();
        assert!(report.nodes > 0 && report.edges > 0 && report.files >= 3);

        let snapshot = adapter
            .resolve_snapshot(Some("develop"), Some("111111111111"), None)
            .unwrap()
            .expect("published snapshot must resolve");

        // Helper to compute overlay + fresh cold SQLite for current disk state.
        let build_both = |tag: &str| {
            let exclusions =
                crate::cache::WorkspaceCacheLayout::for_workspace(root).exclusions(root);
            let project = crate::graph::ProjectSnapshot::load_excluding(root, &exclusions);
            let universe = crate::graph::universe::ScannedUniverse::scan_project(&project);
            let fp = crate::graph::scan::fingerprint_of_project(
                &universe.stats,
                &project,
                bsl_platform::PlatformDataInner::instance().snapshot_fingerprint(),
            )
            .unwrap();
            let outcome = build_pg_graph_overlay(
                &adapter,
                &snapshot,
                &project,
                &universe,
                fp,
                crate::graph::build::GRAPH_BUILD_BATCH,
            )
            .unwrap();
            let cold_path = tmp.path().join(format!(".cold-{tag}.db"));
            build_sqlite_graph_for_cli(root, &cold_path, bsl_platform::ProcessPlatform::instance())
                .unwrap();
            let cold_db = crate::graph_query::GraphDb::open(&cold_path).unwrap();
            (outcome, cold_db, project.search_roots.unwrap())
        };

        // Scenario A: clean checkout -> empty overlay, 100% parity.
        {
            let (outcome, cold_db, roots) = build_both("clean");
            let PgOverlayOutcome::Ready(overlay) = outcome else {
                panic!("clean checkout must not fallback");
            };
            assert!(overlay.is_empty(), "clean checkout overlay must be empty");
            let pg_db = crate::graph_query::GraphDb::from_postgres_overlay(PgGraphBackend::new(
                adapter.clone(),
                snapshot.clone(),
                *overlay,
            ));
            assert_graph_parity(
                &pg_db,
                &cold_db,
                &roots,
                &[
                    "method/common/МодульА/Метод1",
                    "method/common/МодульА/Метод2",
                    "method/common/МодульБ/Запуск",
                ],
                &["Метод1", "Запуск", "МодульА"],
            );
            let out_params = ide::NeighborsParams {
                id: "method/common/МодульБ/Запуск",
                dir: Direction::Out,
                depth: 1,
                max_nodes: 100,
                detail: ide::GraphDetail::Signatures,
                provenance_filter: Vec::new(),
                edge_kind_filter: Vec::new(),
                call_sites: false,
                max_call_sites: 0,
            };
            let (pg_r, pg_h) = pg_db
                .neighbors_with_completeness(&out_params, Some(&roots))
                .unwrap()
                .expect("МодульБ.Запуск must resolve in PG baseline");
            assert!(
                pg_r.incomplete,
                "dynamic call + dynamic query must mark PG response incomplete"
            );
            assert!(
                pg_h.unresolved_out_calls > 0,
                "expected PG unresolved_out_calls > 0: {pg_h:?}"
            );
            assert!(pg_h.dynamic_out_queries > 0, "expected PG dynamic_out_queries > 0: {pg_h:?}");
        }

        // Scenario B: body-only edit in МодульБ -> only МодульБ masked, 100% parity.
        write_test_module(
            root,
            "МодульБ",
            "Процедура Запуск(Х, Источник) Экспорт\n    МодульА.Метод1();\n    МодульА.Метод2();\n    МодульА.НовыйМетод();\n    Х.Метод2();\nКонецПроцедуры\n",
        );
        {
            let (outcome, cold_db, roots) = build_both("body");
            let PgOverlayOutcome::Ready(overlay) = outcome else {
                panic!("body edit must not fallback");
            };
            assert_eq!(overlay.masked_files.len(), 1, "body edit must mask only edited module");
            let pg_db = crate::graph_query::GraphDb::from_postgres_overlay(PgGraphBackend::new(
                adapter.clone(),
                snapshot.clone(),
                *overlay,
            ));
            assert_graph_parity(
                &pg_db,
                &cold_db,
                &roots,
                &[
                    "method/common/МодульА/Метод1",
                    "method/common/МодульА/Метод2",
                    "method/common/МодульБ/Запуск",
                ],
                &["Метод2", "Запуск"],
            );
        }

        // Scenario C: signature edit in МодульА (add НовыйМетод resolving unresolved call + remove Метод1)
        // -> caller_delta must automatically include МодульБ and МодульВ!
        write_test_module(
            root,
            "МодульА",
            "Процедура Метод2() Экспорт\nКонецПроцедуры\n\nПроцедура НовыйМетод() Экспорт\nКонецПроцедуры\n",
        );
        {
            let (outcome, cold_db, roots) = build_both("sig");
            let PgOverlayOutcome::Ready(overlay) = outcome else {
                panic!("signature edit must not fallback");
            };
            assert_eq!(
                overlay.masked_files.len(),
                3,
                "sig edit on МодульА must reproject МодульА + callers МодульБ & МодульВ"
            );
            let pg_db = crate::graph_query::GraphDb::from_postgres_overlay(PgGraphBackend::new(
                adapter.clone(),
                snapshot.clone(),
                *overlay,
            ));
            assert_graph_parity(
                &pg_db,
                &cold_db,
                &roots,
                &[
                    "method/common/МодульА/Метод1",
                    "method/common/МодульА/Метод2",
                    "method/common/МодульА/НовыйМетод",
                    "method/common/МодульБ/Запуск",
                    "method/common/МодульВ/Служебная",
                ],
                &["НовыйМетод", "Метод1", "Метод2"],
            );
        }

        // Scenario D: delete МодульВ .bsl -> exact parity.
        std::fs::remove_file(root.join("CommonModules/МодульВ/Ext/Module.bsl")).unwrap();
        {
            let (outcome, cold_db, roots) = build_both("delete");
            let PgOverlayOutcome::Ready(overlay) = outcome else {
                panic!("deleting a .bsl module must not fallback");
            };
            let pg_db = crate::graph_query::GraphDb::from_postgres_overlay(PgGraphBackend::new(
                adapter.clone(),
                snapshot.clone(),
                *overlay,
            ));
            assert_graph_parity(
                &pg_db,
                &cold_db,
                &roots,
                &[
                    "method/common/МодульА/НовыйМетод",
                    "method/common/МодульБ/Запуск",
                    "method/common/МодульВ/Служебная",
                ],
                &["Служебная", "НовыйМетод"],
            );
        }

        // Scenario E: structural XML edit -> must cleanly fallback.
        std::fs::write(
            root.join("Configuration.xml"),
            std::fs::read_to_string(root.join("Configuration.xml")).unwrap() + "\n<!-- drift -->\n",
        )
        .unwrap();
        {
            let exclusions =
                crate::cache::WorkspaceCacheLayout::for_workspace(root).exclusions(root);
            let project = crate::graph::ProjectSnapshot::load_excluding(root, &exclusions);
            let universe = crate::graph::universe::ScannedUniverse::scan_project(&project);
            let fp = crate::graph::scan::fingerprint_of_project(
                &universe.stats,
                &project,
                bsl_platform::PlatformDataInner::instance().snapshot_fingerprint(),
            )
            .unwrap();
            let outcome = build_pg_graph_overlay(
                &adapter,
                &snapshot,
                &project,
                &universe,
                fp,
                crate::graph::build::GRAPH_BUILD_BATCH,
            )
            .unwrap();
            assert!(
                matches!(outcome, PgOverlayOutcome::Fallback(_)),
                "XML metadata drift must fallback cleanly"
            );
        }

        // Scenario F: publish 2nd snapshot, inspect heads, prune dry-run + execute.
        let report2 = publish_sqlite_graph_to_postgres(
            &sqlite_base,
            &adapter,
            "graph:develop:v2",
            Some("develop"),
            Some("222222222222"),
            Some("graph:develop:v1"),
            false,
        )
        .unwrap();
        assert_eq!(report2.snapshot_id, "graph:develop:v2");
        assert_eq!(adapter.list_snapshots().unwrap().len(), 2);
        let heads = adapter.list_heads().unwrap();
        assert_eq!(heads.len(), 1);
        assert_eq!(heads[0].snapshot_id, "graph:develop:v2");

        let dry = adapter.prune_snapshots(0, false).unwrap();
        assert!(!dry.executed);
        assert_eq!(dry.pruned_snapshot_ids, vec!["graph:develop:v1".to_owned()]);
        assert_eq!(adapter.list_snapshots().unwrap().len(), 2);

        let pruned = adapter.prune_snapshots(0, true).unwrap();
        assert!(pruned.executed);
        assert_eq!(pruned.pruned_snapshot_ids, vec!["graph:develop:v1".to_owned()]);
        assert_eq!(adapter.list_snapshots().unwrap().len(), 1);
    }

    #[test]
    fn pg_overlay_does_not_mask_metadata_nodes_on_reprojected_bsl_files() {
        let file = ("base".to_owned(), "CommonModules/Сервер/Ext/Module.bsl".to_owned());
        let masked_files: HashSet<(String, String)> = [file.clone()].into_iter().collect();
        let method_node = GraphNodeRecord {
            id: "method/common/Сервер/Шаг".to_owned(),
            kind: "method".to_owned(),
            name: "Шаг".to_owned(),
            qualified: "ОбщийМодуль.Сервер.Шаг".to_owned(),
            module: Some("common/Сервер".to_owned()),
            file_root_id: Some(file.0.clone()),
            file_path: Some(file.1.clone()),
            name_offset: Some(0),
            sig_end: Some(10),
            src_start: Some(0),
            src_end: Some(20),
            dispatch: None,
            is_export: Some(true),
            addressable: true,
        };
        let mdo_node = GraphNodeRecord {
            id: "mdo/CommonModule/Сервер".to_owned(),
            kind: "mdo".to_owned(),
            name: "Сервер".to_owned(),
            qualified: "ОбщийМодуль.Сервер".to_owned(),
            module: Some("common/Сервер".to_owned()),
            file_root_id: Some(file.0),
            file_path: Some(file.1),
            name_offset: None,
            sig_end: None,
            src_start: None,
            src_end: None,
            dispatch: None,
            is_export: None,
            addressable: true,
        };
        let overlay = PgGraphOverlay::from_reprojected(
            masked_files,
            std::slice::from_ref(&method_node),
            &[],
            Vec::new(),
            Vec::new(),
        );
        assert!(overlay.is_pg_node_masked(&method_node), "method node on masked file is masked");
        assert!(
            !overlay.is_pg_node_masked(&mdo_node),
            "mdo node sharing the BSL path must stay unmasked"
        );
    }

    /// The overlay finds an interceptor waiting for the method it names even when that
    /// method is private, in a module other code reaches by name and in one it does not.
    #[test]
    #[ignore = "requires an isolated live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn postgres_overlay_reprojects_the_interceptor_of_a_new_private_method() {
        let pg_url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to an isolated live Postgres");
        let modules =
            ["CommonModules/Ядро/Ext/Module.bsl", "CommonForms/Форма/Ext/Form/Module.bsl"];
        for (case, module) in modules.into_iter().enumerate() {
            let schema = format!("test_graph_around_{}_{case}", std::process::id());
            let adapter = PostgresGraphBaselineAdapter::new(&pg_url, &schema, Some(2)).unwrap();
            adapter.migrate().unwrap();

            let tmp = stdx::test_temp::tempdir().unwrap();
            let root = tmp.path();
            std::fs::write(
                root.join("bsl-analyzer.toml"),
                "[source]\nroot = \"cf\"\nextensions = [{ name = \"Р\", path = \"cfe\", scope = \"InfoBase\" }]\n",
            )
            .unwrap();
            let write = |config: &str, text: &str| {
                let path = root.join(config).join(module);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                write_test_config_xml(&root.join(config), &["Ядро"]);
                std::fs::write(path, text).unwrap();
            };
            write("cf", "Процедура Другая()\nКонецПроцедуры\n");
            write("cfe", "&Вместо(\"М\")\nПроцедура Р_М()\nПродолжитьВызов();\nКонецПроцедуры\n");
            let sqlite_base = root.join(".baseline.db");
            build_sqlite_graph_for_cli(
                root,
                &sqlite_base,
                bsl_platform::ProcessPlatform::instance(),
            )
            .unwrap();
            publish_sqlite_graph_to_postgres(
                &sqlite_base,
                &adapter,
                "graph:develop:v1",
                Some("develop"),
                Some("111111111111"),
                None,
                false,
            )
            .unwrap();
            let snapshot = adapter
                .resolve_snapshot(Some("develop"), Some("111111111111"), None)
                .unwrap()
                .expect("published snapshot must resolve");

            write("cf", "Процедура Другая()\nКонецПроцедуры\nПроцедура М()\nКонецПроцедуры\n");
            let layout = crate::cache::WorkspaceCacheLayout::for_project(
                &crate::project::at(root).unwrap(),
                None,
                root,
                None,
            );
            let exclusions = layout.unwrap().exclusions(root);
            let project = crate::graph::ProjectSnapshot::load_excluding(root, &exclusions);
            let universe = crate::graph::universe::ScannedUniverse::scan_project(&project);
            let fp = crate::graph::scan::fingerprint_of_project(
                &universe.stats,
                &project,
                bsl_platform::PlatformDataInner::instance().snapshot_fingerprint(),
            )
            .unwrap();
            let outcome = build_pg_graph_overlay(
                &adapter,
                &snapshot,
                &project,
                &universe,
                fp,
                crate::graph::build::GRAPH_BUILD_BATCH,
            );
            let mut client = postgres::Client::connect(&pg_url, postgres::NoTls).unwrap();
            client.batch_execute(&format!("DROP SCHEMA \"{schema}\" CASCADE;")).unwrap();
            let overlay = match outcome.unwrap() {
                PgOverlayOutcome::Ready(overlay) => overlay,
                PgOverlayOutcome::Fallback(reason) => panic!("{module}: {reason}"),
            };
            let calls: Vec<_> = overlay
                .edges_by_from
                .values()
                .flatten()
                .filter(|edge| edge.from.ends_with("Р_М") && edge.kind == "call")
                .collect();
            assert_eq!(calls.len(), 1, "{module}: {calls:?}");
            assert!(calls[0].to.ends_with('М') && !calls[0].to.ends_with("Р_М"), "{calls:?}");
            assert_eq!(calls[0].provenance, "resolved");
        }
    }
}
