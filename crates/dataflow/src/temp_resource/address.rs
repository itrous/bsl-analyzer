//! Addresses a body reads data by and has to release: which places hold each address on every
//! path, and which addresses reach the end of the body with nobody left to release them.

mod aliases;
mod places;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use cfg::{CfgEdgeType, ControlFlowGraph};
use hir_def::body::Body;
use hir_def::hir::{BinaryOp, Expr, ExprIdx, Stmt, UnaryOp};
use hir_def::{BindingId, ExprId, IdConversion, StmtId};
use la_arena::RawIdx;
use rustc_hash::FxHashMap;

use self::aliases::{
    compute_must_copies, group_in, must_container_may_index_targets, slot_aliases_with,
    stable_targets, AliasState,
};
use self::places::{local_name, state_name, Place, Places, Shape, EXTERNALLY_OWNED};
use super::{walk_expr, walk_stmt_subexprs};
use crate::{DataflowSolver, Lattice, Transfer};

/// Maximum distinct alias/ownership path alternatives tracked for the global environment or per
/// open read across joined branches before compaction.
const MAX_PATHS: usize = 16;

/// Loop-header visit count after which `DataflowSolver` applies `widen_in_place` to guarantee
/// monotone fixpoint convergence on oscillating loops while leaving normal loops untouched.
const HEADER_WIDENING_THRESHOLD: usize = 32;

/// What a call does with the address in one of its arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressCall {
    /// Reads the data; the address has to be released afterwards.
    Read(ExprIdx),
    /// Releases the address.
    Release(ExprIdx),
    /// Puts data at the given argument: returns the same address when it is a temp-storage address,
    /// or allocates a new address when it is an owner UUID.
    Put(ExprIdx),
    /// Allocates a fresh temp-storage address on every invocation (1-arg Put or Put with a UUID).
    Allocate,
    /// Answers `Истина` only for an address that has something to release. When `proves_address`
    /// is true (e.g. `ЭтоАдресВременногоХранилища`), a true result also proves the argument is a
    /// temp-storage address string rather than an owner UUID.
    Check { address: ExprIdx, proves_address: bool },
}

/// What the names of a body mean.
pub trait AddressProvider {
    fn call(&self, call: ExprIdx) -> Option<AddressCall>;

    /// The name belongs to the module and not to the body, so its value outlives the body.
    fn is_state(&self, name: ExprIdx) -> bool;

    /// `object` is the module's own object and its member outlives the body.
    fn is_state_member(&self, object: ExprIdx, member: &str) -> bool;

    /// The object answers for the addresses in its fields at this expression site.
    fn owns_addresses(&self, object: ExprIdx) -> bool;
}

/// The reads whose address some path leaves without a release and without an owner that
/// outlives the body, in the order of the body. `None` when the analysis did not finish.
pub fn unreleased_reads(
    body: &Body,
    cfg: &ControlFlowGraph,
    provider: &dyn AddressProvider,
) -> Option<Vec<ExprIdx>> {
    let calls: FxHashMap<ExprIdx, AddressCall> = body
        .exprs_iter()
        .filter_map(|(expr, _)| Some((expr.to_idx(), provider.call(expr.to_idx())?)))
        .collect();
    if !calls.values().any(|call| matches!(call, AddressCall::Read(_))) {
        return Some(Vec::new());
    }
    let mut places = Places::new();
    for (expr, _) in body.exprs_iter() {
        places.of_expr(body, provider, &calls, expr.to_idx());
    }
    let syntactic_count = places.shapes.len() as Place;
    places.add_fields_of_copies(body, &calls);
    places.add_kept_wildcards();
    let relevant = places.relevant_places(body, syntactic_count);
    let named_through = places.named_through();
    let compaction = Arc::new(CompactionSets { relevant, kept: places.kept.clone() });
    let transfer = AddressTransfer { calls, places, named_through, provider };
    let mut solver = DataflowSolver::new(Arc::new(cfg.clone()), body.clone(), transfer);
    solver.set_header_widening_threshold(HEADER_WIDENING_THRESHOLD);
    solver.set_bottom_factory(|| Addresses(None));
    solver.set_initial_state(Addresses(Some(AnalysisState::initial(compaction))));
    let result = solver.solve().filter(|result| result.converged())?;
    let Some(Addresses(Some(end))) = result.block_out(cfg.exit()) else {
        return Some(Vec::new());
    };
    Some(
        end.open
            .iter()
            .filter(|(_, states)| states.iter().any(|state| state.kept.is_empty()))
            .map(|(&read, _)| read)
            .collect(),
    )
}

