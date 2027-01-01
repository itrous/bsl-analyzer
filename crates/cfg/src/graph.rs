use crate::edge::CfgEdgeType;
use crate::vertex::CfgVertex;
use cfg_types::{IdConversion, LocalRange, StmtId};
use hir_def::execution_env::{CompilationModes, MOBILE_RUNTIMES};
use hir_def::hir::StmtIdx;
use hir_def::preproc_condition::PreprocCondition;
use hir_def::{Body, Stmt};
use petgraph::graph::{DiGraph, NodeIndex};
use petgraph::visit::{DfsPostOrder, EdgeRef, Reversed};
use petgraph::Direction;
use rustc_hash::{FxHashMap, FxHashSet};

/// Identifies one `#Если` / `#ИначеЕсли` directive vertex by its condition and directive ranges.
pub type PreprocDecisionKey = (LocalRange, Option<LocalRange>);

#[derive(Debug, Clone)]
pub struct ControlFlowGraph {
    graph: DiGraph<CfgVertex, CfgEdgeType>,
    statement_origins: FxHashMap<NodeIndex, StmtId>,
    stmt_entries: FxHashMap<StmtId, NodeIndex>,
    stmt_continuations: FxHashMap<StmtId, NodeIndex>,
    try_except_blocks: FxHashMap<StmtId, NodeIndex>,
    start: Option<NodeIndex>,
    exit: NodeIndex,
}

impl PartialEq for ControlFlowGraph {
    fn eq(&self, other: &Self) -> bool {
        if self.start != other.start || self.exit != other.exit {
            return false;
        }

        if self.graph.node_count() != other.graph.node_count()
            || self.graph.edge_count() != other.graph.edge_count()
        {
            return false;
        }

        true
    }
}

impl Eq for ControlFlowGraph {}

impl ControlFlowGraph {
    pub fn new() -> Self {
        let mut graph = DiGraph::new();

        let exit = graph.add_node(CfgVertex::Exit);

        Self {
            graph,
            statement_origins: FxHashMap::default(),
            stmt_entries: FxHashMap::default(),
            stmt_continuations: FxHashMap::default(),
            try_except_blocks: FxHashMap::default(),
            start: None,
            exit,
        }
    }

    pub fn add_vertex(&mut self, vertex: CfgVertex) -> NodeIndex {
        self.graph.add_node(vertex)
    }

    pub fn add_vertex_with_origin(&mut self, vertex: CfgVertex, stmt_id: StmtId) -> NodeIndex {
        let index = self.add_vertex(vertex);
        self.statement_origins.insert(index, stmt_id);
        index
    }

    pub fn source_stmt_id(&self, index: NodeIndex) -> Option<StmtId> {
        self.statement_origins.get(&index).copied()
    }

    pub(crate) fn set_stmt_entry(&mut self, stmt_id: StmtId, node: NodeIndex) {
        self.stmt_entries.insert(stmt_id, node);
    }

    pub(crate) fn set_stmt_continuation(&mut self, stmt_id: StmtId, node: NodeIndex) {
        self.stmt_continuations.insert(stmt_id, node);
    }

    pub(crate) fn set_try_except_block(&mut self, stmt_id: StmtId, node: NodeIndex) {
        self.try_except_blocks.insert(stmt_id, node);
    }

    /// Entry vertex of a compound statement (`If`, `PreprocIf`, loop, or `Try`).
    pub fn stmt_entry(&self, stmt_id: StmtId) -> Option<NodeIndex> {
        self.stmt_entries.get(&stmt_id).copied()
    }

    /// Normal fallthrough merge/exit block of a compound statement (never receives
    /// unhandled `Raise` or `Return` edges).
    pub fn stmt_continuation(&self, stmt_id: StmtId) -> Option<NodeIndex> {
        self.stmt_continuations.get(&stmt_id).copied()
    }

    /// Handler entry block (`Исключение`) of a `Try` statement.
    pub fn try_except_block(&self, stmt_id: StmtId) -> Option<NodeIndex> {
        self.try_except_blocks.get(&stmt_id).copied()
    }

    pub fn add_edge(&mut self, source: NodeIndex, target: NodeIndex, edge_type: CfgEdgeType) {
        self.graph.add_edge(source, target, edge_type);
    }

    pub fn set_start(&mut self, start: NodeIndex) {
        self.start = Some(start);
    }

    /// Where forward analyses begin. A graph built without a body has none.
    pub fn start(&self) -> Option<NodeIndex> {
        self.start
    }

    /// Exists in every graph, so backward analyses always have a seed.
    pub fn exit(&self) -> NodeIndex {
        self.exit
    }

