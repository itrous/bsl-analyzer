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
    apply_may_alias_updates, apply_same_updates, compute_must_copies, container_aliases_with,
    group_in, intersect_same, may_group_in, must_container_may_index_targets, slot_aliases_with,
    stable_targets, sync_same_into_may, AliasSet,
};
use self::places::{local_name, state_name, Place, Places, Shape, EXTERNALLY_OWNED};
use super::{walk_expr, walk_stmt_subexprs};
use crate::{DataflowSolver, Lattice, Transfer};

/// Maximum distinct path states tracked across joined branches before compaction.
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
    places.add_fields_of_copies(body, &calls);
    let kept_wildcards = Arc::new(places.add_kept_wildcards());
    let named_through = places.named_through();
    let transfer = AddressTransfer { calls, places, named_through, provider };
    let mut solver = DataflowSolver::new(Arc::new(cfg.clone()), body.clone(), transfer);
    solver.set_header_widening_threshold(HEADER_WIDENING_THRESHOLD);
    solver.set_bottom_factory(|| Addresses(None));
    solver.set_initial_state(Addresses(Some(PathSet::initial(kept_wildcards))));
    let result = solver.solve().filter(|result| result.converged())?;
    let Some(Addresses(Some(end))) = result.block_out(cfg.exit()) else {
        return Some(Vec::new());
    };
    let mut leaked = BTreeSet::new();
    for path in &end.paths {
        for (&read, state) in &path.open {
            if state.kept.is_empty() {
                leaked.insert(read);
            }
        }
    }
    Some(leaked.into_iter().collect())
}

/// The state at a point, `None` where no path leads.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Addresses(Option<PathSet>);

/// Map from each kept indexed place `container[idx]` to its covering wildcard `container[*]`.
type WildcardMap = BTreeMap<Place, Place>;

/// Bounded disjunction of path states reaching a program point, plus the last condition's facts.
#[derive(Debug, Clone)]
struct PathSet {
    paths: Vec<PathState>,
    checked: Checked,
    kept_wildcards: Arc<WildcardMap>,
}

impl PartialEq for PathSet {
    fn eq(&self, other: &Self) -> bool {
        self.paths == other.paths && self.checked == other.checked
    }
}

impl Eq for PathSet {}