/// The state at a point, `None` where no path leads.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Addresses(Option<AnalysisState>);

/// Static place sets shared read-only across states to guide path compaction.
#[derive(Debug)]
struct CompactionSets {
    relevant: BTreeSet<Place>,
    kept: BTreeSet<Place>,
}

/// Program-point analysis state: a bounded set of alias/ownership environments for starting new
/// reads, plus independent bounded per-read path sets so unrelated conditional reads cannot crowd
/// out another read's owner alternatives.
#[derive(Debug, Clone)]
struct AnalysisState {
    envs: Vec<EnvState>,
    open: BTreeMap<ExprIdx, Vec<ReadState>>,
    checked: Checked,
    compaction: Arc<CompactionSets>,
}

impl PartialEq for AnalysisState {
    fn eq(&self, other: &Self) -> bool {
        self.envs == other.envs && self.open == other.open && self.checked == other.checked
    }
}

impl Eq for AnalysisState {}

impl AnalysisState {
    fn initial(compaction: Arc<CompactionSets>) -> Self {
        Self {
            envs: vec![EnvState::default()],
            open: BTreeMap::new(),
            checked: Checked::default(),
            compaction,
        }
    }
}

/// Facts established by the last evaluated condition on its two outgoing edges.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Checked {
    when_true: Vec<Place>,
    when_false: Vec<Place>,
    known_when_true: Vec<Place>,
    known_when_false: Vec<Place>,
}

/// Alias and ownership environment for one family of reaching paths (independent of open reads).
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
struct EnvState {
    aliases: AliasState,
    owned_places: BTreeSet<Place>,
    known_addresses: BTreeSet<Place>,
}

impl EnvState {
    fn fold_in_place(&mut self, other: &Self) {
        self.aliases.fold_in_place(&other.aliases);
        self.owned_places.retain(|place| other.owned_places.contains(place));
        self.known_addresses.retain(|place| other.known_addresses.contains(place));
    }

    fn dominated_by(&self, other: &Self) -> bool {
        self.aliases.dominated_by(&other.aliases)
            && other.owned_places.is_subset(&self.owned_places)
            && other.known_addresses.is_subset(&self.known_addresses)
    }

    fn overwrite_direct(&mut self, targets: &[Place], places: &Places) {
        let stays = |place: &Place| !places.mentions_any(*place, targets);
        self.aliases.overwrite_direct(targets, places);
        self.owned_places.retain(stays);
        self.known_addresses.retain(stays);
    }

    fn apply_assign(
        &mut self,
        target: Place,
        source: Option<Place>,
        value_owned_field: bool,
        named_through: &[Vec<Place>],
        places: &Places,
    ) {
        let must_targets: Vec<Place> =
            self.aliases.must_slot_aliases(target, places).into_iter().collect();
        if let Some(src) = source {
            if self.aliases.must_aliases(target, places).contains(&src) {
                if value_owned_field {
                    self.owned_places.extend(must_targets);
                }
                return;
            }
        }
        let may_targets = self.aliases.may_slot_targets(target, places);
        let gen_targets = stable_targets(&must_targets, &may_targets, places);
        let must_copies = source
            .map(|src| {
                compute_must_copies(
                    src,
                    &gen_targets,
                    &may_targets,
                    &self.aliases.same,
                    named_through,
                    places,
                )
            })
            .unwrap_or_default();
        let source_is_owned = value_owned_field
            || source.is_some_and(|src| {
                self.aliases.must_aliases(src, places).iter().any(|p| self.owned_places.contains(p))
            });
        let owned_copies: BTreeSet<Place> = must_copies
            .iter()
            .filter(|(from, _)| from.iter().any(|p| self.owned_places.contains(p)))
            .flat_map(|(_, to)| to.iter().copied())
            .collect();
        let known_copies: BTreeSet<Place> = must_copies
            .iter()
            .filter(|(from, _)| from.iter().any(|p| self.known_addresses.contains(p)))
            .flat_map(|(_, to)| to.iter().copied())
            .collect();

        let stays = |place: &Place| !places.mentions_any(*place, &may_targets);
        self.owned_places.retain(stays);
        self.known_addresses.retain(stays);
        if source_is_owned {
            self.owned_places.extend(gen_targets.iter().copied());
        }
        self.owned_places.extend(owned_copies);
        self.known_addresses.extend(known_copies);
        self.aliases.apply_updates(
            source,
            &must_targets,
            &may_targets,
            &must_copies,
            named_through,
            places,
        );
    }
}

/// Tracking state of one open read on one family of reaching paths.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
struct ReadState {
    holders: BTreeSet<Place>,
    kept: BTreeSet<Place>,
    aliases: AliasState,
    known_addresses: BTreeSet<Place>,
}

