use std::collections::{BTreeSet, VecDeque};

use cfg::{CfgVertex, ControlFlowGraph};
use hir_def::body::Body;
use hir_def::hir::{Expr, ExprIdx, Stmt};
use hir_def::{IdConversion, StmtId};
use petgraph::graph::NodeIndex;
use rustc_hash::{FxHashMap, FxHashSet};

use super::super::{walk_expr, walk_stmt_subexprs};
use super::aliases::AliasState;
use super::places::{Place, Places};
use super::AddressCall;

/// Per-CFG-vertex backward liveness sets guiding path compaction at merge points.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct BlockLiveness {
    /// Places whose value flows into an upcoming temp-storage call (`Read`, `Release`, `Put`, or
    /// `Check { proves_address: true }`).
    pub(super) calls: BTreeSet<Place>,
    /// Places that can affect a future semantic operation of the address analysis (temp-storage
    /// calls, checks, returns, state writes, slot writes/overwrites, or assignments feeding them),
    /// excluding dead or log-only local copies.
    pub(super) semantic: BTreeSet<Place>,
}

struct SlotAliases {
    must: BTreeSet<Place>,
    extra_may: Vec<Place>,
}

struct BlockForwardInfo {
    slot_aliases: FxHashMap<usize, SlotAliases>,
    copied_addr_slots: FxHashMap<usize, Vec<Place>>,
}

struct AddressDefs {
    opaque_stmts: FxHashMap<StmtId, BTreeSet<Place>>,
    loop_headers: FxHashMap<NodeIndex, BTreeSet<Place>>,
}

struct LivenessCtx<'a> {
    places: &'a Places,
    cfg: &'a ControlFlowGraph,
    body: &'a Body,
    calls: &'a FxHashMap<ExprIdx, AddressCall>,
    named_through: &'a [Vec<Place>],
    tracked: FxHashSet<Place>,
    tracked_named_through: Vec<Vec<Place>>,
    aliases_in: FxHashMap<NodeIndex, AliasState>,
}

fn copy_source(places: &Places, body: &Body, value: ExprIdx) -> Option<Place> {
    matches!(body.expr_idx(value), Expr::Path(_) | Expr::Field { .. } | Expr::Index { .. })
        .then(|| places.by_expr.get(&value).copied().flatten())
        .flatten()
}

fn insert_with_parts(places: &Places, root: Place, set: &mut BTreeSet<Place>) {
    if places.is_literal(root) || !set.insert(root) {
        return;
    }
    let mut stack: Vec<Place> = places.shape(root).parts.clone();
    while let Some(part) = stack.pop() {
        if !places.is_literal(part) && set.insert(part) {
            stack.extend(&places.shape(part).parts);
        }
    }
}

fn insert_proper_parts(places: &Places, place: Place, set: &mut BTreeSet<Place>) {
    for &part in &places.shape(place).parts {
        insert_with_parts(places, part, set);
    }
}

fn add_call_arg_to_set(
    places: &Places,
    calls: &FxHashMap<ExprIdx, AddressCall>,
    expr: ExprIdx,
    include_non_proving_check: bool,
    include_parts: bool,
    set: &mut BTreeSet<Place>,
) {
    let arg = match calls.get(&expr).copied() {
        Some(
            AddressCall::Read(e)
            | AddressCall::Release(e)
            | AddressCall::Put(e)
            | AddressCall::Check { address: e, proves_address: true },
        ) => e,
        Some(AddressCall::Check { address: e, proves_address: false })
            if include_non_proving_check =>
        {
            e
        }
        _ => return,
    };
    if let Some(Some(place)) = places.by_expr.get(&arg) {
        if include_parts {
            insert_with_parts(places, *place, set);
        } else if !places.is_literal(*place) {
            set.insert(*place);
        }
    }
}

