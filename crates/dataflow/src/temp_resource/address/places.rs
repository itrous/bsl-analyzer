use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, VecDeque};

use cfg::{CfgVertex, ControlFlowGraph};
use hir_def::body::Body;
use hir_def::hir::{Expr, ExprIdx, Stmt};
use hir_def::IdConversion;
use petgraph::graph::NodeIndex;
use rustc_hash::{FxHashMap, FxHashSet};
use stdx::case::CaseExt;

use super::super::{walk_expr, walk_stmt_subexprs};
use super::aliases::{may_group_in, slot_aliases_with, AliasSet};
use super::{AddressCall, AddressProvider};

pub(super) type Place = u32;

/// Sentinel kept place representing ownership by a platform object (such as a details description)
/// evaluated flow-sensitively at the read or copy site. Never overwritten by assignments.
pub(super) const EXTERNALLY_OWNED: Place = 0;

/// Copies made in turn of each other name ever longer fields, so the search for them is bounded.
/// Past the bound an address under one more name counts as another address.
const COPIED_FIELDS_LIMIT: usize = 256;

/// Caps DAG traversal work during copy-field synthesis so shared subexpressions cannot explode.
const MAX_RENAME_STEPS: usize = 4096;

/// The places of a body by their structure, so two spellings of one place are one number.
#[derive(Debug)]
pub(super) struct Places {
    pub(super) numbers: FxHashMap<Shape, Place>,
    pub(super) shapes: Vec<Shape>,
    pub(super) by_expr: FxHashMap<ExprIdx, Option<Place>>,
    /// The places whose value outlives the body (module/form/object state and their sub-places,
    /// plus `EXTERNALLY_OWNED`).
    pub(super) kept: BTreeSet<Place>,
}

/// What stands at the top of a place and the places below it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Shape {
    pub(super) head: String,
    pub(super) parts: Vec<Place>,
}

impl Places {
    pub(super) fn new() -> Self {
        let mut places = Self {
            numbers: FxHashMap::default(),
            shapes: Vec::new(),
            by_expr: FxHashMap::default(),
            kept: BTreeSet::new(),
        };
        let owned = places.number("<owned>".to_owned(), Vec::new());
        debug_assert_eq!(owned, EXTERNALLY_OWNED);
        places.kept.insert(owned);
        places
    }

    pub(super) fn of_expr(
        &mut self,
        body: &Body,
        provider: &dyn AddressProvider,
        calls: &FxHashMap<ExprIdx, AddressCall>,
        expr: ExprIdx,
    ) -> Option<Place> {
        if let Some(&known) = self.by_expr.get(&expr) {
            return known;
        }
        let place = self.build(body, provider, calls, expr);
        self.by_expr.insert(expr, place);
        place
    }

    fn build(
        &mut self,
        body: &Body,
        provider: &dyn AddressProvider,
        calls: &FxHashMap<ExprIdx, AddressCall>,
        expr: ExprIdx,
    ) -> Option<Place> {
        if matches!(calls.get(&expr), Some(AddressCall::Allocate)) {
            return None;
        }
        match body.expr_idx(expr) {
            Expr::Path(name) if provider.is_state(expr) => Some(self.state(name.as_str())),
            Expr::Path(name) => Some(self.number(local_name(name.as_str()), Vec::new())),
            Expr::Field { base, field } if provider.is_state_member(*base, field.as_str()) => {
                Some(self.state(field.as_str()))
            }
            Expr::Field { base, field } => {
                let object = self.of_expr(body, provider, calls, *base)?;
                let place = self.number(format!(".{}", field.as_str().fold_lower()), vec![object]);
                if self.kept.contains(&object) {
                    self.kept.insert(place);
                }
                Some(place)
            }
            Expr::Index { base, index } => {
                let object = self.of_expr(body, provider, calls, *base)?;
                let index = self.of_expr(body, provider, calls, *index)?;
                let place = self.number("[]".to_owned(), vec![object, index]);
                if self.kept.contains(&object) {
                    self.kept.insert(place);
                }
                Some(place)
            }
            // A repeated call with the same arguments is taken for the same address.
            Expr::Call { callee, args } => {
                let mut parts = vec![self.of_expr(body, provider, calls, *callee)?];
                for &arg in args.iter() {
                    parts.push(self.of_expr(body, provider, calls, arg)?);
                }
                Some(self.number("()".to_owned(), parts))
            }
            Expr::MethodCall { receiver, method, args } => {
                let mut parts = vec![self.of_expr(body, provider, calls, *receiver)?];
                for &arg in args.iter() {
                    parts.push(self.of_expr(body, provider, calls, arg)?);
                }
                Some(self.number(format!(".{}()", method.as_str().fold_lower()), parts))
            }
            Expr::Literal(literal) => Some(self.number(format!("={literal:?}"), Vec::new())),
            _ => None,
        }
    }