impl ReadState {
    fn from_env(env: &EnvState, place: Option<Place>, owned_field: bool, places: &Places) -> Self {
        let holders =
            place.map(|place| env.aliases.must_aliases(place, places)).unwrap_or_default();
        let owned = owned_field || holders.iter().any(|p| env.owned_places.contains(p));
        let mut kept: BTreeSet<Place> =
            holders.iter().copied().filter(|p| places.kept.contains(p)).collect();
        if owned {
            kept.insert(EXTERNALLY_OWNED);
        }
        let mut known_addresses = env.known_addresses.clone();
        known_addresses.extend(holders.iter().copied());
        Self { holders, kept, aliases: env.aliases.clone(), known_addresses }
    }

    fn fold_in_place(&mut self, other: &Self) {
        self.holders.retain(|place| other.holders.contains(place));
        self.kept.retain(|place| other.kept.contains(place));
        self.aliases.fold_in_place(&other.aliases);
        self.known_addresses.retain(|place| other.known_addresses.contains(place));
    }

    fn dominated_by(&self, other: &Self) -> bool {
        other.holders.is_subset(&self.holders)
            && other.kept.is_subset(&self.kept)
            && self.aliases.dominated_by(&other.aliases)
            && other.known_addresses.is_subset(&self.known_addresses)
    }

    fn overwrite_direct(&mut self, targets: &[Place], places: &Places) {
        let stays = |place: &Place| !places.mentions_any(*place, targets);
        self.kept = overwrite_kept_set(&self.kept, targets, &self.aliases.same, places);
        self.holders.retain(stays);
        self.known_addresses.retain(stays);
        self.aliases.overwrite_direct(targets, places);
    }

    fn apply_assign(
        mut self,
        target: Place,
        source: Option<Place>,
        named_through: &[Vec<Place>],
        places: &Places,
    ) -> Vec<Self> {
        if let Some(src) = source {
            if self.aliases.must_aliases(target, places).contains(&src) {
                return vec![self];
            }
        }
        let must_targets: Vec<Place> =
            self.aliases.must_slot_aliases(target, places).into_iter().collect();
        let may_targets = self.aliases.may_slot_targets(target, places);
        let gen_targets = stable_targets(&must_targets, &may_targets, places);
        let must_copies = source
            .map(|src| {
                compute_must_copies(
                    src,
                    &gen_targets,
                    &may_targets,
                    &self.aliases.same,
                    named_through,
                    places,
                )
            })
            .unwrap_or_default();
        let new_holders: BTreeSet<Place> = must_copies
            .iter()
            .filter(|(from, _)| !from.is_disjoint(&self.holders))
            .flat_map(|(_, to)| to.iter().copied())
            .collect();
        let mut extra_kept: BTreeSet<Place> = must_copies
            .iter()
            .filter(|(from, _)| !from.is_disjoint(&self.kept) || !from.is_disjoint(&self.holders))
            .flat_map(|(_, to)| to.iter().copied())
            .filter(|p| places.kept.contains(p))
            .collect();
        let known_copies: BTreeSet<Place> = must_copies
            .iter()
            .filter(|(from, _)| from.iter().any(|p| self.known_addresses.contains(p)))
            .flat_map(|(_, to)| to.iter().copied())
            .collect();

        let mut split_kept: Vec<BTreeSet<Place>> = Vec::new();
        if extra_kept.is_empty() {
            if let Some(src) = source {
                let src_aliases = self.aliases.must_aliases(src, places);
                let writes_address =
                    !src_aliases.is_disjoint(&self.kept) || !src_aliases.is_disjoint(&self.holders);
                let self_indexed_kept: Vec<Place> = must_targets
                    .iter()
                    .copied()
                    .filter(|&t| {
                        places.kept.contains(&t) && places.parts_mention_any(t, &may_targets)
                    })
                    .collect();
                if writes_address && !self_indexed_kept.is_empty() {
                    let slot_groups = self_indexed_slot_groups(
                        &self_indexed_kept,
                        &may_targets,
                        &self.aliases,
                        places,
                    );
                    if !slot_groups.is_empty() {
                        split_kept = slot_groups;
                    } else {
                        for t in self_indexed_kept {
                            if let Some(wildcard) = places.degrade_written_target(t, &may_targets) {
                                extra_kept.insert(wildcard);
                            }
                        }
                    }
                }
            }
        }

        let mut updated = overwrite_kept_set(&self.kept, &may_targets, &self.aliases.same, places);
        updated.extend(extra_kept);
        let stays = |place: &Place| !places.mentions_any(*place, &may_targets);
        self.holders.retain(stays);
        self.holders.extend(new_holders);
        self.known_addresses.retain(stays);
        self.known_addresses.extend(known_copies);
        self.aliases.apply_updates(
            source,
            &must_targets,
            &may_targets,
            &must_copies,
            named_through,
            places,
        );

        if split_kept.is_empty() {
            self.kept = updated;
            vec![self]
        } else {
            split_kept
                .into_iter()
                .map(|group| {
                    let mut cloned = self.clone();
                    cloned.kept = updated.clone();
                    cloned.kept.extend(group);
                    cloned
                })
                .collect()
        }
    }
}