    /// Approximate live heap bytes of this graph for Salsa's `memory_usage`
    /// report. Counts petgraph's node/edge backbone (a `Vec<Node>` and a
    /// `Vec<Edge>`, each element a weight plus four `u32` index links) at element
    /// granularity, plus statement-origin metadata and the only vertex-owned heap: a basic
    /// block's `Vec<StmtId>`.
    /// The other vertices own no extra heap. Spare capacity is not counted,
    /// so the figure tracks live content within a small factor.
    pub fn estimated_heap(&self) -> usize {
        use std::mem::size_of;

        // petgraph `Node<N, u32>` = weight + `[EdgeIndex; 2]` (8 bytes);
        // `Edge<E, u32>` = weight + `[EdgeIndex; 2]` + `[NodeIndex; 2]` (16 bytes).
        let mut bytes = self.graph.node_count() * (size_of::<CfgVertex>() + 8);
        bytes += self.graph.edge_count() * (size_of::<CfgEdgeType>() + 16);
        bytes += self.statement_origins.len() * size_of::<(NodeIndex, StmtId)>();
        bytes += (self.stmt_entries.len()
            + self.stmt_continuations.len()
            + self.try_except_blocks.len())
            * size_of::<(StmtId, NodeIndex)>();

        for vertex in self.graph.node_weights() {
            if let CfgVertex::BasicBlock(block) = vertex {
                bytes += block.len() * size_of::<cfg_types::StmtId>();
            }
        }

        bytes
    }

    /// An `Exception` edge only saying the point may fail: the point also has
    /// its own continuation, so the edge is no decision of the text. The edge
    /// from the entry of `Попытка` and the edge of `ВызватьИсключение` are not
    /// such edges.
    pub fn is_possible_failure(&self, from: NodeIndex, kind: CfgEdgeType) -> bool {
        kind == CfgEdgeType::Exception
            && !matches!(self.vertex(from), Some(CfgVertex::Try))
            && self
                .outgoing_edges(from)
                .any(|(_, kind)| kind.is_executable() && *kind != CfgEdgeType::Exception)
    }

    pub fn vertex(&self, index: NodeIndex) -> Option<&CfgVertex> {
        self.graph.node_weight(index)
    }

    pub fn vertex_exists(&self, index: NodeIndex) -> bool {
        self.graph.node_weight(index).is_some()
    }

    pub(crate) fn vertex_mut(&mut self, index: NodeIndex) -> Option<&mut CfgVertex> {
        self.graph.node_weight_mut(index)
    }

    pub fn outgoing_edges(
        &self,
        vertex: NodeIndex,
    ) -> impl Iterator<Item = (NodeIndex, &CfgEdgeType)> {
        self.graph
            .edges_directed(vertex, Direction::Outgoing)
            .map(|edge| (edge.target(), edge.weight()))
    }

    pub fn incoming_edges(
        &self,
        vertex: NodeIndex,
    ) -> impl Iterator<Item = (NodeIndex, &CfgEdgeType)> {
        self.graph
            .edges_directed(vertex, Direction::Incoming)
            .map(|edge| (edge.source(), edge.weight()))
    }

    pub fn contains_vertex(&self, vertex: NodeIndex) -> bool {
        self.graph.node_weight(vertex).is_some()
    }

    pub fn remove_vertex(&mut self, vertex: NodeIndex) -> Option<CfgVertex> {
        if !self.vertex_exists(vertex) {
            return None;
        }

        let last_vertex = NodeIndex::new(self.graph.node_count() - 1);
        self.statement_origins.remove(&vertex);
        if vertex != last_vertex {
            if let Some(stmt_id) = self.statement_origins.remove(&last_vertex) {
                self.statement_origins.insert(vertex, stmt_id);
            }
        }
        remap_stmt_nodes(&mut self.stmt_entries, vertex, last_vertex);
        remap_stmt_nodes(&mut self.stmt_continuations, vertex, last_vertex);
        remap_stmt_nodes(&mut self.try_except_blocks, vertex, last_vertex);

        self.graph.remove_node(vertex)
    }

    pub fn vertex_count(&self) -> usize {
        self.graph.node_count()
    }

    pub fn edge_count(&self) -> usize {
        self.graph.edge_count()
    }

    pub fn graph(&self) -> &DiGraph<CfgVertex, CfgEdgeType> {
        &self.graph
    }

    pub fn vertices(&self) -> impl Iterator<Item = (NodeIndex, &CfgVertex)> {
        self.graph.node_indices().map(|idx| (idx, self.graph.node_weight(idx).unwrap()))
    }

    pub fn in_degree(&self, vertex: NodeIndex) -> usize {
        self.graph.edges_directed(vertex, Direction::Incoming).count()
    }