    fn state(&mut self, name: &str) -> Place {
        let place = self.number(state_name(name), Vec::new());
        self.kept.insert(place);
        place
    }

    fn number(&mut self, head: String, parts: Vec<Place>) -> Place {
        let shape = Shape { head, parts };
        if let Some(&known) = self.numbers.get(&shape) {
            return known;
        }
        let place = self.shapes.len() as Place;
        self.shapes.push(shape.clone());
        self.numbers.insert(shape, place);
        place
    }

    fn copy_edges(&self, body: &Body) -> Vec<(Place, Place)> {
        let mut edges: Vec<(Place, Place)> = Vec::new();
        for (_, stmt) in body.stmts_iter() {
            let Stmt::Assign { target, value } = stmt else { continue };
            if !matches!(
                body.expr_idx(*value),
                Expr::Path(_) | Expr::Field { .. } | Expr::Index { .. }
            ) {
                continue;
            }
            let place = |expr: &ExprIdx| self.by_expr.get(expr).copied().flatten();
            let (Some(target), Some(source)) = (place(target), place(value)) else { continue };
            if target == source || self.mentions(source, target) || self.mentions(target, source) {
                continue;
            }
            edges.push((target, source));
        }
        edges.sort_unstable();
        edges.dedup();
        edges
    }

    fn is_literal(&self, place: Place) -> bool {
        self.shape(place).head.starts_with('=')
    }

    /// Breadth-first distance from temp-storage call arguments across non-literal place/assignment
    /// edges. Unrelated state attributes and equal literals (`0`, `""`, `Неопределено`) are
    /// excluded so unrelated copy chains cannot compete for the synthesis budget.
    fn root_distances(
        &self,
        body: &Body,
        calls: &FxHashMap<ExprIdx, AddressCall>,
    ) -> FxHashMap<Place, u32> {
        let mut adj: Vec<Vec<Place>> = vec![Vec::new(); self.shapes.len()];
        for (idx, shape) in self.shapes.iter().enumerate() {
            let place = idx as Place;
            if self.is_literal(place) {
                continue;
            }
            for &part in &shape.parts {
                if !self.is_literal(part) {
                    adj[place as usize].push(part);
                    adj[part as usize].push(place);
                }
            }
        }
        for (_, stmt) in body.stmts_iter() {
            if let Stmt::Assign { target, value } = stmt {
                if let (Some(t), Some(v)) = (
                    self.by_expr.get(target).copied().flatten(),
                    self.by_expr.get(value).copied().flatten(),
                ) {
                    if !self.is_literal(t) && !self.is_literal(v) {
                        adj[t as usize].push(v);
                        adj[v as usize].push(t);
                    }
                }
            }
        }
        let mut dist = FxHashMap::default();
        let mut queue = VecDeque::new();
        for call in calls.values() {
            let expr = match *call {
                AddressCall::Read(e)
                | AddressCall::Release(e)
                | AddressCall::Put(e)
                | AddressCall::Check { address: e, proves_address: true } => e,
                AddressCall::Allocate | AddressCall::Check { proves_address: false, .. } => {
                    continue
                }
            };
            if let Some(Some(place)) = self.by_expr.get(&expr) {
                if !self.is_literal(*place) && dist.insert(*place, 0).is_none() {
                    queue.push_back(*place);
                }
            }
        }
        while let Some(place) = queue.pop_front() {
            let next = dist[&place] + 1;
            for &neighbor in &adj[place as usize] {
                if let std::collections::hash_map::Entry::Vacant(slot) = dist.entry(neighbor) {
                    slot.insert(next);
                    queue.push_back(neighbor);
                }
            }
        }
        dist
    }