/// Computes concrete slot groups for a self-indexed kept write (`Кэш[Кэш[Ключ]] = Адрес`):
/// containers expand strictly through must-aliases (`same`) and indices through pre-assignment
/// may-aliases (`may_alias`) so a may-only container alias is never treated as a standalone owner
/// without the written container, while must-aliased names of each slot stay grouped together.
fn self_indexed_slot_groups(
    self_indexed_kept: &[Place],
    may_targets: &[Place],
    aliases: &AliasState,
    places: &Places,
) -> Vec<BTreeSet<Place>> {
    let mut slot_groups = Vec::new();
    let mut seen = BTreeSet::new();
    for &t in self_indexed_kept {
        for slot in must_container_may_index_targets(t, &aliases.same, &aliases.may_alias, places) {
            if !places.kept.contains(&slot)
                || places.parts_mention_any(slot, may_targets)
                || !seen.insert(slot)
            {
                continue;
            }
            let group: BTreeSet<Place> =
                slot_aliases_with(slot, places, &|p| group_in(&aliases.same, p))
                    .into_iter()
                    .filter(|&p| {
                        places.kept.contains(&p) && !places.parts_mention_any(p, may_targets)
                    })
                    .collect();
            seen.extend(group.iter().copied());
            if !group.is_empty() {
                slot_groups.push(group);
            }
        }
    }
    slot_groups
}

fn overwrite_kept_set(
    prev: &BTreeSet<Place>,
    targets: &[Place],
    same_before: &[BTreeSet<Place>],
    places: &Places,
) -> BTreeSet<Place> {
    let mut next = BTreeSet::new();
    for &place in prev {
        if !places.mentions_any(place, targets) {
            next.insert(place);
            continue;
        }
        let has_surviving_alias = slot_aliases_with(place, places, &|p| group_in(same_before, p))
            .into_iter()
            .any(|alias| {
                alias != place
                    && prev.contains(&alias)
                    && places.kept.contains(&alias)
                    && !places.mentions_any(alias, targets)
            });
        if !has_surviving_alias {
            if let Some(wildcard) = places.degrade_for_index_change(place, targets) {
                next.insert(wildcard);
            }
        }
    }
    next
}

fn collapse_vec<T>(items: &mut Vec<T>, mut fold: impl FnMut(&mut T, &T)) {
    let mut iter = std::mem::take(items).into_iter();
    let Some(mut merged) = iter.next() else { return };
    for item in iter {
        fold(&mut merged, &item);
    }
    items.push(merged);
}

fn normalize_vec<T: Clone + Ord>(items: &mut Vec<T>, dominated_by: impl Fn(&T, &T) -> bool) {
    items.sort();
    items.dedup();
    let entries = std::mem::take(items);
    for (idx, item) in entries.iter().enumerate() {
        let dominated = entries
            .iter()
            .enumerate()
            .any(|(other_idx, other)| other_idx != idx && dominated_by(item, other));
        if !dominated {
            items.push(item.clone());
        }
    }
}

fn relevant_same_key(same: &[BTreeSet<Place>], relevant: &BTreeSet<Place>) -> Vec<BTreeSet<Place>> {
    let mut key: Vec<BTreeSet<Place>> = same
        .iter()
        .filter_map(|group| {
            let projected: BTreeSet<Place> =
                group.iter().copied().filter(|p| relevant.contains(p)).collect();
            (projected.len() > 1).then_some(projected)
        })
        .collect();
    key.sort();
    key
}

fn kept_same_key(same: &[BTreeSet<Place>], compaction: &CompactionSets) -> Vec<BTreeSet<Place>> {
    let mut key: Vec<BTreeSet<Place>> = same
        .iter()
        .filter_map(|group| {
            let projected: BTreeSet<Place> =
                group.iter().copied().filter(|p| compaction.relevant.contains(p)).collect();
            (projected.len() > 1 && projected.iter().any(|p| compaction.kept.contains(p)))
                .then_some(projected)
        })
        .collect();
    key.sort();
    key
}