    /// The vertices `entry` reaches over the edges `can_traverse` accepts, `entry` itself
    /// included. Reach is the GRAPH's own knowledge, so every analysis that needs it asks
    /// here instead of walking the edges again - one walk cannot forget to exclude the dead
    /// links ([`CfgEdgeType::is_executable`]), nor exclude them where it must not.
    pub fn reachable_vertices(
        &self,
        entry: NodeIndex,
        can_traverse: impl Fn(&CfgEdgeType) -> bool,
    ) -> FxHashSet<NodeIndex> {
        let mut reached = FxHashSet::default();
        let mut stack = vec![entry];
        while let Some(vertex) = stack.pop() {
            if !reached.insert(vertex) {
                continue;
            }
            stack.extend(
                self.outgoing_edges(vertex)
                    .filter(|(_, kind)| can_traverse(kind))
                    .map(|(target, _)| target),
            );
        }
        reached
    }

    /// The vertices that reach `target` along at least one edge accepted by `can_traverse`.
    /// `target` itself is included only when a non-empty cycle over accepted edges returns
    /// to it.
    pub fn reaching_vertices(
        &self,
        target: NodeIndex,
        can_traverse: impl Fn(&CfgEdgeType) -> bool,
    ) -> FxHashSet<NodeIndex> {
        let mut reached = FxHashSet::default();
        let mut stack: Vec<NodeIndex> = self
            .incoming_edges(target)
            .filter(|(_, kind)| can_traverse(kind))
            .map(|(source, _)| source)
            .collect();
        while let Some(vertex) = stack.pop() {
            if !reached.insert(vertex) {
                continue;
            }
            stack.extend(
                self.incoming_edges(vertex)
                    .filter(|(_, kind)| can_traverse(kind))
                    .map(|(source, _)| source),
            );
        }
        reached
    }

    pub fn reverse_postorder(&self) -> Vec<NodeIndex> {
        let Some(start) = self.start else {
            return vec![];
        };

        let mut postorder = Vec::with_capacity(self.vertex_count());
        let mut dfs = DfsPostOrder::new(&self.graph, start);

        while let Some(node) = dfs.next(&self.graph) {
            postorder.push(node);
        }

        postorder.reverse();
        postorder
    }

    pub fn postorder_from_exit(&self) -> Vec<NodeIndex> {
        let exit = self.exit;

        let reversed = Reversed(&self.graph);
        let mut postorder = Vec::with_capacity(self.vertex_count());
        let mut dfs = DfsPostOrder::new(reversed, exit);

        while let Some(node) = dfs.next(reversed) {
            postorder.push(node);
        }

        postorder
    }

    /// Computes the distinct preprocessor truth-vector classes for `body` under
    /// the owning body's desktop and mobile [`CompilationModes`]. Returns an empty
    /// vector when this CFG has no `PreprocCondition` vertices so callers run a single pass.
    pub fn preproc_decision_classes(
        &self,
        body: &Body,
        modes: CompilationModes,
    ) -> Vec<FxHashMap<PreprocDecisionKey, Option<bool>>> {
        enum PreprocTruth {
            Always(bool),
            Dynamic(PreprocCondition),
        }

        let has_preproc = self.vertices().any(|(_, v)| matches!(v, CfgVertex::PreprocCondition(_)));
        if !has_preproc {
            return Vec::new();
        }
        let mut conds: Vec<(PreprocDecisionKey, PreprocTruth)> = Vec::new();
        let mut push_cond = |key: PreprocDecisionKey, cond: PreprocCondition| {
            let truth = if cond.is_contradiction() {
                PreprocTruth::Always(false)
            } else if cond.is_tautology() {
                PreprocTruth::Always(true)
            } else {
                PreprocTruth::Dynamic(cond)
            };
            conds.push((key, truth));
        };
        for (_, stmt) in body.stmts_iter() {
            if let Stmt::PreprocIf(pre) = stmt {
                push_cond((pre.condition_range, Some(pre.directive_range)), pre.condition.clone());
                for (idx, (cond_range, dir_range, _)) in pre.elsif_branches.iter().enumerate() {
                    let cond =
                        pre.elsif_conditions.get(idx).cloned().unwrap_or(PreprocCondition::Unknown);
                    push_cond((*cond_range, Some(*dir_range)), cond);
                }
            }
        }
        if conds.is_empty() {
            return Vec::new();
        }
        let mut seen: Vec<Vec<Option<bool>>> = Vec::new();
        for env in modes.desktop[1].iter() {
            let row: Vec<Option<bool>> = conds
                .iter()
                .map(|(_, truth)| match truth {
                    PreprocTruth::Always(val) => Some(*val),
                    PreprocTruth::Dynamic(cond) => cond.eval_with(env, Some(true)),
                })
                .collect();
            if !seen.contains(&row) {
                seen.push(row);
            }
        }
        for env in modes.desktop[0].iter() {
            let row: Vec<Option<bool>> = conds
                .iter()
                .map(|(_, truth)| match truth {
                    PreprocTruth::Always(val) => Some(*val),
                    PreprocTruth::Dynamic(cond) => cond.eval_with(env, Some(false)),
                })
                .collect();
            if !seen.contains(&row) {
                seen.push(row);
            }
        }
        for (bit, runtime) in MOBILE_RUNTIMES {
            if (modes.mobile & bit) == 0 {
                continue;
            }
            let row: Vec<Option<bool>> = conds
                .iter()
                .map(|(_, truth)| match truth {
                    PreprocTruth::Always(val) => Some(*val),
                    PreprocTruth::Dynamic(cond) => cond.eval_mobile_app(runtime),
                })
                .collect();
            if !seen.contains(&row) {
                seen.push(row);
            }
        }
        seen.into_iter()
            .map(|row| conds.iter().zip(row).map(|((key, _), verdict)| (*key, verdict)).collect())
            .collect()
    }