    /// After `Копия = Настройки` a field named through one of them belongs to both, so an address
    /// needs a place under the other name as well. Expands only the component connected to kept
    /// state and temp-storage operations, ordered by seed distance then hop count so distant or
    /// unrelated copy chains cannot exhaust the synthesis budget before owner copies.
    pub(super) fn add_fields_of_copies(
        &mut self,
        body: &Body,
        calls: &FxHashMap<ExprIdx, AddressCall>,
    ) {
        let dist = self.root_distances(body, calls);
        let addresses = calls.values().filter_map(|call| match *call {
            AddressCall::Read(address)
            | AddressCall::Release(address)
            | AddressCall::Put(address)
            | AddressCall::Check { address, .. } => Some(address),
            AddressCall::Allocate => None,
        });
        let assigned = body
            .stmts_iter()
            .filter_map(|(_, stmt)| match stmt {
                Stmt::Assign { target, value } => Some([*target, *value]),
                _ => None,
            })
            .flatten();
        let mut named_set: FxHashSet<Place> = FxHashSet::default();
        let mut heap: BinaryHeap<Reverse<(u32, u32, u32, Place)>> = BinaryHeap::new();
        for expr in addresses.chain(assigned) {
            let Some(place) = self.by_expr.get(&expr).copied().flatten() else { continue };
            let Some(&seed_dist) = dist.get(&place) else { continue };
            if self.is_field(place) && named_set.insert(place) {
                heap.push(Reverse((seed_dist, 0, seed_dist, place)));
            }
        }

        let mut copy_edges: Vec<(Place, Place)> = self
            .copy_edges(body)
            .into_iter()
            .filter(|&(t, s)| dist.contains_key(&t) && dist.contains_key(&s))
            .collect();
        copy_edges.sort_unstable_by_key(|&(t, s)| {
            (!(self.kept.contains(&t) || self.kept.contains(&s)), t, s)
        });

        let mut added = 0;
        let mut steps = 0;
        while let Some(Reverse((_, hops, seed_dist, place))) = heap.pop() {
            for &(target, source) in &copy_edges {
                for (from, to) in [(target, source), (source, target)] {
                    if place == from || !self.mentions(place, from) {
                        continue;
                    }
                    let mut memo = FxHashMap::default();
                    let Some(renamed) = self.add_renamed(place, from, to, &mut memo, &mut steps)
                    else {
                        return;
                    };
                    if named_set.insert(renamed) {
                        let next_hops = hops + 1;
                        heap.push(Reverse((
                            seed_dist.saturating_add(next_hops),
                            next_hops,
                            seed_dist,
                            renamed,
                        )));
                        added += 1;
                        if added >= COPIED_FIELDS_LIMIT {
                            return;
                        }
                    }
                }
            }
        }
    }

    /// Pre-allocates a wildcard element place `container[*]` for every container of a kept
    /// indexed place, so changing an index variable preserves container ownership without
    /// growing the place table during solving.
    pub(super) fn add_kept_wildcards(&mut self) {
        let containers: Vec<Place> = self
            .kept
            .iter()
            .copied()
            .filter_map(|place| {
                let shape = self.shape(place);
                (shape.head == "[]" && !shape.parts.is_empty()).then(|| shape.parts[0])
            })
            .collect();
        for container in containers {
            let wildcard = self.number("[*]".to_owned(), vec![container]);
            self.kept.insert(wildcard);
        }
    }