/// Collects places that participate in aliasing of written container/index slots (parts of
/// `.field`/`[]` slots whose head is assigned in `body`, matching nested slots, and their
/// backward copy sources) in linear time over `places.shapes` and `body` statements, so scalar
/// copies and call arguments never inflate reaching-alias tracking.
pub(super) fn container_places(places: &Places, body: &Body) -> FxHashSet<Place> {
    let mut written_slot_heads: FxHashSet<&str> = FxHashSet::default();
    let mut sources_of: Vec<Vec<Place>> = vec![Vec::new(); places.shapes.len()];
    for (_, stmt) in body.stmts_iter() {
        let Stmt::Assign { target, value } = stmt else { continue };
        let Some(target_place) = places.by_expr.get(target).copied().flatten() else { continue };
        let shape = places.shape(target_place);
        if shape.is_slot() {
            written_slot_heads.insert(shape.head.as_str());
        }
        if let Some(src) = copy_source(places, body, *value) {
            sources_of[target_place as usize].push(src);
        }
    }
    if written_slot_heads.is_empty() {
        return FxHashSet::default();
    }

    let mut slots_by_head: FxHashMap<&str, Vec<Place>> = FxHashMap::default();
    for (idx, shape) in places.shapes.iter().enumerate() {
        if shape.is_slot() {
            slots_by_head.entry(shape.head.as_str()).or_default().push(idx as Place);
        }
    }

    let mut tracked = FxHashSet::default();
    let mut worklist = Vec::new();
    for head in &written_slot_heads {
        if let Some(slot_places) = slots_by_head.get(head) {
            for &slot in slot_places {
                for &part in &places.shape(slot).parts {
                    if !places.is_literal(part) && tracked.insert(part) {
                        worklist.push(part);
                    }
                }
            }
        }
    }
    let mut expanded_slot_heads: FxHashSet<&str> = FxHashSet::default();
    while let Some(place) = worklist.pop() {
        let shape = places.shape(place);
        for &part in &shape.parts {
            if !places.is_literal(part) && tracked.insert(part) {
                worklist.push(part);
            }
        }
        if shape.is_slot() && expanded_slot_heads.insert(shape.head.as_str()) {
            if let Some(same_head_slots) = slots_by_head.get(shape.head.as_str()) {
                for &slot in same_head_slots {
                    if tracked.insert(slot) {
                        worklist.push(slot);
                    }
                }
            }
        }
        for &src in &sources_of[place as usize] {
            if !places.is_literal(src) && tracked.insert(src) {
                worklist.push(src);
            }
        }
    }
    tracked
}

fn apply_reaching_alias(
    places: &Places,
    body: &Body,
    stmt: &Stmt,
    tracked: &FxHashSet<Place>,
    tracked_named_through: &[Vec<Place>],
    aliases: &mut AliasState,
) {
    let Stmt::Assign { target, value } = stmt else { return };
    let Some(target_place) = places.by_expr.get(target).copied().flatten() else { return };
    if !tracked.contains(&target_place) {
        return;
    }
    let source = copy_source(places, body, *value).filter(|src| tracked.contains(src));
    aliases.apply_assign(target_place, source, tracked_named_through, places);
}

fn slot_aliases_at(places: &Places, tp: Place, cur: &AliasState) -> Option<SlotAliases> {
    if !places.shape(tp).is_slot() || (cur.same.is_empty() && cur.may_alias.is_empty()) {
        return None;
    }
    let must = cur.must_slot_aliases(tp, places);
    let extra_may: Vec<Place> =
        cur.may_slot_targets(tp, places).into_iter().filter(|a| !must.contains(a)).collect();
    (must.len() > 1 || !extra_may.is_empty()).then_some(SlotAliases { must, extra_may })
}

