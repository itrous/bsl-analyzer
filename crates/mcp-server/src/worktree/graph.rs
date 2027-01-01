//! Session graph over methods whose declaration and calls were resolved in the same workspace.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    io,
    sync::Arc,
};

use bsl_search::FileKey;
use hir::ConfigsDatabase;
use ide::GraphDetail;
use rmcp::{model::CallToolResult, ErrorData as McpError};
use serde_json::{json, Value};
use syntax::TextRange;

use super::SessionFiles;
use crate::{
    graph_query::GraphDb,
    tools::{
        graph, location as loc, name_answer::FailingNameSource, redact::redact_secrets,
        response::structured,
    },
    GraphParams,
};

pub(crate) const PARTIAL: &str = "Only verified method declarations and calls resolved between changed session modules are covered.";

#[derive(Debug)]
struct Method {
    key: FileKey,
    name: String,
    symbol_id: String,
    range: TextRange,
    name_range: TextRange,
    signature_end: u32,
    exported: bool,
}

#[derive(Debug)]
struct Call {
    from: String,
    to: String,
    sites: Vec<TextRange>,
}

#[derive(Debug, Default)]
pub(crate) struct SessionGraph {
    methods: BTreeMap<String, Method>,
    by_file: HashMap<FileKey, HashMap<String, Option<String>>>,
    calls: Vec<Call>,
    incoming: HashMap<String, Vec<usize>>,
    outgoing: HashMap<String, Vec<usize>>,
}