    fn wildcard_of(&self, container: Place) -> Option<Place> {
        self.numbers.get(&Shape { head: "[*]".to_owned(), parts: vec![container] }).copied()
    }

    /// A field or an element reached without a call.
    pub(super) fn is_field(&self, place: Place) -> bool {
        !self.shape(place).parts.is_empty() && self.has_no_call(place)
    }

    fn has_no_call(&self, place: Place) -> bool {
        let mut seen = FxHashSet::default();
        let mut stack = vec![place];
        while let Some(cur) = stack.pop() {
            if !seen.insert(cur) {
                continue;
            }
            let shape = self.shape(cur);
            if shape.head.ends_with("()") {
                return false;
            }
            stack.extend(&shape.parts);
        }
        true
    }

    fn add_renamed(
        &mut self,
        place: Place,
        from: Place,
        to: Place,
        memo: &mut FxHashMap<Place, Place>,
        steps: &mut usize,
    ) -> Option<Place> {
        if place == from {
            return Some(to);
        }
        if let Some(&cached) = memo.get(&place) {
            return Some(cached);
        }
        *steps += 1;
        if *steps > MAX_RENAME_STEPS {
            return None;
        }
        let Shape { head, parts } = self.shape(place).clone();
        if parts.is_empty() {
            return Some(place);
        }
        let mut new_parts = Vec::with_capacity(parts.len());
        for part in parts {
            new_parts.push(self.add_renamed(part, from, to, memo, steps)?);
        }
        let object_kept = self.kept.contains(&new_parts[0]);
        let renamed = self.number(head, new_parts);
        if object_kept {
            self.kept.insert(renamed);
        }
        memo.insert(place, renamed);
        Some(renamed)
    }

    pub(super) fn shape(&self, place: Place) -> &Shape {
        &self.shapes[place as usize]
    }

    /// Iterative DAG reachability so shared subexpressions are visited at most once.
    pub(super) fn mentions(&self, place: Place, part: Place) -> bool {
        if place == part {
            return true;
        }
        let mut seen = FxHashSet::default();
        let mut stack = vec![place];
        while let Some(cur) = stack.pop() {
            if cur == part {
                return true;
            }
            if seen.insert(cur) {
                stack.extend(&self.shape(cur).parts);
            }
        }
        false
    }

    pub(super) fn mentions_any(&self, place: Place, targets: &[Place]) -> bool {
        if targets.is_empty() {
            return false;
        }
        let mut seen = FxHashSet::default();
        let mut stack = vec![place];
        while let Some(cur) = stack.pop() {
            if targets.contains(&cur) {
                return true;
            }
            if seen.insert(cur) {
                stack.extend(&self.shape(cur).parts);
            }
        }
        false
    }

    /// True when any proper sub-place of `place` (`shape.parts`) mentions a place in `targets`,
    /// meaning an assignment overwriting `targets` changes which slot `place` refers to afterwards.
    pub(super) fn parts_mention_any(&self, place: Place, targets: &[Place]) -> bool {
        self.shape(place).parts.iter().any(|&part| self.mentions_any(part, targets))
    }

    /// True when `place` reaches any target in `targets` along a path that does not pass through
    /// `source` (so replacing `source` still leaves an occurrence of that target in the renamed
    /// expression).
    pub(super) fn mentions_any_outside(
        &self,
        place: Place,
        source: Place,
        targets: &[Place],
    ) -> bool {
        if targets.is_empty() || place == source {
            return false;
        }
        let mut seen = FxHashSet::default();
        let mut stack = vec![place];
        while let Some(cur) = stack.pop() {
            if cur == source || !seen.insert(cur) {
                continue;
            }
            if targets.contains(&cur) {
                return true;
            }
            stack.extend(&self.shape(cur).parts);
        }
        false
    }