    /// The subset of `targets` that have executable code running after them along
    /// at least one normal (non-exception), compilation-consistent path in `body`.
    ///
    /// `modes` carries the owning body's desktop and mobile [`CompilationModes`].
    /// Continuing an enclosing loop along its back-edge (`exit_body -> header`
    /// or `Продолжить -> header`) is treated as exiting to the code after the loop
    /// rather than as code after the call; only statements following the loop
    /// (reached through the header's `FalseBranch`) or remaining statements inside
    /// the current iteration count.
    pub fn stmts_with_following_code(
        &self,
        body: &Body,
        targets: &[StmtId],
        modes: CompilationModes,
    ) -> FxHashSet<StmtId> {
        let mut flagged = FxHashSet::default();
        if targets.is_empty() || modes.is_empty() {
            return flagged;
        }

        let target_set: FxHashSet<StmtId> = targets.iter().copied().collect();
        let mut target_locations: FxHashMap<StmtId, (NodeIndex, usize)> = FxHashMap::default();
        let mut block_last_exec: FxHashMap<NodeIndex, Option<usize>> = FxHashMap::default();
        let mut loop_header_by_stmt: FxHashMap<StmtId, NodeIndex> = FxHashMap::default();
        let mut label_blocks: FxHashMap<StmtId, (hir_def::Name, NodeIndex)> = FxHashMap::default();
        let mut goto_blocks: Vec<(NodeIndex, hir_def::Name)> = Vec::new();
        let mut has_preproc = false;

        for (node, vertex) in self.vertices() {
            match vertex {
                CfgVertex::BasicBlock(bb) => {
                    let mut last_exec = None;
                    for (pos, &stmt_id) in bb.statements().iter().enumerate() {
                        let stmt = body.stmt(stmt_id);
                        if is_executable_block_stmt(stmt) {
                            last_exec = Some(pos);
                        }
                        if let Stmt::Label(name) = stmt {
                            label_blocks
                                .insert(stmt_id, (hir_def::normalize_match_name(name), node));
                        }
                        if target_set.contains(&stmt_id) {
                            target_locations.insert(stmt_id, (node, pos));
                        }
                    }
                    if let Some(&last_id) = bb.statements().last() {
                        if let Stmt::Goto(name) = body.stmt(last_id) {
                            goto_blocks.push((node, hir_def::normalize_match_name(name)));
                        }
                    }
                    block_last_exec.insert(node, last_exec);
                }
                CfgVertex::WhileHeader(_)
                | CfgVertex::ForHeader(_)
                | CfgVertex::ForEachHeader(_) => {
                    if let Some(origin) = self.source_stmt_id(node) {
                        loop_header_by_stmt.insert(origin, node);
                    }
                }
                CfgVertex::PreprocCondition(_) => {
                    has_preproc = true;
                }
                _ => {}
            }
        }

        let mut enclosing_loops: FxHashMap<StmtId, Vec<NodeIndex>> = FxHashMap::default();
        if !loop_header_by_stmt.is_empty() {
            let mut loop_stack = Vec::new();
            collect_enclosing_loops(
                body,
                body.body_stmts_typed(),
                &target_set,
                &loop_header_by_stmt,
                &mut loop_stack,
                &mut enclosing_loops,
            );
        }

        let mut evaluate = |decisions: Option<&FxHashMap<PreprocDecisionKey, Option<bool>>>| {
            let mut goto_overrides: FxHashMap<NodeIndex, Vec<NodeIndex>> = FxHashMap::default();
            if let Some(decisions) = decisions.filter(|_| !goto_blocks.is_empty()) {
                let mut compiled_labels = FxHashSet::default();
                collect_compiled_label_stmts(
                    body,
                    body.body_stmts_typed(),
                    decisions,
                    &mut compiled_labels,
                );
                let mut by_name: FxHashMap<&hir_def::Name, Vec<NodeIndex>> = FxHashMap::default();
                for (stmt_id, (name, node)) in &label_blocks {
                    if compiled_labels.contains(stmt_id) {
                        by_name.entry(name).or_default().push(*node);
                    }
                }
                for (goto_node, name) in &goto_blocks {
                    goto_overrides
                        .insert(*goto_node, by_name.get(name).cloned().unwrap_or_default());
                }
            }
            let reachable = self.reachable_in_mode(decisions, &goto_overrides);
            for &stmt_id in targets {
                if flagged.contains(&stmt_id) {
                    continue;
                }
                let Some(&(start_node, pos)) = target_locations.get(&stmt_id) else {
                    continue;
                };
                if !reachable.contains(&start_node) {
                    continue;
                }
                if block_last_exec
                    .get(&start_node)
                    .copied()
                    .flatten()
                    .is_some_and(|last| last > pos)
                {
                    flagged.insert(stmt_id);
                    continue;
                }
                let own_loops = enclosing_loops.get(&stmt_id).map(Vec::as_slice).unwrap_or(&[]);
                if self.has_following_executable_vertex(
                    start_node,
                    own_loops,
                    &block_last_exec,
                    decisions,
                    &goto_overrides,
                ) {
                    flagged.insert(stmt_id);
                }
            }
        };

        if !has_preproc {
            evaluate(None);
        } else {
            let classes = self.preproc_decision_classes(body, modes);
            for decisions in &classes {
                evaluate(Some(decisions));
            }
        }

        flagged
    }