impl SessionGraph {
    pub(crate) fn build(
        session_id: u64,
        generation: u64,
        files: &SessionFiles,
        backend: &ide_host_core::WorkspaceBackend,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<Self> {
        Self::from_modules(session_id, generation, &files.roots, &files.modules, backend, cancelled)
    }

    fn from_modules(
        session_id: u64,
        generation: u64,
        roots: &bsl_search::WorkspaceRoots,
        modules: &HashMap<FileKey, Arc<str>>,
        backend: &ide_host_core::WorkspaceBackend,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<Self> {
        let checkpoint = || {
            if cancelled() {
                Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "session graph preparation cancelled",
                ))
            } else {
                Ok(())
            }
        };
        checkpoint()?;
        let analysis = backend.analysis();
        let mut graph = Self::default();
        let mut anchors = HashMap::<hir::MethodId, String>::new();
        let sema = hir::Semantics::new(backend.database());
        let mut changed_modules = Vec::new();
        for (key, text) in modules {
            checkpoint()?;
            let Some(path) = roots.resolve_walked(key) else { continue };
            let Some(file) = backend
                .file_id(&path)
                .or_else(|| roots.resolve(key).and_then(|path| backend.file_id(&path)))
            else {
                continue;
            };
            if analysis.file_text_arc(file).as_ref() != text.as_ref() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "session graph module changed during preparation",
                ));
            }
            let module = sema.module_from_file(file);
            changed_modules.push(module.id());
            for declaration in module.procedures().into_iter().chain(module.functions()) {
                checkpoint()?;
                let (Some(name_range), Some(range), Some(end)) =
                    (declaration.name_range(), declaration.source_range(), declaration.sig_end())
                else {
                    continue;
                };
                let offset = u32::from(name_range.start());
                let name = declaration.name().as_str().to_owned();
                let symbol_id = ide::method_id_for_path_in_extension(
                    &key.path,
                    &name,
                    roots.extension_name_for_key(key),
                )
                .unwrap_or_else(|| format!("method/file/{}::{}", key.path, name));
                // Namesakes can occupy the same module-relative path in two extensions.
                // Neither a durable base id nor an id returned by another session is an address here.
                let id = format!(
                    "worktree/{session_id}/{generation}/{}/{offset}/{}",
                    file.index(),
                    name
                );
                let method = Method {
                    key: key.clone(),
                    name: name.clone(),
                    symbol_id,
                    range,
                    name_range,
                    signature_end: end.into(),
                    exported: declaration.is_export(),
                };
                anchors.insert(declaration.id(), id.clone());
                graph
                    .by_file
                    .entry(key.clone())
                    .or_default()
                    .entry(stdx::case::fold_lower_per_char(&name))
                    .and_modify(|slot| *slot = None)
                    .or_insert(Some(id.clone()));
                graph.methods.insert(id, method);
            }
        }
        // A module summary resolves all calls against the session database at once.
        // String dispatch and hidden methods cannot establish a direct executable call.
        for module in changed_modules {
            checkpoint()?;
            let summary = backend.database().resolved_module_summary(module);
            let mut pairs = BTreeMap::<(&str, &str), Vec<TextRange>>::new();
            for edge in &summary.edges {
                checkpoint()?;
                if !matches!(
                    edge.kind,
                    hir::call_graph::EdgeKind::DirectLocal
                        | hir::call_graph::EdgeKind::DirectQualifiedModule
                ) || edge.provenance != hir::EdgeProvenance::Resolved
                {
                    continue;
                }
                let Some(pair) = hir::MethodCallPair::from_resolved_edge(module, edge) else {
                    continue;
                };
                let (Some(from), Some(to)) = (anchors.get(&pair.caller), anchors.get(&pair.target))
                else {
                    continue;
                };
                pairs.entry((from, to)).or_default().push(edge.range);
            }
            graph.calls.extend(pairs.into_iter().map(|((from, to), sites)| Call {
                from: from.to_owned(),
                to: to.to_owned(),
                sites,
            }));
        }
        graph.calls.sort_by(|a, b| (&a.from, &a.to).cmp(&(&b.from, &b.to)));
        for (i, call) in graph.calls.iter().enumerate() {
            graph.incoming.entry(call.to.clone()).or_default().push(i);
            graph.outgoing.entry(call.from.clone()).or_default().push(i);
        }
        Ok(graph)
    }

    pub(crate) fn method_id(&self, key: &FileKey, name: &str) -> Option<&str> {
        self.by_file.get(key)?.get(&stdx::case::fold_lower_per_char(name))?.as_deref()
    }

    pub(crate) fn usages(&self, id: &str, top: usize) -> Option<Value> {
        self.methods.get(id)?;
        let mut modules = BTreeMap::<&FileKey, usize>::new();
        let calls = self.incoming.get(id).map(Vec::as_slice).unwrap_or_default();
        for index in calls {
            let from = &self.methods[&self.calls[*index].from];
            *modules.entry(&from.key).or_default() += 1;
        }
        let mut ranked = modules.into_iter().collect::<Vec<_>>();
        ranked.sort_by(|(left, a), (right, b)| b.cmp(a).then_with(|| left.cmp(right)));
        let top_modules=ranked.into_iter().take(top).map(|(key,count)|json!({
            "module":key.path,"location":loc::Location::from_key(&key.root_id,&key.path).to_value(),
            "count":count,"origin":"session",
        })).collect::<Vec<_>>();
        Some(
            json!({"graph_id":id,"count":calls.len(),"top_modules":top_modules,"origin":"session","coverage":coverage()}),
        )
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        self.methods
            .iter()
            .map(|(id, m)| {
                std::mem::size_of::<Method>()
                    + id.capacity()
                    + m.key.root_id.capacity()
                    + m.key.path.capacity()
                    + m.symbol_id.capacity()
                    + m.name.capacity()
                    + 96
            })
            .sum::<usize>()
            + self
                .by_file
                .iter()
                .map(|(key, names)| {
                    key.root_id.capacity()
                        + key.path.capacity()
                        + names
                            .iter()
                            .map(|(name, id)| {
                                name.capacity() + id.as_ref().map_or(0, String::capacity) + 96
                            })
                            .sum::<usize>()
                })
                .sum::<usize>()
            + self
                .incoming
                .iter()
                .chain(&self.outgoing)
                .map(|(id, edges)| {
                    id.capacity() + edges.capacity() * std::mem::size_of::<usize>() + 96
                })
                .sum::<usize>()
            + self
                .calls
                .iter()
                .map(|c| {
                    std::mem::size_of::<Call>()
                        + c.from.capacity()
                        + c.to.capacity()
                        + c.sites.capacity() * std::mem::size_of::<TextRange>()
                })
                .sum::<usize>()
    }

    fn local_node(
        &self,
        id: &str,
        files: &SessionFiles,
        detail: GraphDetail,
        budget: &mut Budget,
    ) -> Option<Value> {
        let method = self.methods.get(id)?;
        let text = files.modules.get(&method.key)?;
        Some(render_method(
            id,
            &method.name,
            &method.key,
            text,
            method.range,
            method.name_range,
            method.signature_end,
            method.exported,
            detail,
            budget,
            "session",
        ))
    }

    fn node(
        &self,
        id: &str,
        files: &SessionFiles,
        db: Option<&GraphDb>,
        detail: GraphDetail,
        budget: &mut Budget,
    ) -> anyhow::Result<Option<Value>> {
        if let Some(local) = self.local_node(id, files, detail, budget) {
            return Ok(Some(local));
        }
        let Some(db) = db else { return Ok(None) };
        let Some((row, hash)) = db.worktree_method(id)? else { return Ok(None) };
        let Some(key) = row.file.as_ref() else { return Ok(None) };
        let (mapped, text) = match files.read_shared(key, &hash) {
            Ok(Some(source)) => source,
            Ok(None) => return Ok(None),
            Err(error)
                if matches!(error.kind(), io::ErrorKind::Interrupted | io::ErrorKind::NotFound) =>
            {
                return Ok(None)
            }
            Err(error) => return Err(error.into()),
        };
        let (Some(start), Some(end), Some(name)) = (row.src_start, row.src_end, row.name_offset)
        else {
            return Ok(None);
        };
        let Some(name_end) = name.checked_add(row.name.len() as u32) else { return Ok(None) };
        if start > name
            || name_end > end
            || text.get(name as usize..name_end as usize) != Some(row.name.as_str())
            || text.get(start as usize..end as usize).is_none()
        {
            return Ok(None);
        }
        Ok(Some(render_method(
            id,
            &row.name,
            &mapped,
            &text,
            TextRange::new(start.into(), end.into()),
            TextRange::new(name.into(), name_end.into()),
            row.sig_end.unwrap_or(name_end),
            row.is_export.unwrap_or(false),
            detail,
            budget,
            "shared",
        )))
    }

    fn resolve(
        &self,
        files: &SessionFiles,
        db: Option<&GraphDb>,
        query: &str,
        limit: usize,
    ) -> anyhow::Result<ide::ProviderHits> {
        let mut ranker = ide::ResolveRanker::new(query, limit);
        for (id, m) in &self.methods {
            if let Some((rank, tier)) =
                ranker.match_id(&m.symbol_id).or_else(|| ranker.match_id(id))
            {
                ranker.push_matched(id.clone(), "method", rank, tier);
            }
        }
        if let Some(db) = db {
            // Adjacent declarations generally share a module. Reuse its content check
            // without retaining a fingerprint table proportional to the workspace.
            let mut last_file = None::<(FileKey, Vec<u8>, bool)>;
            db.visit_worktree_methods(query, |id, key, hash| {
                if let Some((rank, tier)) = ranker.match_id(id) {
                    let valid = match &last_file {
                        Some((prior, digest, valid)) if prior == &key && digest == hash => *valid,
                        _ => {
                            let valid = files.shared_match(&key, hash).is_some();
                            last_file = Some((key, hash.to_vec(), valid));
                            valid
                        }
                    };
                    if valid {
                        ranker.push_matched(id.to_owned(), "method", rank, tier);
                    }
                }
            })?;
        }
        let (best, total) = ranker.finish();
        let mut candidates = Vec::new();
        for candidate in best {
            let id = candidate.id;
            let (name, key) = if let Some(method) = self.methods.get(&id) {
                (method.name.clone(), method.key.clone())
            } else if let Some((row, hash)) =
                db.map(|db| db.worktree_method(&id)).transpose()?.flatten()
            {
                let Some(key) = row.file.as_ref().and_then(|key| files.shared_match(key, &hash))
                else {
                    continue;
                };
                (row.name, key)
            } else {
                continue;
            };
            let Some(path) = files.roots.resolve_walked(&key) else {
                continue;
            };
            let tier = ide::NameMatchTier::from_code(candidate.match_kind)
                .unwrap_or(ide::NameMatchTier::Substring);
            candidates.push(
                ide::NameCandidate::new(
                    name,
                    ide::NameCategory::ModuleMethod,
                    tier,
                    ide::ProviderId::Graph,
                )
                .with_graph_id(id)
                .with_source_path(path.to_string_lossy()),
            );
        }
        Ok(ide::ProviderHits::new(candidates, total))
    }
}

struct Budget {
    remaining: usize,
    cut: bool,
}
impl Budget {
    fn new(tokens: usize) -> Self {
        Self { remaining: tokens.saturating_mul(4), cut: false }
    }
    fn text(&mut self, source: &str) -> (Option<String>, bool) {
        let mut text = Some(redact_secrets(source));
        let truncated = graph::clamp_to_budget(&mut text, &mut self.remaining);
        self.cut |= truncated;
        (text, truncated)
    }
}

fn place(
    key: &FileKey,
    text: &str,
    index: &line_index::LineIndex,
    span: TextRange,
    enclosing: TextRange,
) -> Value {
    loc::Location::from_key(&key.root_id, &key.path)
        .with_range(index.utf16_line_col_range(text, span).map(Into::into))
        .with_enclosing_range(index.utf16_line_col_range(text, enclosing).map(Into::into))
        .to_value()
}