    /// When a kept place mentions `targets` only inside an index expression (not its own
    /// container chain), degrades it to the enclosing container's wildcard element `container[*]`.
    pub(super) fn degrade_for_index_change(
        &self,
        place: Place,
        targets: &[Place],
    ) -> Option<Place> {
        if targets.contains(&place) {
            return None;
        }
        self.degrade_written_target(place, targets)
    }

    /// Degrades a kept indexed write target (or a field inside one) whose index expression may
    /// be altered by `targets`, while its enclosing container remains untouched, to `container[*]`.
    pub(super) fn degrade_written_target(&self, place: Place, targets: &[Place]) -> Option<Place> {
        let shape = self.shape(place);
        if shape.head == "[]" {
            let container = shape.parts[0];
            if !self.mentions_any(container, targets) {
                return self.wildcard_of(container);
            }
            return self.degrade_for_index_change(container, targets);
        }
        if let Some(&object) = shape.parts.first() {
            return self.degrade_for_index_change(object, targets);
        }
        None
    }

    fn insert_observed(
        &self,
        place: Place,
        observed: &mut BTreeSet<Place>,
        worklist: &mut Vec<Place>,
    ) {
        let mut stack = vec![place];
        while let Some(cur) = stack.pop() {
            if observed.insert(cur) {
                worklist.push(cur);
                stack.extend(&self.shape(cur).parts);
            }
        }
    }

    fn syntactic_parts_observed(
        &self,
        place: Place,
        syntactic_count: Place,
        observed: &BTreeSet<Place>,
    ) -> bool {
        let mut seen = FxHashSet::default();
        let mut stack = vec![place];
        while let Some(cur) = stack.pop() {
            if !seen.insert(cur) {
                continue;
            }
            if cur < syntactic_count {
                if !observed.contains(&cur) {
                    return false;
                }
            } else {
                stack.extend(&self.shape(cur).parts);
            }
        }
        true
    }

    /// Places that can be observed by any expression, state owner, or write-target base/index in
    /// the body: every non-LHS expression, proper sub-parts of every assignment target, and
    /// `kept` places whose syntactic parts are observed, closed backward (`target -> source`)
    /// along copy edges via an indexed worklist.
    /// Must be called after `add_fields_of_copies` and `add_kept_wildcards`.
    pub(super) fn relevant_places(&self, body: &Body, syntactic_count: Place) -> BTreeSet<Place> {
        let assign_targets: FxHashSet<ExprIdx> = body
            .stmts_iter()
            .filter_map(|(_, stmt)| match stmt {
                Stmt::Assign { target, .. } => Some(*target),
                _ => None,
            })
            .collect();

        let mut observed = BTreeSet::new();
        let mut worklist = Vec::new();
        for (expr_id, _) in body.exprs_iter() {
            let expr = expr_id.to_idx();
            let Some(place) = self.by_expr.get(&expr).copied().flatten() else { continue };
            if assign_targets.contains(&expr) {
                for &part in &self.shape(place).parts {
                    self.insert_observed(part, &mut observed, &mut worklist);
                }
            } else {
                self.insert_observed(place, &mut observed, &mut worklist);
            }
        }
        for &place in &self.kept {
            if place < syntactic_count {
                self.insert_observed(place, &mut observed, &mut worklist);
            }
        }

        let mut sources_of: Vec<Vec<Place>> = vec![Vec::new(); self.shapes.len()];
        for (target, source) in self.copy_edges(body) {
            sources_of[target as usize].push(source);
        }

        let enqueue_synthesized_kept =
            |observed: &mut BTreeSet<Place>, worklist: &mut Vec<Place>| {
                let ready: Vec<Place> = self
                    .kept
                    .iter()
                    .copied()
                    .filter(|&p| {
                        p >= syntactic_count
                            && !observed.contains(&p)
                            && self.syntactic_parts_observed(p, syntactic_count, observed)
                    })
                    .collect();
                for place in ready {
                    self.insert_observed(place, observed, worklist);
                }
            };

        enqueue_synthesized_kept(&mut observed, &mut worklist);
        let mut proper_parts = Vec::new();
        let mut seen_parts = FxHashSet::default();
        while !worklist.is_empty() {
            while let Some(place) = worklist.pop() {
                proper_parts.clear();
                seen_parts.clear();
                proper_parts.extend(&self.shape(place).parts);
                while let Some(part) = proper_parts.pop() {
                    if !seen_parts.insert(part) {
                        continue;
                    }
                    for &source in &sources_of[part as usize] {
                        if let Some(renamed) = self.renamed(place, part, source) {
                            self.insert_observed(renamed, &mut observed, &mut worklist);
                        }
                    }
                    proper_parts.extend(&self.shape(part).parts);
                }
            }
            enqueue_synthesized_kept(&mut observed, &mut worklist);
        }
        observed
    }