    fn preproc_edge_allowed(
        &self,
        node: NodeIndex,
        edge: &CfgEdgeType,
        decisions: Option<&FxHashMap<PreprocDecisionKey, Option<bool>>>,
    ) -> bool {
        let Some(decisions) = decisions else {
            return true;
        };
        let Some(CfgVertex::PreprocCondition(pre)) = self.vertex(node) else {
            return true;
        };
        let key = (pre.condition_range, pre.directive_range);
        match decisions.get(&key).copied().flatten() {
            Some(true) => !matches!(edge, CfgEdgeType::FalseBranch),
            Some(false) => !matches!(edge, CfgEdgeType::TrueBranch),
            None => true,
        }
    }

    fn reachable_in_mode(
        &self,
        decisions: Option<&FxHashMap<PreprocDecisionKey, Option<bool>>>,
        goto_overrides: &FxHashMap<NodeIndex, Vec<NodeIndex>>,
    ) -> FxHashSet<NodeIndex> {
        let mut reached = FxHashSet::default();
        let Some(start) = self.start else {
            return reached;
        };
        let mut stack = vec![start];
        while let Some(node) = stack.pop() {
            if !reached.insert(node) {
                continue;
            }
            if let Some(targets) = goto_overrides.get(&node) {
                stack.extend(targets.iter().copied());
                for (target, kind) in self.outgoing_edges(node) {
                    if matches!(kind, CfgEdgeType::Exception) {
                        stack.push(target);
                    }
                }
                continue;
            }
            for (target, kind) in self.outgoing_edges(node) {
                if kind.is_executable() && self.preproc_edge_allowed(node, kind, decisions) {
                    stack.push(target);
                }
            }
        }
        reached
    }

    fn has_following_executable_vertex(
        &self,
        start_node: NodeIndex,
        enclosing_loops: &[NodeIndex],
        block_last_exec: &FxHashMap<NodeIndex, Option<usize>>,
        decisions: Option<&FxHashMap<PreprocDecisionKey, Option<bool>>>,
        goto_overrides: &FxHashMap<NodeIndex, Vec<NodeIndex>>,
    ) -> bool {
        let mut visited = FxHashSet::default();
        let mut worklist: Vec<NodeIndex> = if let Some(targets) = goto_overrides.get(&start_node) {
            targets.clone()
        } else {
            self.outgoing_edges(start_node)
                .filter(|(_, kind)| {
                    kind.is_executable()
                        && !matches!(kind, CfgEdgeType::Exception)
                        && self.preproc_edge_allowed(start_node, kind, decisions)
                })
                .map(|(target, _)| target)
                .collect()
        };

        while let Some(node) = worklist.pop() {
            if !visited.insert(node) {
                continue;
            }
            if enclosing_loops.contains(&node) {
                // Continuing an enclosing loop back to its header is not code after
                // the call; only exiting the loop (`FalseBranch`) reaches code after it.
                for (target, kind) in self.outgoing_edges(node) {
                    if matches!(kind, CfgEdgeType::FalseBranch) {
                        worklist.push(target);
                    }
                }
                continue;
            }
            match self.vertex(node) {
                Some(CfgVertex::BasicBlock(_)) => {
                    if block_last_exec.get(&node).copied().flatten().is_some() {
                        return true;
                    }
                }
                Some(
                    CfgVertex::Conditional(_)
                    | CfgVertex::LoopEntry(_)
                    | CfgVertex::WhileHeader(_)
                    | CfgVertex::ForHeader(_)
                    | CfgVertex::ForEachHeader(_),
                ) => return true,
                Some(CfgVertex::Try | CfgVertex::PreprocCondition(_)) => {}
                Some(CfgVertex::Exit) | None => continue,
            }
            if let Some(targets) = goto_overrides.get(&node) {
                worklist.extend(targets.iter().copied());
                continue;
            }
            for (target, kind) in self.outgoing_edges(node) {
                if kind.is_executable()
                    && !matches!(kind, CfgEdgeType::Exception)
                    && self.preproc_edge_allowed(node, kind, decisions)
                {
                    worklist.push(target);
                }
            }
        }
        false
    }
}