#[allow(
    clippy::too_many_arguments,
    reason = "both stored and session declarations provide the same fields, with different backing storage"
)]
fn render_method(
    id: &str,
    name: &str,
    key: &FileKey,
    text: &str,
    range: TextRange,
    selection: TextRange,
    signature_end: u32,
    exported: bool,
    detail: GraphDetail,
    budget: &mut Budget,
    origin: &str,
) -> Value {
    let index = line_index::LineIndex::new(text);
    let mut node = json!({"id":id,"kind":"method","name":name,"is_export":exported,
        "location":place(key,text,&index,selection,range),"origin":origin});
    if let Some(source) = text.get(std::ops::Range::<usize>::from(range)) {
        if detail != GraphDetail::Names {
            if let Some(signature) =
                crate::graph_query::signature_in(text, selection.start().into(), signature_end)
            {
                node["signature"] = json!(redact_secrets(&signature));
            }
        }
        if detail == GraphDetail::Bodies {
            let (snippet, cut) = budget.text(&source.replace("\r\n", "\n"));
            if cut {
                node["truncated"] = json!(true);
            }
            if let Some(snippet) = snippet {
                node["source"] = json!(snippet);
            }
        }
    }
    node
}

impl SessionGraph {
    fn neighbors(
        &self,
        files: &SessionFiles,
        db: Option<&GraphDb>,
        p: &GraphParams,
        budget: &mut Budget,
    ) -> Result<Value, McpError> {
        let id =
            p.id.as_deref().ok_or_else(|| McpError::invalid_params("'id' is required", None))?;
        let detail = graph::detail_from(p.detail.as_deref())
            .map_err(|e| McpError::invalid_params(e, None))?;
        let direction = match p.action.as_str() {
            "callers" => ide::Direction::In,
            "callees" => ide::Direction::Out,
            _ => graph::direction_from(p.dir.as_deref())
                .map_err(|e| McpError::invalid_params(e, None))?,
        };
        graph::validate_edge_kinds(&p.edge_kinds).map_err(|e| McpError::invalid_params(e, None))?;
        let cap = graph::call_site_cap(p.max_call_sites)
            .map_err(|e| McpError::invalid_params(e, None))?;
        let Some(root) = self.node(id, files, db, detail, budget).map_err(failure)? else {
            return Ok(json!({"error":"not_found","id":id}));
        };
        let mut reached = BTreeSet::from([id]);
        let mut queue = VecDeque::from([(id, 0)]);
        let mut selected = BTreeSet::new();
        let depth = p.depth.unwrap_or(1).max(1);
        let mut incoming = BTreeSet::new();
        let mut outgoing = BTreeSet::new();
        let filter = p.edge_kinds.is_empty() || p.edge_kinds.iter().any(|k| k == "call");
        let provenance = p.provenance.is_empty() || p.provenance.iter().any(|k| k == "resolved");
        while let Some((current, level)) = queue.pop_front() {
            if level >= depth || !filter || !provenance {
                continue;
            }
            let outward = self
                .outgoing
                .get(current)
                .into_iter()
                .filter(|_| direction != ide::Direction::In)
                .flatten()
                .map(|&i| (i, self.calls[i].to.as_str(), true));
            let inward = self
                .incoming
                .get(current)
                .into_iter()
                .filter(|_| direction != ide::Direction::Out)
                .flatten()
                .map(|&i| (i, self.calls[i].from.as_str(), false));
            for (i, neighbor, is_outward) in outward.chain(inward) {
                if neighbor != id {
                    if is_outward {
                        outgoing.insert(neighbor);
                    } else {
                        incoming.insert(neighbor);
                    }
                }
                selected.insert(i);
                if reached.insert(neighbor) {
                    queue.push_back((neighbor, level + 1));
                }
            }
        }
        reached.remove(id);
        let mut ranked = reached.into_iter().collect::<Vec<_>>();
        ranked
            .sort_by_key(|&id| (std::cmp::Reverse(self.incoming.get(id).map_or(0, Vec::len)), id));
        let total = ranked.len();
        let cap_nodes = p.max_nodes.unwrap_or(50).min(total);
        let dropped = ranked[cap_nodes..].iter().take(10).collect::<Vec<_>>();
        let retained: BTreeSet<_> = ranked[..cap_nodes].iter().copied().chain([id]).collect();
        let nodes = ranked[..cap_nodes]
            .iter()
            .filter_map(|n| self.local_node(n, files, detail, budget))
            .collect::<Vec<_>>();
        let edge_count = selected.len();
        let mut edges = Vec::new();
        for i in selected {
            let call = &self.calls[i];
            if !(retained.contains(call.from.as_str()) && retained.contains(call.to.as_str())) {
                continue;
            }
            let mut edge = json!({"kind":"call","provenance":"resolved","origin":"session"});
            if call.from != id {
                edge["from"] = json!(call.from);
            }
            if call.to != id {
                edge["to"] = json!(call.to);
            }
            if p.call_sites == Some(true) {
                let method = &self.methods[&call.from];
                let text = &files.modules[&method.key];
                let mut sites = Vec::new();
                let index = line_index::LineIndex::new(text);
                for range in call.sites.iter().take(cap) {
                    let location = place(&method.key, text, &index, *range, method.range);
                    let size = location.to_string().len();
                    if size > budget.remaining {
                        budget.cut = true;
                        break;
                    }
                    budget.remaining -= size;
                    sites.push(location);
                }
                edge["call_sites_total"] = json!(call.sites.len());
                if sites.len() < call.sites.len() {
                    edge["call_sites_truncated"] = json!(true);
                }
                edge["call_sites"] = json!(sites);
            }
            edges.push(edge);
        }
        let mut result = json!({"root":root,"total":total,"returned":nodes.len(),
            "dropped_count":total-cap_nodes,"nodes":nodes, "connectors_dropped":edges.len() < edge_count,
            "edges":edges,"incomplete":true});
        if direction != ide::Direction::Out {
            result["in_total"] = json!(incoming.len());
        }
        if direction != ide::Direction::In {
            result["out_total"] = json!(outgoing.len());
        }
        if !dropped.is_empty() {
            result["dropped"] = json!(dropped);
        }
        if edge_count > 0 {
            result["confidence"] = json!("resolved_only");
            result["by_kind"] = json!({"call":edge_count});
            result["by_provenance"] = json!({"resolved":edge_count});
        }
        Ok(result)
    }

    fn may_be_shared_id(&self, id: &str) -> bool {
        !self.methods.contains_key(id) && !id.starts_with("worktree/")
    }

    fn requires_shared_graph(&self, p: &GraphParams) -> bool {
        match p.action.as_str() {
            "node" | "neighbors" | "callers" | "callees" => {
                p.id.as_deref().is_some_and(|id| self.may_be_shared_id(id))
            }
            "source" if p.max_output_tokens != Some(0) => {
                p.ids.iter().any(|id| self.may_be_shared_id(id))
            }
            _ => false,
        }
    }