fn group_and_fold<T: Clone + Ord, K: Ord>(
    items: &mut Vec<T>,
    key_of: impl Fn(&T) -> K,
    mut fold: impl FnMut(&mut T, &T),
    dominated_by: impl Fn(&T, &T) -> bool,
) {
    let mut grouped: BTreeMap<K, T> = BTreeMap::new();
    for item in std::mem::take(items) {
        let key = key_of(&item);
        grouped.entry(key).and_modify(|existing| fold(existing, &item)).or_insert(item);
    }
    *items = grouped.into_values().collect();
    normalize_vec(items, dominated_by);
}

fn greedy_fold_to_limit<T: Clone + Ord, K: Ord>(
    items: &mut Vec<T>,
    cost_of: impl Fn(&T, &T) -> K,
    mut fold: impl FnMut(&mut T, &T),
    dominated_by: impl Fn(&T, &T) -> bool,
) {
    if items.len() > 4 * MAX_PATHS {
        collapse_vec(items, fold);
        return;
    }
    while items.len() > MAX_PATHS {
        let mut best: Option<(K, usize, usize)> = None;
        for i in 0..items.len() {
            for j in (i + 1)..items.len() {
                let cost = cost_of(&items[i], &items[j]);
                if best.as_ref().is_none_or(|(best_cost, _, _)| cost < *best_cost) {
                    best = Some((cost, i, j));
                }
            }
        }
        let Some((_, i, j)) = best else { break };
        let other = items.remove(j);
        fold(&mut items[i], &other);
    }
    normalize_vec(items, dominated_by);
}

fn compact_envs(envs: &mut Vec<EnvState>, compaction: &CompactionSets) {
    normalize_vec(envs, EnvState::dominated_by);
    if envs.len() <= MAX_PATHS {
        return;
    }
    group_and_fold(
        envs,
        |env| relevant_same_key(&env.aliases.same, &compaction.relevant),
        EnvState::fold_in_place,
        EnvState::dominated_by,
    );
    if envs.len() <= MAX_PATHS {
        return;
    }
    group_and_fold(
        envs,
        |env| kept_same_key(&env.aliases.same, compaction),
        EnvState::fold_in_place,
        EnvState::dominated_by,
    );
    if envs.len() <= MAX_PATHS {
        return;
    }
    greedy_fold_to_limit(
        envs,
        |a, b| {
            let (lost_kept, lost_edges) = a.aliases.merge_cost(&b.aliases, &compaction.kept);
            let lost_owned = (a.owned_places.len() + b.owned_places.len())
                .saturating_sub(2 * a.owned_places.intersection(&b.owned_places).count());
            (lost_kept, lost_owned, lost_edges)
        },
        EnvState::fold_in_place,
        EnvState::dominated_by,
    );
}

fn relevant_kept_key(kept: &BTreeSet<Place>, relevant: &BTreeSet<Place>) -> BTreeSet<Place> {
    kept.iter().copied().filter(|p| relevant.contains(p)).collect()
}

fn compact_reads(states: &mut Vec<ReadState>, compaction: &CompactionSets) {
    normalize_vec(states, ReadState::dominated_by);
    if states.len() <= MAX_PATHS {
        return;
    }
    group_and_fold(
        states,
        |state| {
            (
                relevant_kept_key(&state.kept, &compaction.relevant),
                relevant_same_key(&state.aliases.same, &compaction.relevant),
            )
        },
        ReadState::fold_in_place,
        ReadState::dominated_by,
    );
    if states.len() <= MAX_PATHS {
        return;
    }
    group_and_fold(
        states,
        |state| relevant_kept_key(&state.kept, &compaction.relevant),
        ReadState::fold_in_place,
        ReadState::dominated_by,
    );
    if states.len() <= MAX_PATHS {
        return;
    }
    greedy_fold_to_limit(
        states,
        |a, b| {
            let loses_all_kept =
                !a.kept.is_empty() && !b.kept.is_empty() && a.kept.is_disjoint(&b.kept);
            let lost_kept_owners = (a.kept.len() + b.kept.len())
                .saturating_sub(2 * a.kept.intersection(&b.kept).count());
            let (lost_kept_groups, lost_edges) = a.aliases.merge_cost(&b.aliases, &compaction.kept);
            (loses_all_kept, lost_kept_owners, lost_kept_groups, lost_edges)
        },
        ReadState::fold_in_place,
        ReadState::dominated_by,
    );
}