/// Forward reaching container/index must- and may-aliases per CFG block entry, so backward
/// liveness can strong-kill definite slot aliases and weak-update conditional aliases without
/// tracking unrelated scalar copies.
fn reaching_aliases(
    places: &Places,
    cfg: &ControlFlowGraph,
    body: &Body,
    tracked: &FxHashSet<Place>,
    tracked_named_through: &[Vec<Place>],
) -> FxHashMap<NodeIndex, AliasState> {
    let mut block_in: FxHashMap<NodeIndex, AliasState> = FxHashMap::default();
    if tracked.is_empty() {
        return block_in;
    }
    let mut block_out: FxHashMap<NodeIndex, AliasState> = FxHashMap::default();
    let entry = cfg.start();
    let mut worklist: VecDeque<NodeIndex> = cfg.reverse_postorder().into_iter().collect();
    let mut in_worklist: FxHashSet<NodeIndex> = worklist.iter().copied().collect();
    let max_visits = cfg.vertices().count().max(1).saturating_mul(32);
    let mut visits = 0usize;
    let mut converged = true;

    while let Some(block_idx) = worklist.pop_front() {
        in_worklist.remove(&block_idx);
        visits += 1;
        if visits > max_visits {
            converged = false;
            break;
        }
        let mut state: Option<AliasState> = (entry == Some(block_idx)).then(AliasState::default);
        for (pred_idx, edge) in cfg.incoming_edges(block_idx) {
            if !edge.is_executable() {
                continue;
            }
            if let Some(pred_out) = block_out.get(&pred_idx) {
                match &mut state {
                    Some(merged) => merged.fold_in_place(pred_out),
                    None => state = Some(pred_out.clone()),
                }
            }
        }
        let Some(mut state) = state else { continue };
        block_in.insert(block_idx, state.clone());
        match cfg.vertex(block_idx) {
            Some(CfgVertex::BasicBlock(block)) => {
                for &stmt_id in block.statements() {
                    apply_reaching_alias(
                        places,
                        body,
                        body.stmt_idx(stmt_id.to_idx()),
                        tracked,
                        tracked_named_through,
                        &mut state,
                    );
                }
            }
            Some(CfgVertex::ForHeader(v)) => {
                let targets = places.binding_places(body, v.loop_var);
                if targets.iter().any(|t| tracked.contains(t)) {
                    state.overwrite_direct(&targets, places);
                }
            }
            Some(CfgVertex::ForEachHeader(v)) => {
                let targets = places.binding_places(body, v.loop_var);
                if targets.iter().any(|t| tracked.contains(t)) {
                    state.overwrite_direct(&targets, places);
                }
            }
            _ => {}
        }
        if block_out.get(&block_idx) != Some(&state) {
            block_out.insert(block_idx, state);
            for (succ_idx, edge) in cfg.outgoing_edges(block_idx) {
                if edge.is_executable() && in_worklist.insert(succ_idx) {
                    worklist.push_back(succ_idx);
                }
            }
        }
    }
    if !converged {
        for state in block_in.values_mut() {
            state.same.clear();
        }
    }
    block_in
}

fn push_live_mentioning(
    places: &Places,
    named_through: &[Vec<Place>],
    alias: Place,
    live: &BTreeSet<Place>,
    out: &mut Vec<(Place, Place)>,
) {
    let candidates = &named_through[alias as usize];
    if candidates.len() <= live.len() {
        for &p in candidates {
            if live.contains(&p) {
                out.push((p, alias));
            }
        }
    } else {
        for &p in live {
            if places.mentions(p, alias) {
                out.push((p, alias));
            }
        }
    }
}