    pub(crate) fn answer(
        &self,
        files: &SessionFiles,
        db: Option<&GraphDb>,
        p: &GraphParams,
        generation: u64,
        topology: u64,
        owner: Option<crate::graph::Freshness>,
    ) -> Result<CallToolResult, McpError> {
        if db.is_none() && self.requires_shared_graph(p) {
            return Err(McpError::internal_error(
                "the shared graph snapshot is busy; retry shortly",
                Some(json!({"reason": "graph_busy", "retry": true})),
            ));
        }
        let mut budget = Budget::new(p.max_output_tokens.unwrap_or(if p.action == "source" {
            4000
        } else {
            graph::DEFAULT_BODY_BUDGET_TOKENS
        }));
        let mut value = match p.action.as_str() {
            "node" => {
                let id =
                    p.id.as_deref()
                        .ok_or_else(|| McpError::invalid_params("'id' is required", None))?;
                let detail = graph::detail_from(p.detail.as_deref())
                    .map_err(|e| McpError::invalid_params(e, None))?;
                self.node(id, files, db, detail, &mut budget).map_err(failure)?.map_or_else(
                    || json!({"error":"not_found","id":id}),
                    |node| json!({"node":node}),
                )
            }
            "source" => {
                if p.ids.is_empty() {
                    return Err(McpError::invalid_params("'ids' must be non-empty", None));
                }
                let mut items = Vec::new();
                for id in &p.ids {
                    if budget.remaining == 0 {
                        budget.cut = true;
                        items.push(
                            json!({"id":id,"truncated":true,"skipped_budget_exhausted":true}),
                        );
                        continue;
                    }
                    let item = match self
                        .node(id, files, db, GraphDetail::Bodies, &mut budget)
                        .map_err(failure)?
                    {
                        Some(mut node) => {
                            node.as_object_mut().expect("graph node is an object").retain(
                                |field, _| {
                                    matches!(
                                        field.as_str(),
                                        "id" | "source" | "location" | "origin" | "truncated"
                                    )
                                },
                            );
                            node
                        }
                        None => json!({"id":id,"error":{"error":"not_found","id":id}}),
                    };
                    items.push(item);
                }
                json!({"items":items})
            }
            "neighbors" | "callers" | "callees" => self.neighbors(files, db, p, &mut budget)?,
            "overview" => {
                let mut ranked: Vec<_> = self
                    .methods
                    .keys()
                    .map(|id| (self.incoming.get(id).map_or(0, Vec::len), id))
                    .collect();
                ranked.sort_by(|(a, id_a), (b, id_b)| b.cmp(a).then_with(|| id_a.cmp(id_b)));
                let top: Vec<_> = ranked
                    .iter()
                    .take(p.top.unwrap_or(20))
                    .filter_map(|(_, id)| {
                        self.local_node(id, files, GraphDetail::Names, &mut budget)
                    })
                    .collect();
                json!({"methods":self.methods.len(),"nodes":self.methods.len(),"modules":self.by_file.len(),"edges":self.calls.len(),"top_by_centrality":top,"incomplete":true})
            }
            other => {
                return Err(crate::contract::unknown_action(
                    crate::McpProfile::Workspace,
                    "graph",
                    other,
                ))
            }
        };
        if budget.cut {
            value["budget_exhausted"] = json!(true);
        }
        let completeness = loc::Completeness::partial(loc::ReasonCode::ModalityDegraded, PARTIAL)
            .when(
                files.unread_files() > 0,
                loc::ReasonCode::UnreadableFiles,
                "some session modules could not be read",
            )
            .when(
                budget.cut,
                loc::ReasonCode::OutputBudget,
                "worktree output exceeded the requested budget",
            )
            .when(
                value["edges"].as_array().is_some_and(|edges| {
                    edges.iter().any(|edge| {
                        edge["call_sites_total"].as_u64().is_some_and(|total| {
                            total > p.max_call_sites.unwrap_or(graph::DEFAULT_CALL_SITE_CAP) as u64
                        })
                    })
                }) || value["dropped_count"].as_u64().unwrap_or(0) > 0,
                loc::ReasonCode::ResultCap,
                "results exceeded the requested limit",
            );
        let stale = files.unread_files() > 0 || owner.as_ref().is_none_or(|s| s.stale);
        let reload = owner.as_ref().map_or("none", |s| s.reload);
        let freshness = loc::Freshness::new(loc::FreshnessSource::Graph, completeness)
            .with_revision(generation)
            .with_topology(topology)
            .with_stale(stale)
            .with_drift_watch(owner.map_or(loc::DriftWatch::Unobserved, |s| s.drift_watch));
        Ok(structured(json!({"revision":generation,"stale":stale,"reload":reload,
            "freshness":freshness.to_value(),"result":value,"coverage":coverage()})))
    }
}

fn failure(error: anyhow::Error) -> McpError {
    McpError::internal_error(format!("session graph read: {error}"), None)
}

/// Keep status pollable while a publication holds the write gate.
pub(crate) fn loading_status() -> CallToolResult {
    use crate::indexing::{Indexing, Kind, Reason, State, Target};
    let mut result = structured(json!({
        "state":"loading", "drift_watch":"starting", "coverage":coverage(),
    }));
    Indexing::single(Target::new(Kind::Graph, State::Waiting, Some(Reason::PendingWork)))
        .attach(&mut result);
    result
}

/// The private projection can serve its verified methods while the shared graph catches up.
pub(crate) fn status(
    mut report: crate::graph::GraphStatusReport,
    mut target: crate::indexing::Target,
    generation: u64,
    files: usize,
    unread: usize,
) -> (CallToolResult, crate::indexing::Target) {
    use crate::indexing::{Kind, Reason, State, Target};
    if report.superseded != Some(true) {
        let stale = report.stale.unwrap_or(true) || unread > 0;
        report.reload = Some(report.reload.unwrap_or(match target.state {
            State::Running => "running",
            State::Failed => "failed",
            _ => "none",
        }));
        report.state = "ready";
        report.files = Some(files);
        report.unread_files = Some(unread);
        report.revision = Some(generation);
        report.stale = Some(stale);
        report.drift_watch = report.drift_watch.or(Some("unobserved"));
        if stale && target.state == State::Ready {
            target = Target::new(Kind::Graph, State::Waiting, Some(Reason::StaleGeneration));
        }
    }
    (annotate(graph::status(&report)), target)
}

pub(crate) fn coverage() -> Value {
    json!({"kind":"graph","status":"partial","reason":PARTIAL})
}

/// A dictionary provider reads the projection before the dictionary applies its
/// own ranking and merges candidates from the resident and platform providers.
pub(crate) fn dictionary<'a>(
    index: Option<&'a super::SessionIndex>,
    graph: &crate::graph::GraphState,
    snapshot: crate::graph::OptionalGraphSnapshot<'a>,
) -> Box<dyn FailingNameSource + 'a> {
    match index {
        Some(index) => Box::new(SessionNames {
            graph: &index.graph,
            files: &index.files,
            db: snapshot.snapshot().map(|s| &*s.graph),
            failure: std::sync::OnceLock::new(),
        }),
        None => Box::new(graph_name_source(graph, snapshot)),
    }
}