impl Lattice for Addresses {
    fn join(&self, other: &Self) -> Self {
        let mut joined = self.clone();
        joined.join_in_place(other);
        joined
    }

    fn join_in_place(&mut self, other: &Self) {
        match (&mut self.0, &other.0) {
            (Some(ours), Some(theirs)) => {
                ours.envs.extend(theirs.envs.iter().cloned());
                compact_envs(&mut ours.envs, &ours.compaction);
                for (&read, theirs_states) in &theirs.open {
                    ours.open
                        .entry(read)
                        .and_modify(|ours_states| {
                            ours_states.extend(theirs_states.iter().cloned());
                            compact_reads(ours_states, &ours.compaction);
                        })
                        .or_insert_with(|| theirs_states.clone());
                }
                ours.checked = Checked::default();
            }
            (None, Some(theirs)) => self.0 = Some(theirs.clone()),
            (_, None) => {}
        }
    }

    fn widen_in_place(&mut self, old: &Self) {
        self.join_in_place(old);
        if let Some(state) = &mut self.0 {
            collapse_vec(&mut state.envs, EnvState::fold_in_place);
            for states in state.open.values_mut() {
                collapse_vec(states, ReadState::fold_in_place);
            }
        }
    }
}

struct AddressTransfer<'a> {
    calls: FxHashMap<ExprIdx, AddressCall>,
    places: Places,
    /// For every place, the places that mention it, itself included.
    named_through: Vec<Vec<Place>>,
    provider: &'a dyn AddressProvider,
}