impl LivenessCtx<'_> {
    /// Applies a backward assignment update to `live`. When `killed_out` is `Some`, records every
    /// place strong-killed by `target_place` or its definite slot aliases.
    fn apply_backward_assign(
        &self,
        target_place: Place,
        copy_src: Option<Place>,
        slot_entry: Option<&SlotAliases>,
        include_parts: bool,
        mut killed_out: Option<&mut Vec<Place>>,
        live: &mut BTreeSet<Place>,
    ) {
        if live.is_empty() {
            return;
        }
        let insert_renamed = |place: Place, set: &mut BTreeSet<Place>| {
            if include_parts {
                insert_with_parts(self.places, place, set);
            } else {
                set.insert(place);
            }
        };
        let mut strong_affected = Vec::new();
        match slot_entry {
            Some(SlotAliases { must, .. }) => {
                for &alias in must {
                    push_live_mentioning(
                        self.places,
                        self.named_through,
                        alias,
                        live,
                        &mut strong_affected,
                    );
                }
            }
            None => {
                push_live_mentioning(
                    self.places,
                    self.named_through,
                    target_place,
                    live,
                    &mut strong_affected,
                );
            }
        }
        for &(p, _) in &strong_affected {
            if live.remove(&p) {
                if let Some(out) = killed_out.as_deref_mut() {
                    out.push(p);
                }
            }
        }
        let Some(src) = copy_src else { return };
        for (p, alias) in strong_affected {
            if let Some(renamed) = self.places.renamed(p, alias, src) {
                insert_renamed(renamed, live);
            }
        }
        if let Some(SlotAliases { extra_may, .. }) = slot_entry {
            if !extra_may.is_empty() {
                let mut weak_hits = Vec::new();
                for &alias in extra_may {
                    push_live_mentioning(
                        self.places,
                        self.named_through,
                        alias,
                        live,
                        &mut weak_hits,
                    );
                }
                for (p, alias) in weak_hits {
                    if let Some(renamed) = self.places.renamed(p, alias, src) {
                        insert_renamed(renamed, live);
                    }
                }
            }
        }
    }
    fn apply_alias_step(&self, stmt: &Stmt, cur: &mut AliasState) {
        if !self.tracked.is_empty() {
            apply_reaching_alias(
                self.places,
                self.body,
                stmt,
                &self.tracked,
                &self.tracked_named_through,
                cur,
            );
        }
    }

    fn apply_non_block_vertex(
        &self,
        vertex: Option<&CfgVertex>,
        include_non_proving_check: bool,
        include_parts: bool,
        reverse_loop_roots: bool,
        loop_killed: Option<&mut BTreeSet<Place>>,
        set: &mut BTreeSet<Place>,
    ) {
        let retain_loop_var =
            |loop_var, set: &mut BTreeSet<Place>, mut out: Option<&mut BTreeSet<Place>>| {
                let targets = self.places.binding_places(self.body, loop_var);
                set.retain(|&p| {
                    let keep = !self.places.mentions_any(p, &targets);
                    if !keep {
                        if let Some(dst) = out.as_deref_mut() {
                            dst.insert(p);
                        }
                    }
                    keep
                });
            };
        match vertex {
            Some(CfgVertex::ForHeader(v)) => {
                retain_loop_var(v.loop_var, set, loop_killed);
            }
            Some(CfgVertex::ForEachHeader(v)) => {
                retain_loop_var(v.loop_var, set, loop_killed);
            }
            Some(CfgVertex::Conditional(v)) => {
                walk_expr(self.body, v.condition.to_idx(), &mut |expr| {
                    add_call_arg_to_set(
                        self.places,
                        self.calls,
                        expr,
                        include_non_proving_check,
                        include_parts,
                        set,
                    );
                });
            }
            Some(CfgVertex::WhileHeader(v)) => {
                walk_expr(self.body, v.condition.to_idx(), &mut |expr| {
                    add_call_arg_to_set(
                        self.places,
                        self.calls,
                        expr,
                        include_non_proving_check,
                        include_parts,
                        set,
                    );
                });
            }
            Some(CfgVertex::LoopEntry(v)) => {
                let roots = v.roots();
                let visit_root = |root: hir_def::ExprId, set: &mut BTreeSet<Place>| {
                    walk_expr(self.body, root.to_idx(), &mut |expr| {
                        add_call_arg_to_set(
                            self.places,
                            self.calls,
                            expr,
                            include_non_proving_check,
                            include_parts,
                            set,
                        );
                    });
                };
                if reverse_loop_roots {
                    for &root in roots.iter().rev() {
                        visit_root(root, set);
                    }
                } else {
                    for &root in roots {
                        visit_root(root, set);
                    }
                }
            }
            _ => {}
        }
    }

    fn solve_backward_set(
        &self,
        include_non_proving_check: bool,
        include_parts: bool,
        mut loop_defs: Option<&mut FxHashMap<NodeIndex, BTreeSet<Place>>>,
        mut on_block: impl FnMut(NodeIndex, &[StmtId], &mut BTreeSet<Place>),
    ) -> FxHashMap<NodeIndex, BTreeSet<Place>> {
        let mut block_in: FxHashMap<NodeIndex, BTreeSet<Place>> = FxHashMap::default();
        let mut worklist: VecDeque<NodeIndex> =
            self.cfg.postorder_from_exit().into_iter().collect();
        let mut in_worklist: FxHashSet<NodeIndex> = worklist.iter().copied().collect();
        let max_visits = self.cfg.vertices().count().max(1).saturating_mul(64);
        let mut visits = 0usize;

        while let Some(block_idx) = worklist.pop_front() {
            in_worklist.remove(&block_idx);
            visits += 1;
            if visits > max_visits {
                break;
            }
            let mut live = BTreeSet::new();
            for (succ_idx, edge) in self.cfg.outgoing_edges(block_idx) {
                if !edge.is_executable() {
                    continue;
                }
                if let Some(succ_in) = block_in.get(&succ_idx) {
                    live.extend(succ_in.iter().copied());
                }
            }
            match self.cfg.vertex(block_idx) {
                Some(CfgVertex::BasicBlock(block)) => {
                    on_block(block_idx, block.statements(), &mut live);
                }
                other => {
                    let mut killed = BTreeSet::new();
                    self.apply_non_block_vertex(
                        other,
                        include_non_proving_check,
                        include_parts,
                        true,
                        loop_defs.is_some().then_some(&mut killed),
                        &mut live,
                    );
                    if !killed.is_empty() {
                        if let Some(map) = loop_defs.as_deref_mut() {
                            map.entry(block_idx).or_default().extend(killed);
                        }
                    }
                }
            }
            let prev = block_in.entry(block_idx).or_default();
            if *prev != live {
                *prev = live;
                for (pred_idx, edge) in self.cfg.incoming_edges(block_idx) {
                    if edge.is_executable() && in_worklist.insert(pred_idx) {
                        worklist.push_back(pred_idx);
                    }
                }
            }
        }
        block_in
    }

    fn block_slot_aliases_table(
        &self,
        block_idx: NodeIndex,
        stmts: &[StmtId],
    ) -> FxHashMap<usize, SlotAliases> {
        let mut cur = self.aliases_in.get(&block_idx).cloned().unwrap_or_default();
        let mut table = FxHashMap::default();
        for (pos, &sid) in stmts.iter().enumerate() {
            let s = self.body.stmt_idx(sid.to_idx());
            if let Stmt::Assign { target: t, .. } = s {
                if let Some(tp) = self.places.by_expr.get(t).copied().flatten() {
                    if let Some(entry) = slot_aliases_at(self.places, tp, &cur) {
                        table.insert(pos, entry);
                    }
                }
            }
            self.apply_alias_step(s, &mut cur);
        }
        table
    }

    /// Backward CFG pass computing per-block-entry `live_calls` plus the exact address paths
    /// produced by non-copy assignments (`opaque_stmts`) and loop bindings (`loop_headers`) that
    /// flow into an upcoming temp-storage call.
    fn compute_live_calls(&self) -> (FxHashMap<NodeIndex, BTreeSet<Place>>, AddressDefs) {
        let mut opaque_stmts: FxHashMap<StmtId, BTreeSet<Place>> = FxHashMap::default();
        let mut loop_headers: FxHashMap<NodeIndex, BTreeSet<Place>> = FxHashMap::default();
        let calls_in = self.solve_backward_set(
            false,
            false,
            Some(&mut loop_headers),
            |block_idx, stmts, live| {
                let mut slot_table: Option<FxHashMap<usize, SlotAliases>> = None;
                let mut killed = Vec::new();
                for (stmt_pos, &stmt_id) in stmts.iter().enumerate().rev() {
                    if !live.is_empty() {
                        if let Stmt::Assign { target, value } = self.body.stmt_idx(stmt_id.to_idx())
                        {
                            if let Some(target_place) =
                                self.places.by_expr.get(target).copied().flatten()
                            {
                                let copy_src = copy_source(self.places, self.body, *value);
                                let slot_entry = if !self.tracked.is_empty()
                                    && self.places.shape(target_place).is_slot()
                                {
                                    slot_table
                                        .get_or_insert_with(|| {
                                            self.block_slot_aliases_table(block_idx, stmts)
                                        })
                                        .get(&stmt_pos)
                                } else {
                                    None
                                };
                                killed.clear();
                                self.apply_backward_assign(
                                    target_place,
                                    copy_src,
                                    slot_entry,
                                    false,
                                    copy_src.is_none().then_some(&mut killed),
                                    live,
                                );
                                if !killed.is_empty() {
                                    opaque_stmts
                                        .entry(stmt_id)
                                        .or_default()
                                        .extend(killed.iter().copied());
                                }
                            }
                        }
                    }
                    walk_stmt_subexprs(self.body, stmt_id, &mut |expr| {
                        add_call_arg_to_set(self.places, self.calls, expr, false, false, live);
                    });
                }
            },
        );
        (calls_in, AddressDefs { opaque_stmts, loop_headers })
    }

    fn apply_forward_addr_stmt(
        &self,
        addr_defs: &AddressDefs,
        stmt_id: StmtId,
        slot_entry: Option<&SlotAliases>,
        mut copied_nested: Option<&mut Vec<Place>>,
        addrs: &mut BTreeSet<Place>,
    ) {
        walk_stmt_subexprs(self.body, stmt_id, &mut |expr| {
            add_call_arg_to_set(self.places, self.calls, expr, false, false, addrs);
        });
        let Stmt::Assign { target, value } = self.body.stmt_idx(stmt_id.to_idx()) else { return };
        let Some(target_place) = self.places.by_expr.get(target).copied().flatten() else {
            return;
        };
        if self.places.is_literal(target_place) {
            return;
        }
        let copy_src = copy_source(self.places, self.body, *value);
        let is_alloc_or_put =
            matches!(self.calls.get(value), Some(AddressCall::Put(_) | AddressCall::Allocate));
        let opaque_places = addr_defs.opaque_stmts.get(&stmt_id);

        let mut src_hits = Vec::new();
        if !is_alloc_or_put && opaque_places.is_none() && !addrs.is_empty() {
            if let Some(src) = copy_src {
                push_live_mentioning(self.places, self.named_through, src, addrs, &mut src_hits);
            }
        }

        if !addrs.is_empty() {
            let mut killed = Vec::new();
            match slot_entry {
                Some(SlotAliases { must, .. }) => {
                    for &alias in must {
                        push_live_mentioning(
                            self.places,
                            self.named_through,
                            alias,
                            addrs,
                            &mut killed,
                        );
                    }
                }
                None => {
                    push_live_mentioning(
                        self.places,
                        self.named_through,
                        target_place,
                        addrs,
                        &mut killed,
                    );
                }
            }
            for (p, _) in killed {
                addrs.remove(&p);
            }
        }

        if is_alloc_or_put {
            addrs.insert(target_place);
            if let Some(SlotAliases { must, extra_may }) = slot_entry {
                for &alias in must.iter().chain(extra_may.iter()) {
                    addrs.insert(alias);
                }
            }
        }
        if let Some(defined) = opaque_places {
            for &place in defined {
                addrs.insert(place);
                if let Some(SlotAliases { must, extra_may }) = slot_entry {
                    for &src_alias in must {
                        if !self.places.mentions(place, src_alias) {
                            continue;
                        }
                        for &dst_alias in must.iter().chain(extra_may.iter()) {
                            if dst_alias == src_alias {
                                continue;
                            }
                            if let Some(renamed) = self.places.renamed(place, src_alias, dst_alias)
                            {
                                addrs.insert(renamed);
                            }
                        }
                    }
                }
            }
        }
        if !is_alloc_or_put && opaque_places.is_none() {
            if let Some(src) = copy_src {
                let record_nested = copied_nested.is_some()
                    && (self.places.kept.contains(&target_place)
                        || self.places.shape(target_place).is_slot());
                for (p, _) in src_hits {
                    let mut any_renamed = false;
                    if let Some(renamed) = self.places.renamed(p, src, target_place) {
                        addrs.insert(renamed);
                        any_renamed = true;
                    }
                    if let Some(SlotAliases { must, extra_may }) = slot_entry {
                        for &alias in must.iter().chain(extra_may.iter()) {
                            if alias == target_place {
                                continue;
                            }
                            if let Some(renamed) = self.places.renamed(p, src, alias) {
                                addrs.insert(renamed);
                                any_renamed = true;
                            }
                        }
                    }
                    if any_renamed && record_nested && p != src && self.places.shape(p).is_slot() {
                        if let Some(out) = copied_nested.as_deref_mut() {
                            out.push(p);
                        }
                    }
                }
            }
        }
    }

    /// Forward flow-sensitive analysis computing, per CFG block entry, the places that can
    /// currently hold a temp-storage address (seeded from `calls_in[entry]`, `addr_defs`,
    /// and temp-storage operations, with strong kills on overwrites).
    fn reaching_address_places(
        &self,
        calls_in: &FxHashMap<NodeIndex, BTreeSet<Place>>,
        addr_defs: &AddressDefs,
    ) -> FxHashMap<NodeIndex, BTreeSet<Place>> {
        let mut block_in: FxHashMap<NodeIndex, BTreeSet<Place>> = FxHashMap::default();
        let mut block_out: FxHashMap<NodeIndex, BTreeSet<Place>> = FxHashMap::default();
        let entry = self.cfg.start();
        let mut worklist: VecDeque<NodeIndex> = self.cfg.reverse_postorder().into_iter().collect();
        let mut in_worklist: FxHashSet<NodeIndex> = worklist.iter().copied().collect();
        let max_visits = self.cfg.vertices().count().max(1).saturating_mul(32);
        let mut visits = 0usize;

        while let Some(block_idx) = worklist.pop_front() {
            in_worklist.remove(&block_idx);
            visits += 1;
            if visits > max_visits {
                break;
            }
            let mut state: Option<BTreeSet<Place>> = (entry == Some(block_idx))
                .then(|| calls_in.get(&block_idx).cloned().unwrap_or_default());
            for (pred_idx, edge) in self.cfg.incoming_edges(block_idx) {
                if !edge.is_executable() {
                    continue;
                }
                if let Some(pred_out) = block_out.get(&pred_idx) {
                    match &mut state {
                        Some(merged) => merged.extend(pred_out.iter().copied()),
                        None => state = Some(pred_out.clone()),
                    }
                }
            }
            let Some(mut addrs) = state else { continue };
            block_in.insert(block_idx, addrs.clone());
            match self.cfg.vertex(block_idx) {
                Some(CfgVertex::BasicBlock(block)) => {
                    let mut cur_aliases = if self.tracked.is_empty() {
                        AliasState::default()
                    } else {
                        self.aliases_in.get(&block_idx).cloned().unwrap_or_default()
                    };
                    for &stmt_id in block.statements() {
                        let s = self.body.stmt_idx(stmt_id.to_idx());
                        let slot_entry = if self.tracked.is_empty() {
                            None
                        } else if let Stmt::Assign { target: t, .. } = s {
                            self.places
                                .by_expr
                                .get(t)
                                .copied()
                                .flatten()
                                .and_then(|tp| slot_aliases_at(self.places, tp, &cur_aliases))
                        } else {
                            None
                        };
                        self.apply_forward_addr_stmt(
                            addr_defs,
                            stmt_id,
                            slot_entry.as_ref(),
                            None,
                            &mut addrs,
                        );
                        self.apply_alias_step(s, &mut cur_aliases);
                    }
                }
                other => {
                    self.apply_non_block_vertex(other, false, false, false, None, &mut addrs);
                    if let Some(defined) = addr_defs.loop_headers.get(&block_idx) {
                        addrs.extend(defined.iter().copied());
                    }
                }
            }
            if block_out.get(&block_idx) != Some(&addrs) {
                block_out.insert(block_idx, addrs);
                for (succ_idx, edge) in self.cfg.outgoing_edges(block_idx) {
                    if edge.is_executable() && in_worklist.insert(succ_idx) {
                        worklist.push_back(succ_idx);
                    }
                }
            }
        }
        block_in
    }

    fn build_block_forward_info(
        &self,
        block_idx: NodeIndex,
        stmts: &[StmtId],
        addrs_in: &FxHashMap<NodeIndex, BTreeSet<Place>>,
        addr_defs: &AddressDefs,
    ) -> BlockForwardInfo {
        let mut cur_aliases = if self.tracked.is_empty() {
            AliasState::default()
        } else {
            self.aliases_in.get(&block_idx).cloned().unwrap_or_default()
        };
        let mut cur_addrs = addrs_in.get(&block_idx).cloned().unwrap_or_default();
        let mut slot_aliases = FxHashMap::default();
        let mut copied_addr_slots = FxHashMap::default();
        let mut nested = Vec::new();
        for (pos, &sid) in stmts.iter().enumerate() {
            let s = self.body.stmt_idx(sid.to_idx());
            let entry_opt = if self.tracked.is_empty() {
                None
            } else if let Stmt::Assign { target: t, .. } = s {
                self.places
                    .by_expr
                    .get(t)
                    .copied()
                    .flatten()
                    .and_then(|tp| slot_aliases_at(self.places, tp, &cur_aliases))
            } else {
                None
            };
            self.apply_forward_addr_stmt(
                addr_defs,
                sid,
                entry_opt.as_ref(),
                Some(&mut nested),
                &mut cur_addrs,
            );
            if !nested.is_empty() {
                copied_addr_slots.insert(pos, std::mem::take(&mut nested));
            }
            if let Some(entry) = entry_opt {
                slot_aliases.insert(pos, entry);
            }
            self.apply_alias_step(s, &mut cur_aliases);
        }
        BlockForwardInfo { slot_aliases, copied_addr_slots }
    }

    /// Backward CFG pass computing per-block-entry `live_semantic`, using `addrs_in` at container
    /// copies so only nested slots that actually hold an address at that program point are
    /// activated.
    fn compute_live_semantic(
        &self,
        addrs_in: &FxHashMap<NodeIndex, BTreeSet<Place>>,
        addr_defs: &AddressDefs,
    ) -> FxHashMap<NodeIndex, BTreeSet<Place>> {
        self.solve_backward_set(true, true, None, |block_idx, stmts, live| {
            let mut forward_info: Option<BlockForwardInfo> = None;
            for (stmt_pos, &stmt_id) in stmts.iter().enumerate().rev() {
                match self.body.stmt_idx(stmt_id.to_idx()) {
                    Stmt::Assign { target, value } => {
                        if let Some(target_place) =
                            self.places.by_expr.get(target).copied().flatten()
                        {
                            let copy_src = copy_source(self.places, self.body, *value);
                            let target_is_slot = self.places.shape(target_place).is_slot();
                            let target_is_kept = self.places.kept.contains(&target_place);
                            let needs_forward =
                                (!self.tracked.is_empty() && target_is_slot && !live.is_empty())
                                    || ((target_is_kept || target_is_slot) && copy_src.is_some());
                            let info = needs_forward.then(|| {
                                forward_info.get_or_insert_with(|| {
                                    self.build_block_forward_info(
                                        block_idx, stmts, addrs_in, addr_defs,
                                    )
                                })
                            });
                            let slot_entry =
                                info.as_deref().and_then(|i| i.slot_aliases.get(&stmt_pos));
                            self.apply_backward_assign(
                                target_place,
                                copy_src,
                                slot_entry,
                                true,
                                None,
                                live,
                            );
                            if let Some(src) =
                                (target_is_kept || target_is_slot).then_some(copy_src).flatten()
                            {
                                insert_with_parts(self.places, src, live);
                                if let Some(nested_slots) =
                                    info.as_deref().and_then(|i| i.copied_addr_slots.get(&stmt_pos))
                                {
                                    for &nested in nested_slots {
                                        insert_with_parts(self.places, nested, live);
                                    }
                                }
                            }
                            if target_is_slot {
                                insert_proper_parts(self.places, target_place, live);
                            }
                        }
                    }
                    Stmt::Return { value: Some(value) } => {
                        if let Some(Some(place)) = self.places.by_expr.get(value) {
                            insert_with_parts(self.places, *place, live);
                        }
                    }
                    _ => {}
                }
                walk_stmt_subexprs(self.body, stmt_id, &mut |expr| {
                    add_call_arg_to_set(self.places, self.calls, expr, true, true, live);
                });
            }
        })
    }
}