fn collect_compiled_label_stmts(
    body: &Body,
    stmts: &[StmtIdx],
    decisions: &FxHashMap<PreprocDecisionKey, Option<bool>>,
    out: &mut FxHashSet<StmtId>,
) {
    for &stmt_idx in stmts {
        let stmt_id = StmtId::from_idx(stmt_idx);
        match body.stmt_idx(stmt_idx) {
            Stmt::Label(_) => {
                out.insert(stmt_id);
            }
            Stmt::If(if_stmt) => {
                collect_compiled_label_stmts(body, &if_stmt.then_branch, decisions, out);
                for (_, branch) in &if_stmt.elsif_branches {
                    collect_compiled_label_stmts(body, branch, decisions, out);
                }
                if let Some(else_branch) = &if_stmt.else_branch {
                    collect_compiled_label_stmts(body, else_branch, decisions, out);
                }
            }
            Stmt::PreprocIf(pre) => {
                let mut taken_def = false;
                let mut check =
                    |key: PreprocDecisionKey, branch: &[StmtIdx], taken_def: &mut bool| {
                        if *taken_def {
                            return;
                        }
                        match decisions.get(&key).copied().flatten() {
                            Some(true) => {
                                *taken_def = true;
                                collect_compiled_label_stmts(body, branch, decisions, out);
                            }
                            Some(false) => {}
                            None => collect_compiled_label_stmts(body, branch, decisions, out),
                        }
                    };
                check(
                    (pre.condition_range, Some(pre.directive_range)),
                    &pre.then_branch,
                    &mut taken_def,
                );
                for (cond_range, dir_range, branch) in &pre.elsif_branches {
                    check((*cond_range, Some(*dir_range)), branch, &mut taken_def);
                }
                if !taken_def {
                    if let Some(else_branch) = &pre.else_branch {
                        collect_compiled_label_stmts(body, else_branch, decisions, out);
                    }
                }
            }
            Stmt::While { body: inner, .. }
            | Stmt::For { body: inner, .. }
            | Stmt::ForEach { body: inner, .. } => {
                collect_compiled_label_stmts(body, inner, decisions, out);
            }
            Stmt::Try { body: inner, except } => {
                collect_compiled_label_stmts(body, inner, decisions, out);
                collect_compiled_label_stmts(body, except, decisions, out);
            }
            _ => {}
        }
    }
}

fn is_executable_block_stmt(stmt: &Stmt) -> bool {
    matches!(
        stmt,
        Stmt::Assign { .. }
            | Stmt::Expr(_)
            | Stmt::Execute { .. }
            | Stmt::Raise { .. }
            | Stmt::AddHandler { .. }
            | Stmt::RemoveHandler { .. }
    )
}

