use std::collections::{BTreeSet, VecDeque};

use cfg::{CfgVertex, ControlFlowGraph};
use hir_def::body::Body;
use hir_def::hir::{Expr, ExprIdx, Stmt};
use hir_def::IdConversion;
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

fn has_renamed_target(
    places: &Places,
    nested: Place,
    src: Place,
    target_place: Place,
    slot_entry: Option<&SlotAliases>,
) -> bool {
    if places.renamed(nested, src, target_place).is_some() {
        return true;
    }
    let Some(SlotAliases { must, extra_may }) = slot_entry else { return false };
    must.iter()
        .chain(extra_may.iter())
        .any(|&alias| alias != target_place && places.renamed(nested, src, alias).is_some())
}

fn apply_backward_assign(
    places: &Places,
    named_through: &[Vec<Place>],
    target_place: Place,
    copy_src: Option<Place>,
    slot_entry: Option<&SlotAliases>,
    include_parts: bool,
    live: &mut BTreeSet<Place>,
) {
    if live.is_empty() {
        return;
    }
    let insert_renamed = |place: Place, set: &mut BTreeSet<Place>| {
        if include_parts {
            insert_with_parts(places, place, set);
        } else {
            set.insert(place);
        }
    };
    let mut strong_affected = Vec::new();
    match slot_entry {
        Some(SlotAliases { must, .. }) => {
            for &alias in must {
                push_live_mentioning(places, named_through, alias, live, &mut strong_affected);
            }
        }
        None => {
            push_live_mentioning(places, named_through, target_place, live, &mut strong_affected);
        }
    }
    for &(p, _) in &strong_affected {
        live.remove(&p);
    }
    let Some(src) = copy_src else { return };
    for (p, alias) in strong_affected {
        if let Some(renamed) = places.renamed(p, alias, src) {
            insert_renamed(renamed, live);
        }
    }
    if let Some(SlotAliases { extra_may, .. }) = slot_entry {
        if !extra_may.is_empty() {
            let mut weak_hits = Vec::new();
            for &alias in extra_may {
                push_live_mentioning(places, named_through, alias, live, &mut weak_hits);
            }
            for (p, alias) in weak_hits {
                if let Some(renamed) = places.renamed(p, alias, src) {
                    insert_renamed(renamed, live);
                }
            }
        }
    }
}

/// Computes, for every container/index part, the slot places built on it that can hold a
/// temp-storage address according to value-copy flow from temp-storage operations (`Read`,
/// `Release`, `Put`, `Allocate`, `Check { proves_address: true }`). Follows only value copies
/// and slot renamings across container/index aliases — never sibling fields on the same object —
/// so copying a container into state or a slot activates only nested address slots, never dead
/// logged-only lookups.
fn address_slots_by_part(
    places: &Places,
    body: &Body,
    calls: &FxHashMap<ExprIdx, AddressCall>,
) -> Vec<Vec<Place>> {
    let mut copy_adj: Vec<Vec<Place>> = vec![Vec::new(); places.shapes.len()];
    let mut seen_edges: FxHashSet<(Place, Place)> = FxHashSet::default();
    let mut address_places: FxHashSet<Place> = FxHashSet::default();
    let mut worklist: Vec<Place> = Vec::new();

    for &call in calls.values() {
        let arg = match call {
            AddressCall::Read(e)
            | AddressCall::Release(e)
            | AddressCall::Put(e)
            | AddressCall::Check { address: e, proves_address: true } => e,
            AddressCall::Allocate | AddressCall::Check { proves_address: false, .. } => continue,
        };
        if let Some(Some(place)) = places.by_expr.get(&arg) {
            if !places.is_literal(*place) && address_places.insert(*place) {
                worklist.push(*place);
            }
        }
    }

    for (_, stmt) in body.stmts_iter() {
        let Stmt::Assign { target, value } = stmt else { continue };
        let Some(target_place) = places.by_expr.get(target).copied().flatten() else { continue };
        if places.is_literal(target_place) {
            continue;
        }
        if matches!(calls.get(value), Some(AddressCall::Put(_) | AddressCall::Allocate))
            && address_places.insert(target_place)
        {
            worklist.push(target_place);
        }
        if let Some(src) = copy_source(places, body, *value) {
            if !places.is_literal(src) && target_place != src {
                let edge =
                    if target_place < src { (target_place, src) } else { (src, target_place) };
                if seen_edges.insert(edge) {
                    copy_adj[target_place as usize].push(src);
                    copy_adj[src as usize].push(target_place);
                }
            }
        }
    }

    let mut proper_parts = Vec::new();
    let mut seen_parts = FxHashSet::default();
    while let Some(place) = worklist.pop() {
        for &neighbor in &copy_adj[place as usize] {
            if address_places.insert(neighbor) {
                worklist.push(neighbor);
            }
        }
        if places.shape(place).is_slot() {
            proper_parts.clear();
            seen_parts.clear();
            proper_parts.extend(&places.shape(place).parts);
            while let Some(part) = proper_parts.pop() {
                if places.is_literal(part) || !seen_parts.insert(part) {
                    continue;
                }
                for &alias in &copy_adj[part as usize] {
                    if let Some(renamed) = places.renamed(place, part, alias) {
                        if !places.is_literal(renamed) && address_places.insert(renamed) {
                            worklist.push(renamed);
                        }
                    }
                }
                proper_parts.extend(&places.shape(part).parts);
            }
        }
    }

    let mut by_part: Vec<Vec<Place>> = vec![Vec::new(); places.shapes.len()];
    for &place in &address_places {
        if !places.shape(place).is_slot() {
            continue;
        }
        proper_parts.clear();
        seen_parts.clear();
        proper_parts.extend(&places.shape(place).parts);
        while let Some(part) = proper_parts.pop() {
            if places.is_literal(part) || !seen_parts.insert(part) {
                continue;
            }
            by_part[part as usize].push(place);
            proper_parts.extend(&places.shape(part).parts);
        }
    }
    by_part
}