    fn copy_source(&self, body: &Body, value: ExprIdx) -> Option<Place> {
        matches!(body.expr_idx(value), Expr::Path(_) | Expr::Field { .. } | Expr::Index { .. })
            .then(|| self.by_expr.get(&value).copied().flatten())
            .flatten()
    }

    fn apply_reaching_copy(&self, body: &Body, stmt: &Stmt, copies: &mut AliasSet) {
        let Stmt::Assign { target, value } = stmt else { return };
        let Some(target_place) = self.by_expr.get(target).copied().flatten() else { return };
        let src_partners: Vec<Place> = self
            .copy_source(body, *value)
            .map(|src| may_group_in(copies, src).into_iter().collect())
            .unwrap_or_default();
        copies.retain(|&(a, b)| !self.mentions(a, target_place) && !self.mentions(b, target_place));
        for partner in src_partners {
            if partner != target_place
                && !self.mentions(partner, target_place)
                && !self.mentions(target_place, partner)
            {
                let pair = if target_place < partner {
                    (target_place, partner)
                } else {
                    (partner, target_place)
                };
                copies.insert(pair);
            }
        }
    }

    /// Forward reaching copy pairs per CFG block entry, so backward liveness can resolve writes
    /// made through a previously established container/index alias (`Копия = Пакет; Пакет.Адрес = Адрес`).
    fn reaching_copies(
        &self,
        cfg: &ControlFlowGraph,
        body: &Body,
    ) -> FxHashMap<NodeIndex, AliasSet> {
        let mut block_in: FxHashMap<NodeIndex, AliasSet> = FxHashMap::default();
        let mut block_out: FxHashMap<NodeIndex, AliasSet> = FxHashMap::default();
        let mut worklist: VecDeque<NodeIndex> = cfg.reverse_postorder().into_iter().collect();
        let mut in_worklist: FxHashSet<NodeIndex> = worklist.iter().copied().collect();
        let max_visits = cfg.vertices().count().max(1).saturating_mul(32);
        let mut visits = 0usize;

        while let Some(block_idx) = worklist.pop_front() {
            in_worklist.remove(&block_idx);
            visits += 1;
            if visits > max_visits {
                break;
            }
            let mut copies = AliasSet::new();
            for (pred_idx, _) in cfg.incoming_edges(block_idx) {
                if let Some(pred_out) = block_out.get(&pred_idx) {
                    copies.extend(pred_out.iter().copied());
                }
            }
            block_in.insert(block_idx, copies.clone());
            if let Some(CfgVertex::BasicBlock(block)) = cfg.vertex(block_idx) {
                for &stmt_id in block.statements() {
                    self.apply_reaching_copy(body, body.stmt_idx(stmt_id.to_idx()), &mut copies);
                }
            }
            let prev = block_out.entry(block_idx).or_default();
            if *prev != copies {
                *prev = copies;
                for (succ_idx, _) in cfg.outgoing_edges(block_idx) {
                    if in_worklist.insert(succ_idx) {
                        worklist.push_back(succ_idx);
                    }
                }
            }
        }
        block_in
    }