fn collect_enclosing_loops(
    body: &Body,
    stmts: &[StmtIdx],
    targets: &FxHashSet<StmtId>,
    loop_header_by_stmt: &FxHashMap<StmtId, NodeIndex>,
    loop_stack: &mut Vec<NodeIndex>,
    out: &mut FxHashMap<StmtId, Vec<NodeIndex>>,
) {
    for &stmt_idx in stmts {
        let stmt_id = StmtId::from_idx(stmt_idx);
        if targets.contains(&stmt_id) && !loop_stack.is_empty() {
            out.insert(stmt_id, loop_stack.clone());
        }
        match body.stmt_idx(stmt_idx) {
            Stmt::If(if_stmt) => {
                collect_enclosing_loops(
                    body,
                    &if_stmt.then_branch,
                    targets,
                    loop_header_by_stmt,
                    loop_stack,
                    out,
                );
                for (_, branch) in &if_stmt.elsif_branches {
                    collect_enclosing_loops(
                        body,
                        branch,
                        targets,
                        loop_header_by_stmt,
                        loop_stack,
                        out,
                    );
                }
                if let Some(else_branch) = &if_stmt.else_branch {
                    collect_enclosing_loops(
                        body,
                        else_branch,
                        targets,
                        loop_header_by_stmt,
                        loop_stack,
                        out,
                    );
                }
            }
            Stmt::PreprocIf(pre) => {
                for branch in pre.branches() {
                    collect_enclosing_loops(
                        body,
                        branch.stmts,
                        targets,
                        loop_header_by_stmt,
                        loop_stack,
                        out,
                    );
                }
            }
            Stmt::While { body: inner, .. }
            | Stmt::For { body: inner, .. }
            | Stmt::ForEach { body: inner, .. } => {
                let header = loop_header_by_stmt.get(&stmt_id).copied();
                if let Some(h) = header {
                    loop_stack.push(h);
                }
                collect_enclosing_loops(body, inner, targets, loop_header_by_stmt, loop_stack, out);
                if header.is_some() {
                    loop_stack.pop();
                }
            }
            Stmt::Try { body: try_body, except } => {
                collect_enclosing_loops(
                    body,
                    try_body,
                    targets,
                    loop_header_by_stmt,
                    loop_stack,
                    out,
                );
                collect_enclosing_loops(
                    body,
                    except,
                    targets,
                    loop_header_by_stmt,
                    loop_stack,
                    out,
                );
            }
            _ => {}
        }
    }
}

fn remap_stmt_nodes(map: &mut FxHashMap<StmtId, NodeIndex>, removed: NodeIndex, last: NodeIndex) {
    map.retain(|_, node| {
        if *node == removed {
            return false;
        }
        if removed != last && *node == last {
            *node = removed;
        }
        true
    });
}

impl Default for ControlFlowGraph {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vertex::BasicBlockVertex;
    use cfg_types::StmtId;
    use la_arena::RawIdx;

    #[test]
    fn reachable_vertices_skips_what_only_an_unexecutable_edge_leads_to() {
        let mut cfg = ControlFlowGraph::new();
        let entry = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        let live = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        let dead = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        cfg.add_edge(entry, live, CfgEdgeType::Unconditional);
        cfg.add_edge(entry, dead, CfgEdgeType::Unexecutable);

        let all = cfg.reachable_vertices(entry, |_| true);
        let executable = cfg.reachable_vertices(entry, |kind| kind.is_executable());

        assert!(all.contains(&dead));
        assert!(!executable.contains(&dead));
        assert!(executable.contains(&live) && executable.contains(&entry));
    }