fn graph_name_source<'a>(
    graph: &crate::graph::GraphState,
    snapshot: crate::graph::OptionalGraphSnapshot<'a>,
) -> crate::graph_query::GraphNameSource<'a> {
    if let Some(failure) = graph.non_building_failure() {
        return crate::graph_query::GraphNameSource::failed(failure);
    }
    let status = graph.status();
    match snapshot {
        crate::graph::OptionalGraphSnapshot::Ready(snapshot)
            if matches!(
                status,
                crate::graph::GraphStatus::Ready { .. } | crate::graph::GraphStatus::Loading
            ) =>
        {
            crate::graph_query::GraphNameSource::answering(
                &snapshot.graph,
                snapshot.workspace_roots(),
            )
        }
        crate::graph::OptionalGraphSnapshot::Busy { .. } => {
            let state = match status {
                crate::graph::GraphStatus::Disabled => ide::ProviderState::Unavailable,
                _ => ide::ProviderState::Busy,
            };
            crate::graph_query::GraphNameSource::absent(state)
        }
        crate::graph::OptionalGraphSnapshot::Ready(_)
        | crate::graph::OptionalGraphSnapshot::Absent => {
            let state = match status {
                crate::graph::GraphStatus::Disabled => ide::ProviderState::Unavailable,
                _ => ide::ProviderState::NotReady,
            };
            crate::graph_query::GraphNameSource::absent(state)
        }
    }
}

struct SessionNames<'a> {
    graph: &'a SessionGraph,
    files: &'a SessionFiles,
    db: Option<&'a GraphDb>,
    failure: std::sync::OnceLock<String>,
}

impl FailingNameSource for SessionNames<'_> {
    fn failure(&self) -> Option<&str> {
        self.failure.get().map(String::as_str)
    }
}

impl ide::ExternalNameSource for SessionNames<'_> {
    fn provider(&self) -> ide::ProviderId {
        ide::ProviderId::Graph
    }
    fn state(&self) -> ide::ProviderState {
        ide::ProviderState::Answered
    }
    fn categories(&self) -> &'static [ide::NameCategory] {
        &[ide::NameCategory::ModuleMethod]
    }
    fn supplies_location(&self) -> bool {
        true
    }
    fn candidates(&self, query: &str, limit: usize) -> Result<ide::ProviderHits, String> {
        self.graph.resolve(self.files, self.db, query, limit).map_err(|e| {
            let msg = e.to_string();
            let _ = self.failure.set(msg.clone());
            msg
        })
    }
}

fn location_key(location: &Value) -> Option<FileKey> {
    Some(FileKey::new(location["root_id"].as_str()?, location["path"].as_str()?))
}

impl SessionGraph {
    /// Pure resident answers may carry durable graph ids derived from paths.
    /// Only publish such an id when its actual declaration also identifies it in
    /// this generation; the base graph can name another physical method.
    pub(crate) fn address<'a>(
        &'a self,
        id: &'a str,
        location: Option<&FileKey>,
        files: &SessionFiles,
        db: Option<&GraphDb>,
    ) -> Option<&'a str> {
        if self.methods.get(id).is_some_and(|m| location.is_none_or(|key| key == &m.key)) {
            return Some(id);
        }
        if let Some(key) = location {
            if let Some(id) = self.method_id(key, ide::resolve_name_segment(id)) {
                return Some(id);
            }
        }
        let (row, hash) = db?.worktree_method(id).ok()??;
        let mapped = files.shared_match(row.file.as_ref()?, &hash)?;
        location.is_none_or(|k| k == &mapped).then_some(id)
    }

    /// Project durable method ids on diagnostics findings onto this session's
    /// graph addresses, matching the projection that references and symbol_info use.
    pub(crate) fn project_findings(
        &self,
        findings: &mut [Value],
        files: &SessionFiles,
        db: Option<&GraphDb>,
    ) {
        for finding in findings {
            let Some(object) = finding.as_object_mut() else { continue };
            let Some(raw) = object.get("graph_id").and_then(Value::as_str).map(str::to_owned)
            else {
                continue;
            };
            let key = object.get("location").and_then(|location| {
                Some(FileKey::new(location["root_id"].as_str()?, location["path"].as_str()?))
            });
            match self.address(&raw, key.as_ref(), files, db) {
                Some(id) => {
                    object.insert("graph_id".into(), json!(id));
                }
                None => {
                    object.remove("graph_id");
                }
            }
        }
    }

    pub(crate) fn project_candidates(
        &self,
        candidates: &mut [Value],
        files: &SessionFiles,
        db: Option<&GraphDb>,
    ) {
        for row in candidates {
            let key = location_key(&row["address"]["location"]);
            let raw = row["address"]["graph_id"].as_str();
            let id =
                raw.and_then(|id| self.address(id, key.as_ref(), files, db)).map(str::to_owned);
            let session = id.as_ref().is_some_and(|id| self.methods.contains_key(id))
                || key.as_ref().is_some_and(|key| {
                    files.modules.contains_key(key) || files.metadata.contains(key)
                });
            row["origin"] = json!(if session { "session" } else { "shared" });
            if let Some(id) = id {
                row["id"] = json!(id);
                row["address"]["graph_id"] = json!(id);
                if key.is_none() {
                    let mapped = self.methods.get(&id).map(|m| m.key.clone()).or_else(|| {
                        let (row, hash) = db?.worktree_method(&id).ok()??;
                        files.shared_match(row.file.as_ref()?, &hash)
                    });
                    if let Some(key) = mapped {
                        row["address"]["location"] =
                            loc::Location::from_key(&key.root_id, &key.path).to_value();
                    }
                }
            } else {
                if let Some(object) = row.as_object_mut() {
                    object.remove("id");
                }
                if let Some(address) = row["address"].as_object_mut() {
                    address.remove("graph_id");
                }
            }
        }
    }
}