impl AddressTransfer<'_> {
    fn place(&self, expr: ExprIdx) -> Option<Place> {
        self.places.by_expr.get(&expr).copied().flatten()
    }

    fn read_place(&self, address: ExprIdx, known_addresses: &BTreeSet<Place>) -> Option<Place> {
        match self.calls.get(&address) {
            Some(AddressCall::Put(inner)) => self
                .place(*inner)
                .filter(|p| known_addresses.contains(p))
                .or_else(|| self.place(address)),
            _ => self.place(address),
        }
    }

    fn is_owned_field(&self, body: &Body, expr: ExprIdx) -> bool {
        matches!(body.expr_idx(expr), Expr::Field { base, .. } if self.provider.owns_addresses(*base))
    }

    fn release_place(open: &mut BTreeMap<ExprIdx, Vec<ReadState>>, place: Place) {
        open.retain(|_, states| {
            states.retain(|state| !state.holders.contains(&place));
            !states.is_empty()
        });
    }

    fn evaluate(&self, body: &Body, call: ExprIdx, analysis: &mut AnalysisState) {
        match self.calls.get(&call) {
            Some(AddressCall::Read(address)) => {
                let owned = self.is_owned_field(body, *address);
                for states in analysis.open.values_mut() {
                    for read_state in states.iter_mut() {
                        if let Some(place) = self.read_place(*address, &read_state.known_addresses)
                        {
                            let aliases = read_state.aliases.must_aliases(place, &self.places);
                            read_state.known_addresses.extend(aliases);
                        }
                    }
                    compact_reads(states, &analysis.compaction);
                }
                let mut created = Vec::with_capacity(analysis.envs.len());
                for env in &mut analysis.envs {
                    let place = self.read_place(*address, &env.known_addresses);
                    let read_state = ReadState::from_env(env, place, owned, &self.places);
                    env.known_addresses.extend(read_state.holders.iter().copied());
                    created.push(read_state);
                }
                compact_envs(&mut analysis.envs, &analysis.compaction);
                // A read repeated by a loop before its release answers for the earlier address too.
                let entry = analysis.open.entry(call).or_default();
                entry.extend(created);
                compact_reads(entry, &analysis.compaction);
            }
            Some(AddressCall::Release(address)) => {
                let direct = self.place(*address);
                let is_put = matches!(self.calls.get(address), Some(AddressCall::Put(_)));
                let put_inner = match self.calls.get(address) {
                    Some(AddressCall::Put(inner)) => self.place(*inner),
                    _ => None,
                };
                if let Some(place) = direct {
                    Self::release_place(&mut analysis.open, place);
                    if !is_put {
                        for env in &mut analysis.envs {
                            let aliases = env.aliases.must_aliases(place, &self.places);
                            env.known_addresses.extend(aliases);
                        }
                        compact_envs(&mut analysis.envs, &analysis.compaction);
                        for states in analysis.open.values_mut() {
                            for read_state in states.iter_mut() {
                                let aliases = read_state.aliases.must_aliases(place, &self.places);
                                read_state.known_addresses.extend(aliases);
                            }
                            compact_reads(states, &analysis.compaction);
                        }
                    }
                }
                if let Some(place) = put_inner {
                    Self::release_place(&mut analysis.open, place);
                }
            }
            Some(AddressCall::Put(_) | AddressCall::Allocate | AddressCall::Check { .. })
            | None => {}
        }
    }

    fn assign(&self, body: &Body, target: ExprIdx, value: ExprIdx, analysis: &mut AnalysisState) {
        let Some(target) = self.place(target) else { return };
        let value_owned_field = self.is_owned_field(body, value);
        let (put_address, plain_source) = match self.calls.get(&value) {
            Some(AddressCall::Put(address)) => (self.place(*address), None),
            Some(AddressCall::Allocate) => (None, None),
            _ => {
                let src = match body.expr_idx(value) {
                    Expr::Path(_) | Expr::Field { .. } | Expr::Index { .. } => self.place(value),
                    _ => None,
                };
                (None, src)
            }
        };
        let put_known_globally = put_address.is_some_and(|addr| {
            !analysis.envs.is_empty()
                && analysis.envs.iter().all(|env| env.known_addresses.contains(&addr))
        });

        for states in analysis.open.values_mut() {
            let mut next = Vec::with_capacity(states.len());
            for state in std::mem::take(states) {
                let read_source = plain_source.or_else(|| {
                    put_address.filter(|addr| {
                        put_known_globally
                            || state.known_addresses.contains(addr)
                            || state.holders.contains(addr)
                    })
                });
                next.extend(state.apply_assign(
                    target,
                    read_source,
                    &self.named_through,
                    &self.places,
                ));
            }
            compact_reads(&mut next, &analysis.compaction);
            *states = next;
        }

        for env in &mut analysis.envs {
            let env_source = plain_source
                .or_else(|| put_address.filter(|addr| env.known_addresses.contains(addr)));
            env.apply_assign(
                target,
                env_source,
                value_owned_field,
                &self.named_through,
                &self.places,
            );
        }
        compact_envs(&mut analysis.envs, &analysis.compaction);
    }

    fn checked(&self, body: &Body, condition: ExprIdx) -> Checked {
        if let Some(&AddressCall::Check { address, proves_address }) = self.calls.get(&condition) {
            let places: Vec<Place> = self.place(address).into_iter().collect();
            return Checked {
                when_false: places.clone(),
                when_true: Vec::new(),
                known_when_true: if proves_address { places } else { Vec::new() },
                known_when_false: Vec::new(),
            };
        }
        match body.expr_idx(condition) {
            Expr::UnaryOp { expr, op: UnaryOp::Not } => {
                let Checked { when_true, when_false, known_when_true, known_when_false } =
                    self.checked(body, *expr);
                Checked {
                    when_true: when_false,
                    when_false: when_true,
                    known_when_true: known_when_false,
                    known_when_false: known_when_true,
                }
            }
            Expr::BinaryOp { lhs, rhs, op: BinaryOp::And } => {
                let (mut left, right) = (self.checked(body, *lhs), self.checked(body, *rhs));
                left.when_true.extend(right.when_true);
                left.known_when_true.extend(right.known_when_true);
                Checked {
                    when_true: left.when_true,
                    when_false: Vec::new(),
                    known_when_true: left.known_when_true,
                    known_when_false: Vec::new(),
                }
            }
            Expr::BinaryOp { lhs, rhs, op: BinaryOp::Or } => {
                let (mut left, right) = (self.checked(body, *lhs), self.checked(body, *rhs));
                left.when_false.extend(right.when_false);
                left.known_when_false.extend(right.known_when_false);
                Checked {
                    when_true: Vec::new(),
                    when_false: left.when_false,
                    known_when_true: Vec::new(),
                    known_when_false: left.known_when_false,
                }
            }
            _ => Checked::default(),
        }
    }
}