    #[test]
    fn reachable_vertices_of_a_sink_is_just_the_entry() {
        let mut cfg = ControlFlowGraph::new();
        let entry = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));

        let reached = cfg.reachable_vertices(entry, |_| true);

        assert_eq!(reached.len(), 1);
        assert!(reached.contains(&entry));
    }

    #[test]
    fn reachable_vertices_terminates_on_a_cycle() {
        let mut cfg = ControlFlowGraph::new();
        let first = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        let second = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        cfg.add_edge(first, second, CfgEdgeType::Unconditional);
        cfg.add_edge(second, first, CfgEdgeType::Unconditional);

        let reached = cfg.reachable_vertices(first, |_| true);

        assert_eq!(reached.len(), 2);
    }

    #[test]
    fn reaching_vertices_skips_unexecutable_edges_and_excludes_acyclic_target() {
        let mut cfg = ControlFlowGraph::new();
        let entry = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        let dead = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        let target = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        cfg.add_edge(entry, target, CfgEdgeType::Exception);
        cfg.add_edge(dead, target, CfgEdgeType::Unexecutable);

        let reached = cfg.reaching_vertices(target, |kind| kind.is_executable());

        assert!(reached.contains(&entry));
        assert!(!reached.contains(&dead));
        assert!(!reached.contains(&target));
    }

    #[test]
    fn reaching_vertices_includes_target_on_a_cycle() {
        let mut cfg = ControlFlowGraph::new();
        let first = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        let second = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        cfg.add_edge(first, second, CfgEdgeType::Unconditional);
        cfg.add_edge(second, first, CfgEdgeType::Exception);

        let reached = cfg.reaching_vertices(first, |kind| kind.is_executable());

        assert!(reached.contains(&first));
        assert!(reached.contains(&second));
    }

    #[test]
    fn test_graph_creation() {
        let cfg = ControlFlowGraph::new();
        assert_eq!(cfg.vertex_count(), 1);
        assert!(cfg.start().is_none());
        assert!(cfg.contains_vertex(cfg.exit()));
    }

    #[test]
    fn test_add_vertex() {
        let mut cfg = ControlFlowGraph::new();
        let block = CfgVertex::BasicBlock(BasicBlockVertex::new());
        let idx = cfg.add_vertex(block);

        assert_eq!(cfg.vertex_count(), 2);
        assert!(cfg.vertex(idx).is_some());
    }

    #[test]
    fn source_stmt_id_returns_only_the_explicit_vertex_origin() {
        let mut cfg = ControlFlowGraph::new();
        let stmt_id = StmtId::from_raw(RawIdx::from(7));
        let with_origin =
            cfg.add_vertex_with_origin(CfgVertex::BasicBlock(BasicBlockVertex::new()), stmt_id);
        let without_origin = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));

        assert_eq!(cfg.source_stmt_id(with_origin), Some(stmt_id));
        assert_eq!(cfg.source_stmt_id(without_origin), None);
    }

    #[test]
    fn removing_a_vertex_keeps_the_moved_vertex_origin() {
        let mut cfg = ControlFlowGraph::new();
        let removed_stmt_id = StmtId::from_raw(RawIdx::from(7));
        let moved_stmt_id = StmtId::from_raw(RawIdx::from(8));
        let removed = cfg.add_vertex_with_origin(
            CfgVertex::BasicBlock(BasicBlockVertex::new()),
            removed_stmt_id,
        );
        let moved = cfg
            .add_vertex_with_origin(CfgVertex::BasicBlock(BasicBlockVertex::new()), moved_stmt_id);

        let _ = cfg.remove_vertex(removed);

        assert_eq!(cfg.source_stmt_id(removed), Some(moved_stmt_id));
        assert_eq!(cfg.source_stmt_id(moved), None);
    }

    #[test]
    fn test_add_edge() {
        let mut cfg = ControlFlowGraph::new();
        let block1 = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        let block2 = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));

        cfg.add_edge(block1, block2, CfgEdgeType::Unconditional);
        assert_eq!(cfg.edge_count(), 1);
    }

    #[test]
    fn test_set_start() {
        let mut cfg = ControlFlowGraph::new();
        let entry = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        cfg.set_start(entry);

        assert_eq!(cfg.start(), Some(entry));
    }

    #[test]
    fn test_reverse_postorder() {
        let mut cfg = ControlFlowGraph::new();
        let b1 = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        let b2 = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        let b3 = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));

        cfg.set_start(b1);
        cfg.add_edge(b1, b2, CfgEdgeType::Unconditional);
        cfg.add_edge(b2, b3, CfgEdgeType::Unconditional);
        cfg.add_edge(b3, cfg.exit(), CfgEdgeType::Unconditional);

        let rpo = cfg.reverse_postorder();

        assert!(rpo.len() >= 4);
        assert_eq!(rpo[0], b1);

        let b1_pos = rpo.iter().position(|&n| n == b1).unwrap();
        let b2_pos = rpo.iter().position(|&n| n == b2).unwrap();
        let b3_pos = rpo.iter().position(|&n| n == b3).unwrap();
        assert!(b1_pos < b2_pos);
        assert!(b2_pos < b3_pos);
    }

    #[test]
    fn test_postorder_from_exit() {
        let mut cfg = ControlFlowGraph::new();
        let b1 = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        let b2 = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));

        cfg.set_start(b1);
        cfg.add_edge(b1, b2, CfgEdgeType::Unconditional);
        cfg.add_edge(b2, cfg.exit(), CfgEdgeType::Unconditional);

        let postorder = cfg.postorder_from_exit();

        assert!(postorder.len() >= 3);
        assert!(postorder.contains(&cfg.exit()));
    }

    #[test]
    fn test_rpo_with_loop() {
        let mut cfg = ControlFlowGraph::new();
        let entry = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        let loop_header = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        let loop_body = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));
        let after_loop = cfg.add_vertex(CfgVertex::BasicBlock(BasicBlockVertex::new()));

        cfg.set_start(entry);
        cfg.add_edge(entry, loop_header, CfgEdgeType::Unconditional);
        cfg.add_edge(loop_header, loop_body, CfgEdgeType::TrueBranch);
        cfg.add_edge(loop_header, after_loop, CfgEdgeType::FalseBranch);
        cfg.add_edge(loop_body, loop_header, CfgEdgeType::Unconditional);
        cfg.add_edge(after_loop, cfg.exit(), CfgEdgeType::Unconditional);

        let rpo = cfg.reverse_postorder();

        assert_eq!(rpo[0], entry);

        let header_pos = rpo.iter().position(|&n| n == loop_header).unwrap();
        let body_pos = rpo.iter().position(|&n| n == loop_body).unwrap();
        assert!(header_pos < body_pos);
    }
}