pub(crate) fn annotate(result: CallToolResult) -> CallToolResult {
    let Some(mut body) = result.structured_content else { return result };
    body["coverage"] = coverage();
    structured(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base_db::{SourceDatabase, SourceRoot, SourceRootId};
    use vfs::{file_set::FileSet, VfsPath};

    #[test]
    fn worktree_graph_status_preserves_shared_reload_and_watch() {
        use crate::indexing::{Kind, State, Target};
        let report = crate::graph::GraphStatusReport {
            state: "ready",
            files: Some(5),
            unread_files: Some(0),
            revision: Some(17),
            stale: Some(true),
            reload: Some("running"),
            error: None,
            superseded: None,
            drift_watch: Some("polling"),
            poll_cycle_secs: Some(3),
        };
        let (reply, target) =
            status(report, Target::new(Kind::Graph, State::Running, None), 2, 4, 0);
        let body = reply.structured_content.unwrap();
        assert_eq!(body["revision"], 2);
        assert_eq!(body["files"], 4);
        assert_eq!(body["unread_files"], 0);
        assert_eq!(body["stale"], true);
        assert_eq!(body["reload"], "running");
        assert_eq!(body["drift_watch"], "polling");
        assert_eq!(body["poll_cycle_secs"], 3);
        assert_eq!(target.state, State::Running);
    }

    #[test]
    fn worktree_graph_uses_resolved_calls_and_session_scoped_method_ids() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let roots = bsl_search::WorkspaceRoots::build(dir.path(), dir.path(), &[]).0;
        let key = FileKey::configuration("CommonModules/ModuleA/Ext/Module.bsl");
        let text:Arc<str>=Arc::from("Procedure Helper()\nEndProcedure\n\nProcedure Caller() Export\n Helper();\nEndProcedure");
        let abs = dir.path().join(&key.path);
        let mut set = FileSet::new();
        let file = vfs::FileId(0);
        set.insert(file, VfsPath::new(abs));
        let mut db = ide::RootDatabaseImpl::default();
        db.set_source_root(SourceRootId(0), SourceRoot::new_local(set));
        db.set_file_source_root(file, SourceRootId(0));
        db.set_file_text(file, &text);
        let backend = ide_host_core::WorkspaceBackend::from_database(db);
        let modules = HashMap::from([(key.clone(), text)]);
        let graph = SessionGraph::from_modules(7, 1, &roots, &modules, &backend, || false).unwrap();
        let caller = graph.method_id(&key, "Caller").unwrap();
        let helper = graph.method_id(&key, "helper").unwrap();
        assert_eq!(graph.calls.len(), 1);
        assert_eq!((graph.calls[0].from.as_str(), graph.calls[0].to.as_str()), (caller, helper));
        let source = &modules[&key];
        assert_eq!(graph.calls[0].sites.len(), 1);
        assert!(source[graph.calls[0].sites[0]].contains("Helper"));
        assert_eq!(
            SessionGraph::from_modules(7, 1, &roots, &modules, &backend, || true)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
        let next = SessionGraph::from_modules(7, 2, &roots, &modules, &backend, || false).unwrap();
        let peer = SessionGraph::from_modules(8, 1, &roots, &modules, &backend, || false).unwrap();
        assert!(!next.methods.contains_key(helper));
        assert!(!peer.methods.contains_key(helper));
        assert!(graph.estimated_bytes() > 0);
        let mut changed = modules;
        changed.insert(key, Arc::from("Procedure Changed() EndProcedure"));
        assert_eq!(
            SessionGraph::from_modules(7, 3, &roots, &changed, &backend, || false)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
    }
    #[test]
    fn worktree_graph_only_links_visible_exported_cross_module_targets() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let roots = bsl_search::WorkspaceRoots::build(root, root, &[]).0;
        let key_a = FileKey::configuration("CommonModules/ModuleA/Ext/Module.bsl");
        let key_b = FileKey::configuration("CommonModules/ModuleB/Ext/Module.bsl");
        let caller = "Procedure Caller()
 ModuleB.Hit();
 ModuleB.Hidden();
EndProcedure";
        let target = "Procedure Hit() Export
EndProcedure
Procedure Hidden()
EndProcedure";
        let backend = backend(root, &[(&key_a.path, caller), (&key_b.path, target)]);
        std::fs::write(root.join("Configuration.xml"),
            r#"<MetaDataObject><Configuration uuid="00000000-0000-0000-0000-000000000001"><Properties><Name>Sample</Name></Properties><ChildObjects><CommonModule>ModuleA</CommonModule><CommonModule>ModuleB</CommonModule></ChildObjects></Configuration></MetaDataObject>"#).unwrap();
        for (i, module) in ["ModuleA", "ModuleB"].into_iter().enumerate() {
            let xml = format!(
                r#"<MetaDataObject><CommonModule uuid="00000000-0000-0000-0000-00000000000{}"><Properties><Name>{module}</Name><Server>true</Server></Properties></CommonModule></MetaDataObject>"#,
                i + 2
            );
            std::fs::write(root.join("CommonModules").join(format!("{module}.xml")), xml).unwrap();
        }
        let modules =
            HashMap::from([(key_a.clone(), Arc::from(caller)), (key_b.clone(), Arc::from(target))]);
        let graph = SessionGraph::from_modules(7, 1, &roots, &modules, &backend, || false).unwrap();
        assert_eq!(
            graph.calls.len(),
            1,
            "{:?}",
            backend.database().resolved_module_summary(hir::ModuleId::new(vfs::FileId(0))).edges
        );
        assert_eq!(graph.calls[0].from, graph.method_id(&key_a, "Caller").unwrap());
        assert_eq!(graph.calls[0].to, graph.method_id(&key_b, "Hit").unwrap());
    }

    fn backend(root: &std::path::Path, files: &[(&str, &str)]) -> ide_host_core::WorkspaceBackend {
        let mut set = FileSet::new();
        let mut db = ide::RootDatabaseImpl::default();
        for (i, (path, text)) in files.iter().enumerate() {
            let file = vfs::FileId(i as u32);
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            set.insert(file, VfsPath::new(path.canonicalize().unwrap()));
            db.set_file_source_root(file, SourceRootId(0));
            db.set_file_text(file, text);
        }
        db.set_source_root(SourceRootId(0), SourceRoot::new_local(set));
        ide_host_core::WorkspaceBackend::from_database(db)
    }

    #[test]
    fn worktree_graph_masks_old_ids_before_caps_and_returns_session_addresses() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        for folder in ["base", "main-ext", "session-ext"] {
            std::fs::create_dir(root.join(folder)).unwrap();
            std::fs::write(root.join(folder).join("Configuration.xml"), "<Configuration/>")
                .unwrap();
        }
        let base = project_model::Project::with_config(
            root,
            project_model::ProjectConfig {
                configuration_root: Some("base".into()),
                extensions: Some(vec![project_model::ExtensionDecl::Path("main-ext".into())]),
                ..Default::default()
            },
        )
        .unwrap();
        let view = Arc::new(
            base.with_worktree_extensions(&[("main-ext".into(), "session-ext".into())]).unwrap(),
        );
        let shared_roots =
            bsl_search::WorkspaceRoots::build(root, &root.join("base"), &[root.join("main-ext")]).0;
        let view_roots = bsl_search::WorkspaceRoots::build(
            root,
            &root.join("base"),
            &[root.join("session-ext")],
        )
        .0;
        let common = "Procedure SharedHit() Export\nEndProcedure";
        let old = "Procedure HiddenHit() Export\nEndProcedure";
        let changed =
            "Procedure NewHit() Export\n Helper();\nEndProcedure\nProcedure Helper()\n SharedHit();\nEndProcedure\nProcedure SharedHit() Export\n NewHit();\nEndProcedure";
        let basepath = "base/CommonModules/Shared/Ext/Module.bsl";
        let oldpath = "main-ext/CommonModules/Shared/Ext/Module.bsl";
        let viewpath = "session-ext/CommonModules/Shared/Ext/Module.bsl";
        let base_backend = backend(root, &[(basepath, common), (oldpath, old)]);
        let changed_path = root.join(viewpath);
        std::fs::create_dir_all(changed_path.parent().unwrap()).unwrap();
        std::fs::write(&changed_path, changed).unwrap();
        let view_backend = ide_host_core::WorktreeBackend::prepare(
            &base_backend.snapshot(),
            &view,
            ide_host_core::WorkspaceCatalog::new(),
            |_| Ok(()),
            || false,
        )
        .unwrap();
        let mut charge = super::super::pool::Pool::default().reserve(0).unwrap();
        let files = SessionFiles::build(
            view,
            &base_backend.snapshot(),
            &view_backend.snapshot(),
            shared_roots.clone(),
            view_roots.clone(),
            &mut charge,
            &|| false,
        )
        .unwrap();
        let graph = SessionGraph::build(41, 1, &files, &view_backend, || false).unwrap();
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE files (root_id,path,content_hash); CREATE TABLE nodes(id,kind,name,qualified,module,file_root_id,file_path,name_offset,sig_end,src_start,src_end,dispatch,is_export,addressable);").unwrap();
        for (id, name, key, text) in [
            (
                "method/common/Shared/HiddenHit",
                "HiddenHit",
                shared_roots.key_of_path(&root.join(oldpath)).unwrap(),
                old,
            ),
            (
                "method/common/Shared/SharedHit",
                "SharedHit",
                shared_roots.key_of_path(&root.join(basepath)).unwrap(),
                common,
            ),
        ] {
            conn.execute(
                "INSERT INTO files VALUES (?1,?2,?3)",
                rusqlite::params![
                    key.root_id,
                    key.path,
                    blake3::hash(text.as_bytes()).as_bytes().as_slice()
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO nodes (id, kind, name, qualified, module, file_root_id, file_path, name_offset, sig_end, src_start, src_end, dispatch, is_export, addressable) \
                 VALUES (?1,'method',?2,?2,NULL,?3,?4,10,?5,0,?6,NULL,1,1)",
                rusqlite::params![
                    id,
                    name,
                    key.root_id,
                    key.path,
                    text.find('\n').unwrap() as i64,
                    text.len() as i64
                ],
            )
            .unwrap();
        }
        let db = GraphDb::from_connection(conn);
        let all = graph.resolve(&files, Some(&db), "Hit", 10).unwrap();
        assert_eq!(all.total, 3);
        assert_eq!(
            all.candidates.iter().filter(|candidate| candidate.display == "SharedHit").count(),
            2
        );
        let top = graph.resolve(&files, Some(&db), "Hit", 1).unwrap();
        assert_eq!(top.candidates.len(), 1);
        assert!(top.candidates.iter().all(|c| c.display != "HiddenHit"));
        let mut budget = Budget::new(2048);
        assert!(graph
            .node(
                "method/common/Shared/HiddenHit",
                &files,
                Some(&db),
                GraphDetail::Bodies,
                &mut budget
            )
            .unwrap()
            .is_none());
        let shared = graph
            .node(
                "method/common/Shared/SharedHit",
                &files,
                Some(&db),
                GraphDetail::Bodies,
                &mut budget,
            )
            .unwrap()
            .unwrap();
        assert_eq!(shared["origin"], "shared");
        assert_eq!(shared["source"], common);
        let work_key = view_roots.key_of_path(&root.join(viewpath)).unwrap();
        let shared_key = view_roots.key_of_path(&root.join(basepath)).unwrap();
        assert_eq!(work_key.path, shared_key.path);
        assert_ne!(work_key.root_id, shared_key.root_id);
        let prior = "method/common/Shared/SharedHit";
        let local = graph.method_id(&work_key, "SharedHit").unwrap();
        assert_eq!(graph.address(prior, Some(&work_key), &files, Some(&db)), Some(local));
        assert_eq!(graph.address(prior, Some(&shared_key), &files, Some(&db)), Some(prior));
        let mut suggestions = [json!({"id": prior,"address":{"graph_id":prior,
            "location":loc::Location::from_key(&work_key.root_id,&work_key.path).to_value()}})];
        graph.project_candidates(&mut suggestions, &files, Some(&db));
        assert_eq!(suggestions[0]["address"]["graph_id"], local);
        assert_eq!(suggestions[0]["origin"], "session");
        let new_id = graph.method_id(&work_key, "NewHit").unwrap();
        let p: GraphParams =
            serde_json::from_value(json!({"action":"callees","id":new_id,"call_sites":true}))
                .unwrap();
        let response = graph.answer(&files, Some(&db), &p, 1, 0x0a1b_2c3d_4e5f_6071, None).unwrap();
        let body = response.structured_content.unwrap();
        assert_eq!(body["freshness"]["topology_fingerprint"], "0a1b2c3d4e5f6071");
        assert_eq!(body["coverage"]["status"], "partial");
        let p: GraphParams = serde_json::from_value(json!({
            "action": "node", "id": "method/common/Shared/SharedHit"
        }))
        .unwrap();
        let busy = graph.answer(&files, None, &p, 1, 0x0a1b_2c3d_4e5f_6071, None).unwrap_err();
        assert_eq!(busy.data.unwrap()["reason"], "graph_busy");
        assert_eq!(body["result"]["nodes"][0]["name"], "Helper");
        assert_eq!(body["result"]["edges"][0]["call_sites"][0]["root_id"], work_key.root_id);
        assert_eq!(body["result"]["edges"][0]["origin"], "session");
        assert!(body.to_string().contains(new_id));
        let p: GraphParams = serde_json::from_value(json!({"action":"neighbors","id":new_id,
            "dir":"both","max_nodes":1,"depth":2}))
        .unwrap();
        let reply = graph
            .answer(&files, None, &p, 1, 0x0a1b_2c3d_4e5f_6071, None)
            .unwrap()
            .structured_content
            .unwrap();
        let result = &reply["result"];
        assert_eq!(result["in_total"], 2);
        assert_eq!(result["out_total"], 2);
        assert_eq!(result["total"], 2);
        assert_eq!(result["returned"], 1);
        assert_eq!(result["dropped_count"], 1);
        assert_eq!(result["by_kind"]["call"], 3);
        assert_eq!(result["connectors_dropped"], true);
        let p: GraphParams = serde_json::from_value(json!({"action":"callees","id":new_id,
            "call_sites":true,"max_output_tokens":0}))
        .unwrap();
        let reply = graph
            .answer(&files, None, &p, 1, 0x0a1b_2c3d_4e5f_6071, None)
            .unwrap()
            .structured_content
            .unwrap();
        let edge = &reply["result"]["edges"][0];
        assert_eq!(edge["call_sites"], json!([]));
        assert_eq!(edge["call_sites_truncated"], true);
        assert_eq!(edge["call_sites_total"], 1);
        let reasons = reply["freshness"]["completeness"]["reasons"].as_array().unwrap();
        assert!(reasons.iter().any(|r| r["code"] == "output_budget"));
        assert!(!reasons.iter().any(|r| r["code"] == "result_cap"));
        let params: GraphParams = serde_json::from_value(json!({"action":"source",
            "ids":[new_id, prior], "max_output_tokens":1}))
        .unwrap();
        let reply =
            graph.answer(&files, Some(&db), &params, 1, 0x0a1b_2c3d_4e5f_6071, None).unwrap();
        let payload = reply.structured_content.as_ref().unwrap();
        assert_eq!(payload["result"]["items"][0]["origin"], "session");
        assert_eq!(payload["result"]["items"][0]["truncated"], true);
        assert_eq!(payload["result"]["items"][1]["skipped_budget_exhausted"], true);
        assert_eq!(payload["result"]["budget_exhausted"], true);
        assert_eq!(payload["coverage"]["status"], "partial");
        assert!(reply
            .content
            .iter()
            .any(|part| matches!(part,rmcp::model::ContentBlock::Text(text)
            if serde_json::from_str::<Value>(&text.text).is_ok_and(|body| &body == payload))));
        std::fs::write(root.join(basepath), "updated without publication").unwrap();
        assert!(graph
            .node(
                "method/common/Shared/SharedHit",
                &files,
                Some(&db),
                GraphDetail::Bodies,
                &mut budget
            )
            .unwrap()
            .is_none());
    }

    #[test]
    fn graph_name_source_separates_retrying_builds_from_non_building_failures() {
        use ide::ExternalNameSource as _;

        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        crate::graph::test_support::sample_workspace(root);

        // Retrying failure stays `not_ready` so callers keep polling.
        let retrying = crate::graph::GraphState::for_workspace(root.to_path_buf());
        retrying.fail_with_retry_held_until(
            std::time::Instant::now() + std::time::Duration::from_secs(60),
        );
        let source = graph_name_source(&retrying, crate::graph::OptionalGraphSnapshot::Absent);
        assert_eq!(source.state(), ide::ProviderState::NotReady);
        assert_eq!(source.failure(), None);

        // Unusable replacement awaiting a scheduled retry stays `not_ready`, while an
        // unusable replacement whose reload stopped without a scheduled build reports `failed`.
        let rebuilding = crate::graph::GraphState::for_workspace(root.to_path_buf());
        rebuilding.ensure_first_build();
        crate::graph::test_support::wait_ready(&rebuilding);
        crate::graph::test_support::mark_graph_unusable(
            &rebuilding,
            "graph unavailable: a replaced graph file could not be installed; it is rebuilt",
        );
        rebuilding.record_forced_quietly(1);
        let source = graph_name_source(&rebuilding, crate::graph::OptionalGraphSnapshot::Absent);
        assert_eq!(source.state(), ide::ProviderState::NotReady);
        assert_eq!(source.failure(), None);

        let stopped_unusable = crate::graph::GraphState::for_workspace(root.to_path_buf());
        stopped_unusable.ensure_first_build();
        crate::graph::test_support::wait_ready(&stopped_unusable);
        crate::graph::test_support::mark_graph_unusable(
            &stopped_unusable,
            "graph unavailable: replacement cannot be reopened",
        );
        let source =
            graph_name_source(&stopped_unusable, crate::graph::OptionalGraphSnapshot::Absent);
        assert_eq!(source.state(), ide::ProviderState::Failed);
        assert_eq!(source.failure(), Some("graph unavailable: replacement cannot be reopened"));

        // Exhausted operation failure (`Ripeness::Exhausted`) keeps its reason across `Absent`,
        // `Busy`, and `Ready`, and yields back to `not_ready` once fresh marks schedule a build.
        let failed = crate::graph::GraphState::for_workspace(root.to_path_buf());
        failed.ensure_first_build();
        crate::graph::test_support::wait_ready(&failed);
        let snapshot = failed.snapshot().expect("ready snapshot");
        crate::graph::test_support::set_graph_failed(&failed, "boom");

        for variant in [
            crate::graph::OptionalGraphSnapshot::Absent,
            crate::graph::OptionalGraphSnapshot::Busy { handles_in_use: true },
            crate::graph::OptionalGraphSnapshot::Ready(&snapshot),
        ] {
            let source = graph_name_source(&failed, variant);
            assert_eq!(source.state(), ide::ProviderState::Failed);
            assert_eq!(source.failure(), Some("boom"));
        }

        failed.marks_placed(5, 8);
        let source = graph_name_source(&failed, crate::graph::OptionalGraphSnapshot::Absent);
        assert_eq!(source.state(), ide::ProviderState::NotReady);
        assert_eq!(source.failure(), None);
    }

    #[test]
    fn session_names_captures_base_graph_sql_failure() {
        use ide::ExternalNameSource as _;

        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        for folder in ["base", "main-ext", "session-ext"] {
            std::fs::create_dir(root.join(folder)).unwrap();
            std::fs::write(root.join(folder).join("Configuration.xml"), "<Configuration/>")
                .unwrap();
        }
        let base = project_model::Project::with_config(
            root,
            project_model::ProjectConfig {
                configuration_root: Some("base".into()),
                extensions: Some(vec![project_model::ExtensionDecl::Path("main-ext".into())]),
                ..Default::default()
            },
        )
        .unwrap();
        let view = Arc::new(
            base.with_worktree_extensions(&[("main-ext".into(), "session-ext".into())]).unwrap(),
        );
        let shared_roots =
            bsl_search::WorkspaceRoots::build(root, &root.join("base"), &[root.join("main-ext")]).0;
        let view_roots = bsl_search::WorkspaceRoots::build(
            root,
            &root.join("base"),
            &[root.join("session-ext")],
        )
        .0;
        let base_backend = backend(root, &[]);
        let view_backend = ide_host_core::WorktreeBackend::prepare(
            &base_backend.snapshot(),
            &view,
            ide_host_core::WorkspaceCatalog::new(),
            |_| Ok(()),
            || false,
        )
        .unwrap();
        let mut charge = super::super::pool::Pool::default().reserve(0).unwrap();
        let files = SessionFiles::build(
            view,
            &base_backend.snapshot(),
            &view_backend.snapshot(),
            shared_roots,
            view_roots,
            &mut charge,
            &|| false,
        )
        .unwrap();
        let graph = SessionGraph::default();
        let broken = GraphDb::from_connection(rusqlite::Connection::open_in_memory().unwrap());
        let source = SessionNames {
            graph: &graph,
            files: &files,
            db: Some(&broken),
            failure: std::sync::OnceLock::new(),
        };
        let err = source.candidates("Hit", 10).unwrap_err();
        assert_eq!(source.failure(), Some(err.as_str()));
        assert!(err.contains("no such table: nodes"), "{err}");
    }
}