impl PathSet {
    fn initial(kept_wildcards: Arc<WildcardMap>) -> Self {
        Self { paths: vec![PathState::default()], checked: Checked::default(), kept_wildcards }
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

/// Tracking state of one open read on a single path family.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
struct OpenRead {
    /// Places holding this read's exact address on every path in this family.
    holders: BTreeSet<Place>,
    /// Kept places (module/form/object state or `EXTERNALLY_OWNED`) holding this read's address on
    /// every path in this family.
    kept: BTreeSet<Place>,
}

impl OpenRead {
    fn fold_in_place(&mut self, other: &Self, wildcards: &WildcardMap) {
        self.holders.retain(|place| other.holders.contains(place));
        let mut next = BTreeSet::new();
        for &place in &self.kept {
            if other.kept.contains(&place) {
                next.insert(place);
            } else if let Some(&wildcard) = wildcards.get(&place) {
                if other.kept.contains(&wildcard) {
                    next.insert(wildcard);
                }
            }
        }
        for &place in &other.kept {
            if let Some(&wildcard) = wildcards.get(&place) {
                if self.kept.contains(&wildcard) {
                    next.insert(wildcard);
                }
            }
        }
        self.kept = next;
    }
}

/// Alias, ownership, and open-read state for one family of reaching paths. Exact until overflow
/// compaction or loop-header widening folds multiple families into one summary state.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
struct PathState {
    /// Places that hold one value on every path in this family (must-aliases), two or more per set.
    same: Vec<BTreeSet<Place>>,
    /// Symmetric pairs `(a, b)` with `a < b` holding the same value on some path in this family.
    may_alias: AliasSet,
    /// Unreleased reads open on this path family.
    open: BTreeMap<ExprIdx, OpenRead>,
    /// Places holding an address owned by an external platform object on every path in this family.
    owned_places: BTreeSet<Place>,
    /// Places proven to hold a temp-storage address string (not an owner UUID) on every path.
    known_addresses: BTreeSet<Place>,
}

impl PathState {
    fn must_aliases(&self, place: Place, places: &Places) -> BTreeSet<Place> {
        container_aliases_with(place, places, &|p| group_in(&self.same, p))
    }

    fn must_slot_aliases(&self, place: Place, places: &Places) -> BTreeSet<Place> {
        slot_aliases_with(place, places, &|p| group_in(&self.same, p))
    }

    fn fold_in_place(&mut self, other: &Self, wildcards: &WildcardMap) {
        intersect_same(&mut self.same, &other.same);
        self.may_alias.extend(other.may_alias.iter().copied());
        self.owned_places.retain(|place| other.owned_places.contains(place));
        self.known_addresses.retain(|place| other.known_addresses.contains(place));
        for (&read, theirs) in &other.open {
            self.open
                .entry(read)
                .and_modify(|ours| ours.fold_in_place(theirs, wildcards))
                .or_insert_with(|| theirs.clone());
        }
    }

    fn dominated_by(&self, other: &Self) -> bool {
        other.same == self.same
            && self.may_alias.is_subset(&other.may_alias)
            && other.owned_places.is_subset(&self.owned_places)
            && other.known_addresses.is_subset(&self.known_addresses)
            && self.open.iter().all(|(read, ours)| {
                other.open.get(read).is_some_and(|theirs| {
                    theirs.holders.is_subset(&ours.holders) && theirs.kept.is_subset(&ours.kept)
                })
            })
    }

    fn read(
        mut self,
        call: ExprIdx,
        place: Option<Place>,
        owned_field: bool,
        places: &Places,
    ) -> Vec<Self> {
        let holders = place.map(|place| self.must_aliases(place, places)).unwrap_or_default();
        self.known_addresses.extend(holders.iter().copied());
        let owned = owned_field || holders.iter().any(|p| self.owned_places.contains(p));
        let mut kept: BTreeSet<Place> =
            holders.iter().copied().filter(|p| places.kept.contains(p)).collect();
        if owned {
            kept.insert(EXTERNALLY_OWNED);
        }
        let entry = OpenRead { holders, kept };
        // A read repeated by a loop before its release answers for the earlier address too, so
        // keep a branch tracking the earlier instance alongside the fresh read.
        if let Some(earlier) = self.open.get(&call) {
            if *earlier != entry {
                let mut current = self.clone();
                current.open.insert(call, entry);
                return vec![self, current];
            }
        }
        self.open.insert(call, entry);
        vec![self]
    }

    fn release(&mut self, place: Place) {
        self.open.retain(|_, state| !state.holders.contains(&place));
    }

    /// Strong overwrite of bare variables (such as a loop variable binding).
    fn overwrite_direct(&mut self, targets: &[Place], places: &Places) {
        let stays = |place: &Place| !places.mentions_any(*place, targets);
        for state in self.open.values_mut() {
            state.kept = overwrite_kept_set(&state.kept, targets, &self.same, places);
            state.holders.retain(stays);
        }
        apply_same_updates(&mut self.same, targets, &[], places);
        self.may_alias.retain(|&(a, b)| stays(&a) && stays(&b));
        self.owned_places.retain(stays);
        self.known_addresses.retain(stays);
    }

    fn apply_assign(
        mut self,
        target: Place,
        global_source: Option<Place>,
        put_address: Option<Place>,
        value_owned_field: bool,
        named_through: &[Vec<Place>],
        places: &Places,
    ) -> Vec<Self> {
        let must_targets: Vec<Place> = self.must_slot_aliases(target, places).into_iter().collect();
        if let Some(src) = global_source {
            if self.must_aliases(target, places).contains(&src) {
                if value_owned_field {
                    self.owned_places.extend(must_targets);
                }
                return vec![self];
            }
        }
        let may_targets: Vec<Place> =
            slot_aliases_with(target, places, &|p| may_group_in(&self.may_alias, p))
                .into_iter()
                .collect();
        let gen_targets = stable_targets(&must_targets, &may_targets, places);
        let must_copies = global_source
            .map(|src| {
                compute_must_copies(
                    src,
                    &gen_targets,
                    &may_targets,
                    &self.same,
                    named_through,
                    places,
                )
            })
            .unwrap_or_default();

        let source_group = global_source.map(|src| self.must_aliases(src, places));
        let source_is_owned = value_owned_field
            || source_group
                .as_ref()
                .is_some_and(|group| group.iter().any(|p| self.owned_places.contains(p)));
        let source_is_known = source_group
            .as_ref()
            .is_some_and(|group| group.iter().any(|p| self.known_addresses.contains(p)));

        let self_indexed_kept: Vec<Place> = must_targets
            .iter()
            .copied()
            .filter(|&t| places.kept.contains(&t) && places.parts_mention_any(t, &may_targets))
            .collect();
        let mut split_groups: Option<Vec<BTreeSet<Place>>> = None;
        let mut split_reads: Vec<ExprIdx> = Vec::new();
        let mut fallback_wildcards: Option<BTreeSet<Place>> = None;

        for (&read, state) in &mut self.open {
            let read_source =
                global_source.or_else(|| put_address.filter(|addr| state.holders.contains(addr)));
            let read_copies;
            let copies = if read_source == global_source {
                &must_copies
            } else {
                read_copies = read_source
                    .map(|src| {
                        compute_must_copies(
                            src,
                            &gen_targets,
                            &may_targets,
                            &self.same,
                            named_through,
                            places,
                        )
                    })
                    .unwrap_or_default();
                &read_copies
            };
            let new_holders: BTreeSet<Place> = copies
                .iter()
                .filter(|(from, _)| !from.is_disjoint(&state.holders))
                .flat_map(|(_, to)| to.iter().copied())
                .collect();
            let mut extra_kept: BTreeSet<Place> = copies
                .iter()
                .filter(|(from, _)| {
                    !from.is_disjoint(&state.kept) || !from.is_disjoint(&state.holders)
                })
                .flat_map(|(_, to)| to.iter().copied())
                .filter(|p| places.kept.contains(p))
                .collect();

            if extra_kept.is_empty() && !self_indexed_kept.is_empty() {
                if let Some(src) = read_source {
                    let src_aliases = if read_source == global_source {
                        source_group.as_ref().expect("global_source present").clone()
                    } else {
                        container_aliases_with(src, places, &|p| group_in(&self.same, p))
                    };
                    let writes_address = !src_aliases.is_disjoint(&state.kept)
                        || !src_aliases.is_disjoint(&state.holders);
                    if writes_address {
                        let groups = split_groups.get_or_insert_with(|| {
                            self_indexed_slot_groups(
                                &self_indexed_kept,
                                &may_targets,
                                &self.same,
                                &self.may_alias,
                                places,
                            )
                        });
                        if !groups.is_empty() {
                            split_reads.push(read);
                        } else {
                            let wildcards = fallback_wildcards.get_or_insert_with(|| {
                                self_indexed_kept
                                    .iter()
                                    .filter_map(|&t| places.degrade_written_target(t, &may_targets))
                                    .collect()
                            });
                            extra_kept.extend(wildcards.iter().copied());
                        }
                    }
                }
            }

            state.kept = overwrite_kept_set(&state.kept, &may_targets, &self.same, places);
            state.kept.extend(extra_kept);
            state.holders.retain(|place| !places.mentions_any(*place, &may_targets));
            state.holders.extend(new_holders);
        }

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

        let may_source = global_source.or_else(|| {
            put_address.filter(|addr| self.open.values().any(|s| s.holders.contains(addr)))
        });
        apply_may_alias_updates(
            &mut self.may_alias,
            &self.same,
            target,
            may_source,
            &must_targets,
            named_through,
            places,
        );
        let stays = |place: &Place| !places.mentions_any(*place, &may_targets);
        self.owned_places.retain(stays);
        self.known_addresses.retain(stays);
        if source_is_owned {
            self.owned_places.extend(gen_targets.iter().copied());
        }
        self.owned_places.extend(owned_copies);
        if source_is_known {
            self.known_addresses.extend(gen_targets.iter().copied());
        }
        self.known_addresses.extend(known_copies);
        apply_same_updates(&mut self.same, &may_targets, &must_copies, places);
        sync_same_into_may(&self.same, &mut self.may_alias);

        if split_reads.is_empty() {
            return vec![self];
        }
        let groups = split_groups.unwrap_or_default();
        groups
            .into_iter()
            .map(|group| {
                let mut cloned = self.clone();
                for &read in &split_reads {
                    if let Some(state) = cloned.open.get_mut(&read) {
                        state.kept.extend(group.iter().copied());
                    }
                }
                cloned
            })
            .collect()
    }
}

/// Computes concrete slot groups for a self-indexed kept write (`Кэш[Кэш[Ключ]] = Адрес`):
/// containers expand strictly through must-aliases (`same`) and indices through pre-assignment
/// may-aliases (`may_alias`) so a may-only container alias is never treated as a standalone owner
/// without the written container, while must-aliased names of each slot stay grouped together.
fn self_indexed_slot_groups(
    self_indexed_kept: &[Place],
    may_targets: &[Place],
    same: &[BTreeSet<Place>],
    may_alias: &AliasSet,
    places: &Places,
) -> Vec<BTreeSet<Place>> {
    let mut slot_groups = Vec::new();
    let mut seen = BTreeSet::new();
    for &t in self_indexed_kept {
        for slot in must_container_may_index_targets(t, same, may_alias, places) {
            if !places.kept.contains(&slot)
                || places.parts_mention_any(slot, may_targets)
                || !seen.insert(slot)
            {
                continue;
            }
            let group: BTreeSet<Place> = slot_aliases_with(slot, places, &|p| group_in(same, p))
                .into_iter()
                .filter(|&p| places.kept.contains(&p) && !places.parts_mention_any(p, may_targets))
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

fn collapse_to_single_path(paths: &mut Vec<PathState>, wildcards: &WildcardMap) {
    let mut iter = std::mem::take(paths).into_iter();
    let Some(mut merged) = iter.next() else { return };
    for path in iter {
        merged.fold_in_place(&path, wildcards);
    }
    paths.push(merged);
}

fn normalize_paths(paths: &mut Vec<PathState>) {
    paths.sort();
    paths.dedup();
    let entries = std::mem::take(paths);
    for (idx, path) in entries.iter().enumerate() {
        let dominated = entries
            .iter()
            .enumerate()
            .any(|(other_idx, other)| other_idx != idx && path.dominated_by(other));
        if !dominated {
            paths.push(path.clone());
        }
    }
}

fn compact_paths(paths: &mut Vec<PathState>, wildcards: &WildcardMap) {
    normalize_paths(paths);
    if paths.len() <= MAX_PATHS {
        return;
    }
    let mut by_kept: BTreeMap<BTreeMap<ExprIdx, BTreeSet<Place>>, PathState> = BTreeMap::new();
    for path in std::mem::take(paths) {
        let key: BTreeMap<ExprIdx, BTreeSet<Place>> =
            path.open.iter().map(|(&read, state)| (read, state.kept.clone())).collect();
        by_kept
            .entry(key)
            .and_modify(|existing| existing.fold_in_place(&path, wildcards))
            .or_insert(path);
    }
    *paths = by_kept.into_values().collect();
    normalize_paths(paths);
    if paths.len() <= MAX_PATHS {
        return;
    }
    collapse_to_single_path(paths, wildcards);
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
                ours.paths.extend(theirs.paths.iter().cloned());
                compact_paths(&mut ours.paths, &ours.kept_wildcards);
                ours.checked = Checked::default();
            }
            (None, Some(theirs)) => self.0 = Some(theirs.clone()),
            (_, None) => {}
        }
    }

    fn widen_in_place(&mut self, old: &Self) {
        self.join_in_place(old);
        if let Some(set) = &mut self.0 {
            collapse_to_single_path(&mut set.paths, &set.kept_wildcards);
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

    fn is_owned_field(&self, body: &Body, expr: ExprIdx) -> bool {
        matches!(body.expr_idx(expr), Expr::Field { base, .. } if self.provider.owns_addresses(*base))
    }

    fn evaluate(&self, body: &Body, call: ExprIdx, set: &mut PathSet) {
        match self.calls.get(&call) {
            Some(AddressCall::Read(address)) => {
                let owned = self.is_owned_field(body, *address);
                let mut next = Vec::with_capacity(set.paths.len());
                for path in std::mem::take(&mut set.paths) {
                    let place = match self.calls.get(address) {
                        Some(AddressCall::Put(inner)) => self
                            .place(*inner)
                            .filter(|p| path.known_addresses.contains(p))
                            .or_else(|| self.place(*address)),
                        _ => self.place(*address),
                    };
                    next.extend(path.read(call, place, owned, &self.places));
                }
                compact_paths(&mut next, &set.kept_wildcards);
                set.paths = next;
            }
            Some(AddressCall::Release(address)) => {
                let direct = self.place(*address);
                let is_put = matches!(self.calls.get(address), Some(AddressCall::Put(_)));
                let put_inner = match self.calls.get(address) {
                    Some(AddressCall::Put(inner)) => self.place(*inner),
                    _ => None,
                };
                for path in &mut set.paths {
                    if let Some(place) = direct {
                        path.release(place);
                        if !is_put {
                            let aliases = path.must_aliases(place, &self.places);
                            path.known_addresses.extend(aliases);
                        }
                    }
                    if let Some(place) = put_inner {
                        path.release(place);
                    }
                }
                compact_paths(&mut set.paths, &set.kept_wildcards);
            }
            Some(AddressCall::Put(_) | AddressCall::Allocate | AddressCall::Check { .. })
            | None => {}
        }
    }

    fn assign(&self, body: &Body, target: ExprIdx, value: ExprIdx, set: &mut PathSet) {
        let Some(target) = self.place(target) else { return };
        let value_owned_field = self.is_owned_field(body, value);
        let mut next = Vec::with_capacity(set.paths.len());
        for path in std::mem::take(&mut set.paths) {
            let (global_source, put_address) = match self.calls.get(&value) {
                Some(AddressCall::Put(address)) => {
                    let addr_place = self.place(*address);
                    let known = addr_place.filter(|p| path.known_addresses.contains(p));
                    (known, addr_place)
                }
                Some(AddressCall::Allocate) => (None, None),
                _ => {
                    let src = match body.expr_idx(value) {
                        Expr::Path(_) | Expr::Field { .. } | Expr::Index { .. } => {
                            self.place(value)
                        }
                        _ => None,
                    };
                    (src, None)
                }
            };
            next.extend(path.apply_assign(
                target,
                global_source,
                put_address,
                value_owned_field,
                &self.named_through,
                &self.places,
            ));
        }
        compact_paths(&mut next, &set.kept_wildcards);
        set.paths = next;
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
        let Some(set) = &mut next.0 else { return next };
        let stmt = StmtId::from_raw(stmt_id);
        walk_stmt_subexprs(body, stmt, &mut |expr| self.evaluate(body, expr, set));
        match body.stmt(stmt) {
            Stmt::Assign { target, value } => self.assign(body, *target, *value, set),
            // The caller answers for an address it receives.
            Stmt::Return { value: Some(value) } => {
                let direct = self.place(*value);
                let put_inner = match self.calls.get(value) {
                    Some(AddressCall::Put(address)) => self.place(*address),
                    _ => None,
                };
                for path in &mut set.paths {
                    if let Some(place) = direct {
                        path.release(place);
                    }
                    if let Some(place) = put_inner {
                        path.release(place);
                    }
                }
                compact_paths(&mut set.paths, &set.kept_wildcards);
            }
            _ => {}
        }
        next
    }

    fn transfer_expr(&self, expr_id: ExprId, state: &Addresses, body: &Body) -> Addresses {
        let mut next = state.clone();
        if let Some(set) = &mut next.0 {
            walk_expr(body, expr_id.to_idx(), &mut |expr| self.evaluate(body, expr, set));
            set.checked = self.checked(body, expr_id.to_idx());
        }
        next
    }

    fn transfer_edge(&self, edge_kind: CfgEdgeType, state: &Addresses) -> Addresses {
        if !edge_kind.is_executable() {
            return Addresses(None);
        }
        let mut next = state.clone();
        if let Some(set) = &mut next.0 {
            let checked = std::mem::take(&mut set.checked);
            let (known_places, nothing_to_release) = match edge_kind {
                CfgEdgeType::TrueBranch => (checked.known_when_true, checked.when_true),
                CfgEdgeType::FalseBranch => (checked.known_when_false, checked.when_false),
                _ => (Vec::new(), Vec::new()),
            };
            if !known_places.is_empty() || !nothing_to_release.is_empty() {
                for path in &mut set.paths {
                    for &place in &known_places {
                        let aliases = path.must_aliases(place, &self.places);
                        path.known_addresses.extend(aliases);
                    }
                    for &place in &nothing_to_release {
                        path.release(place);
                    }
                }
                compact_paths(&mut set.paths, &set.kept_wildcards);
            }
        }
        next
    }

    fn transfer_loop_var_bind(&self, loop_var: BindingId, state: &mut Addresses, body: &Body) {
        let Some(set) = &mut state.0 else { return };
        let name = body.binding(loop_var).name.as_str();
        let targets: Vec<_> = [local_name(name), state_name(name)]
            .into_iter()
            .filter_map(|head| self.places.numbers.get(&Shape { head, parts: Vec::new() }))
            .copied()
            .collect();
        for path in &mut set.paths {
            path.overwrite_direct(&targets, &self.places);
        }
        compact_paths(&mut set.paths, &set.kept_wildcards);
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
            .expect("procedure");
        let lowered = lower_method(&proc_node, false);
        let cfg =
            CfgBuilder::new().build_graph_from_hir(lowered.body.body_stmts_typed(), &lowered.body);
        let provider = ReadOnlyProvider(&lowered.body);
        assert!(unreleased_reads(&lowered.body, &cfg, &provider).is_none());
    }
}