/// Flow-sensitive backward liveness over the CFG computing, per CFG vertex entry, both the places
/// flowing into upcoming temp-storage calls (`calls`) and the broader set of places that can
/// affect future address-analysis operations (`semantic`). Uses forward `reaching_aliases` and
/// flow-sensitive `reaching_address_places` so definite overwrites strong-kill stale values and
/// container copies activate only nested slots that actually carry an address at that point.
pub(super) fn block_liveness(
    places: &Places,
    cfg: &ControlFlowGraph,
    body: &Body,
    calls: &FxHashMap<ExprIdx, AddressCall>,
    named_through: &[Vec<Place>],
) -> FxHashMap<NodeIndex, BlockLiveness> {
    let tracked = container_places(places, body);
    let tracked_named_through: Vec<Vec<Place>> = if tracked.is_empty() {
        Vec::new()
    } else {
        named_through
            .iter()
            .map(|entries| entries.iter().copied().filter(|p| tracked.contains(p)).collect())
            .collect()
    };
    let aliases_in = reaching_aliases(places, cfg, body, &tracked, &tracked_named_through);
    let ctx = LivenessCtx {
        places,
        cfg,
        body,
        calls,
        named_through,
        tracked,
        tracked_named_through,
        aliases_in,
    };
    let (calls_in, addr_defs) = ctx.compute_live_calls();
    let addrs_in = ctx.reaching_address_places(&calls_in, &addr_defs);
    let mut semantic_in = ctx.compute_live_semantic(&addrs_in, &addr_defs);
    let mut result: FxHashMap<NodeIndex, BlockLiveness> = FxHashMap::default();
    for (block_idx, call_set) in calls_in {
        let semantic = semantic_in.remove(&block_idx).unwrap_or_default();
        result.insert(block_idx, BlockLiveness { calls: call_set, semantic });
    }
    for (block_idx, semantic) in semantic_in {
        result.insert(block_idx, BlockLiveness { calls: BTreeSet::new(), semantic });
    }
    result
}