    /// Flow-sensitive backward liveness over the CFG computing, per CFG vertex entry, the places
    /// that can hold an address flowing into an upcoming temp-storage operation (`Read`,
    /// `Release`, `Put`, or `Check { proves_address: true }`). Uses forward `reaching_copies` so
    /// writes through a previously established container alias (`Копия = Пакет; Пакет.Адрес = Адрес`)
    /// propagate liveness to the assigned source without pulling in post-call reuses.
    pub(super) fn live_call_places(
        &self,
        cfg: &ControlFlowGraph,
        body: &Body,
        calls: &FxHashMap<ExprIdx, AddressCall>,
    ) -> FxHashMap<NodeIndex, BTreeSet<Place>> {
        let copies_in = self.reaching_copies(cfg, body);
        let add_call_arg = |expr: ExprIdx, live: &mut BTreeSet<Place>| {
            let arg = match calls.get(&expr).copied() {
                Some(
                    AddressCall::Read(e)
                    | AddressCall::Release(e)
                    | AddressCall::Put(e)
                    | AddressCall::Check { address: e, proves_address: true },
                ) => e,
                _ => return,
            };
            if let Some(Some(place)) = self.by_expr.get(&arg) {
                live.insert(*place);
            }
        };
        let add_call_args_in_expr = |root: ExprIdx, live: &mut BTreeSet<Place>| {
            walk_expr(body, root, &mut |expr| add_call_arg(expr, live));
        };

        let mut block_in: FxHashMap<NodeIndex, BTreeSet<Place>> = FxHashMap::default();
        let mut worklist: VecDeque<NodeIndex> = cfg.postorder_from_exit().into_iter().collect();
        let mut in_worklist: FxHashSet<NodeIndex> = worklist.iter().copied().collect();
        let max_visits = cfg.vertices().count().max(1).saturating_mul(64);
        let mut visits = 0usize;

        while let Some(block_idx) = worklist.pop_front() {
            in_worklist.remove(&block_idx);
            visits += 1;
            if visits > max_visits {
                break;
            }
            let mut live = BTreeSet::new();
            for (succ_idx, _) in cfg.outgoing_edges(block_idx) {
                if let Some(succ_in) = block_in.get(&succ_idx) {
                    live.extend(succ_in.iter().copied());
                }
            }
            match cfg.vertex(block_idx) {
                Some(CfgVertex::BasicBlock(block)) => {
                    let stmts = block.statements();
                    let mut stmt_copies: Option<Vec<AliasSet>> = None;
                    for (stmt_pos, &stmt_id) in stmts.iter().enumerate().rev() {
                        let stmt = body.stmt_idx(stmt_id.to_idx());
                        if !live.is_empty() {
                            if let Stmt::Assign { target, value } = stmt {
                                if let Some(target_place) =
                                    self.by_expr.get(target).copied().flatten()
                                {
                                    let copy_src = self.copy_source(body, *value);
                                    let direct_affected: Vec<Place> = live
                                        .iter()
                                        .copied()
                                        .filter(|&p| self.mentions(p, target_place))
                                        .collect();
                                    for p in &direct_affected {
                                        live.remove(p);
                                    }
                                    if let Some(src) = copy_src {
                                        for p in direct_affected {
                                            if let Some(renamed) =
                                                self.renamed(p, target_place, src)
                                            {
                                                live.insert(renamed);
                                            }
                                        }
                                        let copies_table = stmt_copies.get_or_insert_with(|| {
                                            let mut cur = copies_in
                                                .get(&block_idx)
                                                .cloned()
                                                .unwrap_or_default();
                                            let mut table = Vec::with_capacity(stmts.len());
                                            for &sid in stmts {
                                                table.push(cur.clone());
                                                self.apply_reaching_copy(
                                                    body,
                                                    body.stmt_idx(sid.to_idx()),
                                                    &mut cur,
                                                );
                                            }
                                            table
                                        });
                                        let active_copies = &copies_table[stmt_pos];
                                        if !active_copies.is_empty() {
                                            let aliases =
                                                slot_aliases_with(target_place, self, &|p| {
                                                    may_group_in(active_copies, p)
                                                });
                                            let aliased_add: Vec<Place> = aliases
                                                .into_iter()
                                                .filter(|&alias| alias != target_place)
                                                .flat_map(|alias| {
                                                    live.iter()
                                                        .copied()
                                                        .filter(move |&p| self.mentions(p, alias))
                                                        .filter_map(move |p| {
                                                            self.renamed(p, alias, src)
                                                        })
                                                })
                                                .collect();
                                            live.extend(aliased_add);
                                        }
                                    }
                                }
                            }
                        }
                        walk_stmt_subexprs(body, stmt_id, &mut |expr| {
                            add_call_arg(expr, &mut live);
                        });
                    }
                }
                Some(CfgVertex::Conditional(v)) => {
                    add_call_args_in_expr(v.condition.to_idx(), &mut live);
                }
                Some(CfgVertex::WhileHeader(v)) => {
                    add_call_args_in_expr(v.condition.to_idx(), &mut live);
                }
                Some(CfgVertex::LoopEntry(v)) => {
                    for &root in v.roots().iter().rev() {
                        add_call_args_in_expr(root.to_idx(), &mut live);
                    }
                }
                _ => {}
            }
            let prev = block_in.entry(block_idx).or_default();
            if *prev != live {
                *prev = live;
                for (pred_idx, _) in cfg.incoming_edges(block_idx) {
                    if in_worklist.insert(pred_idx) {
                        worklist.push_back(pred_idx);
                    }
                }
            }
        }
        block_in
    }