impl Transfer<Addresses> for AddressTransfer<'_> {
    fn transfer_stmt(&self, stmt_id: RawIdx, state: &Addresses, body: &Body) -> Addresses {
        let mut next = state.clone();
        let Some(analysis) = &mut next.0 else { return next };
        let stmt = StmtId::from_raw(stmt_id);
        walk_stmt_subexprs(body, stmt, &mut |expr| self.evaluate(body, expr, analysis));
        match body.stmt(stmt) {
            Stmt::Assign { target, value } => self.assign(body, *target, *value, analysis),
            // The caller answers for an address it receives.
            Stmt::Return { value: Some(value) } => {
                if let Some(place) = self.place(*value) {
                    Self::release_place(&mut analysis.open, place);
                }
                if let Some(AddressCall::Put(address)) = self.calls.get(value) {
                    if let Some(place) = self.place(*address) {
                        Self::release_place(&mut analysis.open, place);
                    }
                }
            }
            _ => {}
        }
        next
    }

    fn transfer_expr(&self, expr_id: ExprId, state: &Addresses, body: &Body) -> Addresses {
        let mut next = state.clone();
        if let Some(analysis) = &mut next.0 {
            walk_expr(body, expr_id.to_idx(), &mut |expr| self.evaluate(body, expr, analysis));
            analysis.checked = self.checked(body, expr_id.to_idx());
        }
        next
    }

    fn transfer_edge(&self, edge_kind: CfgEdgeType, state: &Addresses) -> Addresses {
        if !edge_kind.is_executable() {
            return Addresses(None);
        }
        let mut next = state.clone();
        if let Some(analysis) = &mut next.0 {
            let checked = std::mem::take(&mut analysis.checked);
            let (known_places, nothing_to_release) = match edge_kind {
                CfgEdgeType::TrueBranch => (checked.known_when_true, checked.when_true),
                CfgEdgeType::FalseBranch => (checked.known_when_false, checked.when_false),
                _ => (Vec::new(), Vec::new()),
            };
            if !known_places.is_empty() {
                for env in &mut analysis.envs {
                    for &place in &known_places {
                        let aliases = env.aliases.must_aliases(place, &self.places);
                        env.known_addresses.extend(aliases);
                    }
                }
                compact_envs(&mut analysis.envs, &analysis.compaction);
                for states in analysis.open.values_mut() {
                    for read_state in states.iter_mut() {
                        for &place in &known_places {
                            let aliases = read_state.aliases.must_aliases(place, &self.places);
                            read_state.known_addresses.extend(aliases);
                        }
                    }
                    compact_reads(states, &analysis.compaction);
                }
            }
            for place in nothing_to_release {
                Self::release_place(&mut analysis.open, place);
            }
        }
        next
    }

    fn transfer_loop_var_bind(&self, loop_var: BindingId, state: &mut Addresses, body: &Body) {
        let Some(analysis) = &mut state.0 else { return };
        let name = body.binding(loop_var).name.as_str();
        let targets: Vec<_> = [local_name(name), state_name(name)]
            .into_iter()
            .filter_map(|head| self.places.numbers.get(&Shape { head, parts: Vec::new() }))
            .copied()
            .collect();
        for env in &mut analysis.envs {
            env.overwrite_direct(&targets, &self.places);
        }
        compact_envs(&mut analysis.envs, &analysis.compaction);
        for states in analysis.open.values_mut() {
            for read_state in states.iter_mut() {
                read_state.overwrite_direct(&targets, &self.places);
            }
            compact_reads(states, &analysis.compaction);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cfg::CfgBuilder;
    use hir_def::body::lower_method;
    use hir_def::hir::Expr;
    use syntax::SyntaxKind;

    struct ReadOnlyProvider<'a>(&'a Body);

    impl AddressProvider for ReadOnlyProvider<'_> {
        fn call(&self, call: ExprIdx) -> Option<AddressCall> {
            let Expr::Call { callee, args } = self.0.expr_idx(call) else { return None };
            let Expr::Path(name) = self.0.expr_idx(*callee) else { return None };
            if stdx::case::eq_ignore_case(name.as_str(), "ПолучитьИзВременногоХранилища")
            {
                args.first().copied().map(AddressCall::Read)
            } else {
                None
            }
        }

        fn is_state(&self, _name: ExprIdx) -> bool {
            false
        }

        fn is_state_member(&self, _object: ExprIdx, _member: &str) -> bool {
            false
        }

        fn owns_addresses(&self, _object: ExprIdx) -> bool {
            false
        }
    }

    #[test]
    fn non_convergent_solver_returns_none() {
        let branches = "Если Флаг Тогда\nСообщить(1);\nКонецЕсли;\n".repeat(7000);
        let source = format!(
            "Процедура Т(Адрес, Флаг)\nД = ПолучитьИзВременногоХранилища(Адрес);\n{branches}КонецПроцедуры"
        );
        let parse = parser::parse(&source);
        let proc_node = parse
            .syntax_node()
            .descendants()
            .find(|n| n.kind() == SyntaxKind::PROCEDURE_DEF)
            .expect("procedure node");
        let lowered = lower_method(&proc_node, false);
        let cfg =
            CfgBuilder::new().build_graph_from_hir(lowered.body.body_stmts_typed(), &lowered.body);
        let provider = ReadOnlyProvider(&lowered.body);
        assert!(unreleased_reads(&lowered.body, &cfg, &provider).is_none());
    }
}