/// Flow-sensitive backward liveness over the CFG computing, per CFG vertex entry, both the places
/// flowing into upcoming temp-storage calls (`calls`) and the broader set of places that can
/// affect future address-analysis operations (`semantic`). Uses forward `reaching_aliases` so
/// writes through a definite container alias strong-kill earlier overwritten values while
/// conditional aliases weak-update without pulling in post-call reuses.
pub(super) fn block_liveness(
    places: &Places,
    cfg: &ControlFlowGraph,
    body: &Body,
    calls: &FxHashMap<ExprIdx, AddressCall>,
    named_through: &[Vec<Place>],
) -> FxHashMap<NodeIndex, BlockLiveness> {
    let tracked = container_places(places, body);
    let address_slots_of = address_slots_by_part(places, body, calls);
    let tracked_named_through: Vec<Vec<Place>> = if tracked.is_empty() {
        Vec::new()
    } else {
        named_through
            .iter()
            .map(|entries| entries.iter().copied().filter(|p| tracked.contains(p)).collect())
            .collect()
    };
    let aliases_in = reaching_aliases(places, cfg, body, &tracked, &tracked_named_through);
    let add_call_arg = |expr: ExprIdx, live: &mut BlockLiveness| {
        let (arg, is_call_seed) = match calls.get(&expr).copied() {
            Some(
                AddressCall::Read(e)
                | AddressCall::Release(e)
                | AddressCall::Put(e)
                | AddressCall::Check { address: e, proves_address: true },
            ) => (e, true),
            Some(AddressCall::Check { address: e, proves_address: false }) => (e, false),
            _ => return,
        };
        if let Some(Some(place)) = places.by_expr.get(&arg) {
            if is_call_seed {
                live.calls.insert(*place);
            }
            insert_with_parts(places, *place, &mut live.semantic);
        }
    };
    let add_call_args_in_expr = |root: ExprIdx, live: &mut BlockLiveness| {
        walk_expr(body, root, &mut |expr| add_call_arg(expr, live));
    };

    let mut block_in: FxHashMap<NodeIndex, BlockLiveness> = FxHashMap::default();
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
        let mut live = BlockLiveness::default();
        for (succ_idx, edge) in cfg.outgoing_edges(block_idx) {
            if !edge.is_executable() {
                continue;
            }
            if let Some(succ_in) = block_in.get(&succ_idx) {
                live.calls.extend(succ_in.calls.iter().copied());
                live.semantic.extend(succ_in.semantic.iter().copied());
            }
        }
        match cfg.vertex(block_idx) {
            Some(CfgVertex::BasicBlock(block)) => {
                let stmts = block.statements();
                let mut block_slot_aliases: Option<FxHashMap<usize, SlotAliases>> = None;
                for (stmt_pos, &stmt_id) in stmts.iter().enumerate().rev() {
                    let stmt = body.stmt_idx(stmt_id.to_idx());
                    match stmt {
                        Stmt::Assign { target, value } => {
                            if let Some(target_place) =
                                places.by_expr.get(target).copied().flatten()
                            {
                                let copy_src = copy_source(places, body, *value);
                                let target_is_slot = places.shape(target_place).is_slot();
                                let slot_entry = if !tracked.is_empty()
                                    && target_is_slot
                                    && (!live.calls.is_empty() || !live.semantic.is_empty())
                                {
                                    let table = block_slot_aliases.get_or_insert_with(|| {
                                        let mut cur =
                                            aliases_in.get(&block_idx).cloned().unwrap_or_default();
                                        let mut table = FxHashMap::default();
                                        for (pos, &sid) in stmts.iter().enumerate() {
                                            let s = body.stmt_idx(sid.to_idx());
                                            if let Stmt::Assign { target: t, .. } = s {
                                                if let Some(tp) =
                                                    places.by_expr.get(t).copied().flatten()
                                                {
                                                    if places.shape(tp).is_slot()
                                                        && (!cur.same.is_empty()
                                                            || !cur.may_alias.is_empty())
                                                    {
                                                        let must =
                                                            cur.must_slot_aliases(tp, places);
                                                        let extra_may: Vec<Place> = cur
                                                            .may_slot_targets(tp, places)
                                                            .into_iter()
                                                            .filter(|a| !must.contains(a))
                                                            .collect();
                                                        if must.len() > 1 || !extra_may.is_empty() {
                                                            table.insert(
                                                                pos,
                                                                SlotAliases { must, extra_may },
                                                            );
                                                        }
                                                    }
                                                }
                                            }
                                            apply_reaching_alias(
                                                places,
                                                body,
                                                s,
                                                &tracked,
                                                &tracked_named_through,
                                                &mut cur,
                                            );
                                        }
                                        table
                                    });
                                    table.get(&stmt_pos)
                                } else {
                                    None
                                };
                                apply_backward_assign(
                                    places,
                                    named_through,
                                    target_place,
                                    copy_src,
                                    slot_entry,
                                    false,
                                    &mut live.calls,
                                );
                                apply_backward_assign(
                                    places,
                                    named_through,
                                    target_place,
                                    copy_src,
                                    slot_entry,
                                    true,
                                    &mut live.semantic,
                                );
                                if places.kept.contains(&target_place) || target_is_slot {
                                    if let Some(src) = copy_src {
                                        insert_with_parts(places, src, &mut live.semantic);
                                        for &nested in &address_slots_of[src as usize] {
                                            if has_renamed_target(
                                                places,
                                                nested,
                                                src,
                                                target_place,
                                                slot_entry,
                                            ) {
                                                insert_with_parts(
                                                    places,
                                                    nested,
                                                    &mut live.semantic,
                                                );
                                            }
                                        }
                                    }
                                }
                                if target_is_slot {
                                    insert_proper_parts(places, target_place, &mut live.semantic);
                                }
                            }
                        }
                        Stmt::Return { value: Some(value) } => {
                            if let Some(Some(place)) = places.by_expr.get(value) {
                                insert_with_parts(places, *place, &mut live.semantic);
                            }
                        }
                        _ => {}
                    }
                    walk_stmt_subexprs(body, stmt_id, &mut |expr| {
                        add_call_arg(expr, &mut live);
                    });
                }
            }
            Some(CfgVertex::ForHeader(v)) => {
                let targets = places.binding_places(body, v.loop_var);
                live.calls.retain(|&p| !places.mentions_any(p, &targets));
                live.semantic.retain(|&p| !places.mentions_any(p, &targets));
            }
            Some(CfgVertex::ForEachHeader(v)) => {
                let targets = places.binding_places(body, v.loop_var);
                live.calls.retain(|&p| !places.mentions_any(p, &targets));
                live.semantic.retain(|&p| !places.mentions_any(p, &targets));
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
            for (pred_idx, edge) in cfg.incoming_edges(block_idx) {
                if edge.is_executable() && in_worklist.insert(pred_idx) {
                    worklist.push_back(pred_idx);
                }
            }
        }
    }
    block_in
}