    pub(super) fn named_through(&self) -> Vec<Vec<Place>> {
        let mut through = vec![Vec::new(); self.shapes.len()];
        for place in 0..self.shapes.len() as Place {
            let mut below = BTreeSet::new();
            let mut left = vec![place];
            while let Some(part) = left.pop() {
                if below.insert(part) {
                    left.extend(&self.shape(part).parts);
                }
            }
            for part in below {
                through[part as usize].push(place);
            }
        }
        through
    }

    /// `place` with `from` replaced by `to`, when the body names such a place.
    pub(super) fn renamed(&self, place: Place, from: Place, to: Place) -> Option<Place> {
        let mut memo = FxHashMap::default();
        self.renamed_memo(place, from, to, &mut memo)
    }

    fn renamed_memo(
        &self,
        place: Place,
        from: Place,
        to: Place,
        memo: &mut FxHashMap<Place, Option<Place>>,
    ) -> Option<Place> {
        if place == from {
            return Some(to);
        }
        if let Some(&cached) = memo.get(&place) {
            return cached;
        }
        let shape = self.shape(place);
        if shape.parts.is_empty() {
            return Some(place);
        }
        let mut parts = Vec::with_capacity(shape.parts.len());
        for &part in &shape.parts {
            let Some(renamed) = self.renamed_memo(part, from, to, memo) else {
                memo.insert(place, None);
                return None;
            };
            parts.push(renamed);
        }
        let res = self.numbers.get(&Shape { head: shape.head.clone(), parts }).copied();
        memo.insert(place, res);
        res
    }
}

pub(super) fn local_name(name: &str) -> String {
    format!("local {}", name.fold_lower())
}

pub(super) fn state_name(name: &str) -> String {
    format!("state {}", name.fold_lower())
}
