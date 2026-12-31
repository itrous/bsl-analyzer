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
    stable_targets, sync_same_into_may, update_may_alias, AliasSet,
};
use self::places::{local_name, state_name, Place, Places, Shape, EXTERNALLY_OWNED};
use super::{walk_expr, walk_stmt_subexprs};
use crate::{DataflowSolver, Lattice, Transfer};

/// Maximum distinct kept-owner alternatives tracked per open read across joined branches.
const MAX_KEPT_PATHS: usize = 16;

/// Loop-header visit count after which `DataflowSolver` applies `widen_in_place` to guarantee
/// monotone fixpoint convergence on oscillating loops while leaving normal loops untouched.
const HEADER_WIDENING_THRESHOLD: usize = 32;

/// Per-path kept-owner tracking: keeps up to `MAX_KEPT_PATHS` distinct `(kept, same, may_alias)`
/// path families (compacting on overflow without locking future acyclic splits). At loop headers,
/// `Addresses::widen_in_place` collapses this vector to a single monotonically ascending summary
/// branch so every cycle converges without polluting downstream acyclic branches.
type KeptPaths = Vec<KeptBranch>;

/// Must- and may-alias relations observed on a family of paths sharing one kept-owner set.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
struct BranchAliases {
    same: Vec<BTreeSet<Place>>,
    may_alias: AliasSet,
}

impl BranchAliases {
    fn join_in_place(&mut self, other: &Self) {
        intersect_same(&mut self.same, &other.same);
        self.may_alias.extend(other.may_alias.iter().copied());
    }
}

/// Kept-owner set paired with the must- and may-alias relations observed on that path family.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
struct KeptBranch {
    kept: BTreeSet<Place>,
    aliases: BranchAliases,
}

impl KeptBranch {
    fn fold_in_place(&mut self, other: &Self) {
        self.kept.retain(|place| other.kept.contains(place));
        self.aliases.join_in_place(&other.aliases);
    }
}

fn collapse_to_single_branch(branches: &mut KeptPaths) {
    let mut iter = std::mem::take(branches).into_iter();
    let Some(mut merged) = iter.next() else { return };
    for branch in iter {
        merged.fold_in_place(&branch);
    }
    branches.push(merged);
}

fn join_kept_paths(left: &KeptPaths, right: &KeptPaths) -> KeptPaths {
    let mut combined = Vec::with_capacity(left.len() + right.len());
    combined.extend(left.iter().cloned());
    combined.extend(right.iter().cloned());
    compact_branches(&mut combined);
    combined
}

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
    places.add_kept_wildcards();
    let named_through = places.named_through();
    let transfer = AddressTransfer { calls, places, named_through, provider };
    let mut solver = DataflowSolver::new(Arc::new(cfg.clone()), body.clone(), transfer);
    solver.set_header_widening_threshold(HEADER_WIDENING_THRESHOLD);
    solver.set_bottom_factory(|| Addresses(None));
    solver.set_initial_state(Addresses(Some(Held::default())));
    let result = solver.solve().filter(|result| result.converged())?;
    let Some(Addresses(Some(end))) = result.block_out(cfg.exit()) else {
        return Some(Vec::new());
    };
    Some(
        end.open
            .iter()
            .filter(|(_, state)| state.kept_paths.iter().any(|branch| branch.kept.is_empty()))
            .map(|(&read, _)| read)
            .collect(),
    )
}

/// The state at a point, `None` where no path leads.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Addresses(Option<Held>);

/// Tracking state of one open read across all paths where this read is currently open.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OpenRead {
    /// Places that hold this read's exact address on EVERY path where this read is open.
    holders: BTreeSet<Place>,
    /// Must-aliases valid on EVERY path where this read is open.
    same: Vec<BTreeSet<Place>>,
    /// May-aliases valid on SOME path where this read is open (used to invalidate `holders`).
    may_alias: AliasSet,
    /// Maps each distinct kept-owner set across reaching paths to the may-aliases observed on
    /// paths carrying that owner set. An empty key `BTreeSet::new()` represents paths that
    /// currently have no kept owner, while preserving their own alias set separately from other
    /// branches.
    kept_paths: KeptPaths,
}

impl OpenRead {
    fn from_holders(
        holders: BTreeSet<Place>,
        same: Vec<BTreeSet<Place>>,
        may_alias: AliasSet,
        kept_all: &BTreeSet<Place>,
        owned: bool,
    ) -> Self {
        let mut kept: BTreeSet<Place> =
            holders.iter().copied().filter(|p| kept_all.contains(p)).collect();
        if owned {
            kept.insert(EXTERNALLY_OWNED);
        }
        let kept_paths = vec![KeptBranch {
            kept,
            aliases: BranchAliases { same: same.clone(), may_alias: may_alias.clone() },
        }];
        Self { holders, same, may_alias, kept_paths }
    }

    fn overwrite_direct(&mut self, targets: &[Place], places: &Places) {
        let stays = |place: &Place| !places.mentions_any(*place, targets);
        let mut next = KeptPaths::with_capacity(self.kept_paths.len());
        for mut branch in std::mem::take(&mut self.kept_paths) {
            branch.kept = overwrite_kept_set(&branch.kept, targets, &branch.aliases.same, places);
            apply_same_updates(&mut branch.aliases.same, targets, &[], places);
            branch.aliases.may_alias.retain(|&(a, b)| stays(&a) && stays(&b));
            next.push(branch);
        }
        compact_branches(&mut next);
        self.kept_paths = next;
        self.holders.retain(stays);
        apply_same_updates(&mut self.same, targets, &[], places);
        self.may_alias.retain(|&(a, b)| stays(&a) && stays(&b));
    }

    fn apply_assign(
        &mut self,
        target: Place,
        source: Option<Place>,
        named_through: &[Vec<Place>],
        places: &Places,
    ) {
        if let Some(src) = source {
            if group_in(&self.same, target).contains(&src) {
                return;
            }
        }
        let must_targets: Vec<Place> =
            slot_aliases_with(target, places, &|p| group_in(&self.same, p)).into_iter().collect();
        let holder_may_targets = update_may_alias(
            &mut self.may_alias,
            &self.same,
            target,
            source,
            &must_targets,
            named_through,
            places,
        );
        let holder_gen_targets = stable_targets(&must_targets, &holder_may_targets, places);
        let holder_must_copies = source
            .map(|src| {
                compute_must_copies(
                    src,
                    &holder_gen_targets,
                    &holder_may_targets,
                    &self.same,
                    named_through,
                    places,
                )
            })
            .unwrap_or_default();
        let new_holders: BTreeSet<Place> = holder_must_copies
            .iter()
            .filter(|(from, _)| !from.is_disjoint(&self.holders))
            .flat_map(|(_, to)| to.iter().copied())
            .collect();

        let holders = &self.holders;
        let mut next = KeptPaths::with_capacity(self.kept_paths.len());
        for mut branch in std::mem::take(&mut self.kept_paths) {
            if let Some(src) = source {
                if group_in(&branch.aliases.same, target).contains(&src) {
                    next.push(branch);
                    continue;
                }
            }
            let branch_must_targets: Vec<Place> =
                slot_aliases_with(target, places, &|p| group_in(&branch.aliases.same, p))
                    .into_iter()
                    .collect();
            let branch_may_targets: Vec<Place> =
                slot_aliases_with(target, places, &|p| may_group_in(&branch.aliases.may_alias, p))
                    .into_iter()
                    .collect();
            let branch_gen_targets =
                stable_targets(&branch_must_targets, &branch_may_targets, places);
            let branch_must_copies = source
                .map(|src| {
                    compute_must_copies(
                        src,
                        &branch_gen_targets,
                        &branch_may_targets,
                        &branch.aliases.same,
                        named_through,
                        places,
                    )
                })
                .unwrap_or_default();
            let mut extra_kept: BTreeSet<Place> = branch_must_copies
                .iter()
                .filter(|(from, _)| !from.is_disjoint(&branch.kept) || !from.is_disjoint(holders))
                .flat_map(|(_, to)| to.iter().copied())
                .filter(|p| places.kept.contains(p))
                .collect();
            let mut split_kept: Vec<BTreeSet<Place>> = Vec::new();
            if extra_kept.is_empty() {
                if let Some(src) = source {
                    let src_group =
                        container_aliases_with(src, places, &|p| group_in(&branch.aliases.same, p));
                    let writes_address =
                        !src_group.is_disjoint(&branch.kept) || !src_group.is_disjoint(holders);
                    let self_indexed_kept: Vec<Place> = branch_must_targets
                        .iter()
                        .copied()
                        .filter(|&t| {
                            places.kept.contains(&t)
                                && places.parts_mention_any(t, &branch_may_targets)
                        })
                        .collect();
                    if writes_address && !self_indexed_kept.is_empty() {
                        // Expand containers strictly through must-aliases and indices through
                        // pre-assignment may-aliases so a may-only container alias is never
                        // treated as a standalone owner without the written container, and group
                        // must-aliased names of each concrete slot into one branch.
                        let mut slot_groups: Vec<BTreeSet<Place>> = Vec::new();
                        let mut seen = BTreeSet::new();
                        for &t in &self_indexed_kept {
                            for slot in must_container_may_index_targets(
                                t,
                                &branch.aliases.same,
                                &branch.aliases.may_alias,
                                places,
                            ) {
                                if !places.kept.contains(&slot)
                                    || places.parts_mention_any(slot, &branch_may_targets)
                                    || !seen.insert(slot)
                                {
                                    continue;
                                }
                                let group: BTreeSet<Place> =
                                    slot_aliases_with(slot, places, &|p| {
                                        group_in(&branch.aliases.same, p)
                                    })
                                    .into_iter()
                                    .filter(|&p| {
                                        places.kept.contains(&p)
                                            && !places.parts_mention_any(p, &branch_may_targets)
                                    })
                                    .collect();
                                seen.extend(group.iter().copied());
                                if !group.is_empty() {
                                    slot_groups.push(group);
                                }
                            }
                        }
                        if !slot_groups.is_empty() {
                            split_kept = slot_groups;
                        } else {
                            for t in self_indexed_kept {
                                if let Some(wildcard) =
                                    places.degrade_written_target(t, &branch_may_targets)
                                {
                                    extra_kept.insert(wildcard);
                                }
                            }
                        }
                    }
                }
            }
            apply_may_alias_updates(
                &mut branch.aliases.may_alias,
                &branch.aliases.same,
                source,
                &branch_must_targets,
                &branch_may_targets,
                named_through,
                places,
            );
            let mut updated =
                overwrite_kept_set(&branch.kept, &branch_may_targets, &branch.aliases.same, places);
            updated.extend(extra_kept);
            apply_same_updates(
                &mut branch.aliases.same,
                &branch_may_targets,
                &branch_must_copies,
                places,
            );
            sync_same_into_may(&branch.aliases.same, &mut branch.aliases.may_alias);
            if split_kept.is_empty() {
                branch.kept = updated;
                next.push(branch);
            } else {
                for group in split_kept {
                    let mut kept = updated.clone();
                    kept.extend(group);
                    next.push(KeptBranch { kept, aliases: branch.aliases.clone() });
                }
            }
        }
        compact_branches(&mut next);
        self.kept_paths = next;

        self.holders.retain(|place| !places.mentions_any(*place, &holder_may_targets));
        self.holders.extend(new_holders);
        apply_same_updates(&mut self.same, &holder_may_targets, &holder_must_copies, places);
        sync_same_into_may(&self.same, &mut self.may_alias);
    }

    fn join(&mut self, other: &Self) {
        self.holders.retain(|place| other.holders.contains(place));
        intersect_same(&mut self.same, &other.same);
        self.may_alias.extend(other.may_alias.iter().copied());
        self.kept_paths = join_kept_paths(&self.kept_paths, &other.kept_paths);
    }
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

/// Drops duplicate and strictly dominated entries (`ok ⊆ k`, same must-aliases, `a ⊆ oa`).
fn normalize_branches(branches: &mut Vec<KeptBranch>) {
    branches.sort();
    branches.dedup();
    let entries = std::mem::take(branches);
    for (idx, branch) in entries.iter().enumerate() {
        let dominated = entries.iter().enumerate().any(|(other_idx, other)| {
            other_idx != idx
                && other.kept.is_subset(&branch.kept)
                && other.aliases.same == branch.aliases.same
                && branch.aliases.may_alias.is_subset(&other.aliases.may_alias)
        });
        if !dominated {
            branches.push(branch.clone());
        }
    }
}

fn compact_branches(branches: &mut Vec<KeptBranch>) {
    normalize_branches(branches);
    if branches.len() <= MAX_KEPT_PATHS {
        return;
    }
    let mut by_kept: BTreeMap<BTreeSet<Place>, BranchAliases> = BTreeMap::new();
    for branch in std::mem::take(branches) {
        by_kept
            .entry(branch.kept)
            .and_modify(|existing| existing.join_in_place(&branch.aliases))
            .or_insert(branch.aliases);
    }
    *branches = by_kept.into_iter().map(|(kept, aliases)| KeptBranch { kept, aliases }).collect();
    normalize_branches(branches);
    if branches.len() <= MAX_KEPT_PATHS {
        return;
    }
    collapse_to_single_branch(branches);
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Held {
    /// Places that hold one value on EVERY path (must-aliases), two or more in a group.
    same: Vec<BTreeSet<Place>>,
    /// Symmetric pairs `(a, b)` with `a < b` that hold the same value on SOME path (may-aliases).
    may_alias: AliasSet,
    /// Unreleased reads with their must-holders, per-read aliases, and per-path kept owners.
    open: BTreeMap<ExprIdx, OpenRead>,
    /// Places holding an address owned by an external platform object on every path.
    owned_places: BTreeSet<Place>,
    /// Places proven to hold a temp-storage address string (not an owner UUID) on every path.
    known_addresses: BTreeSet<Place>,
    /// What the condition evaluated last says on its two branches.
    checked: Checked,
}

/// Facts established by the last evaluated condition on its two outgoing edges.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Checked {
    when_true: Vec<Place>,
    when_false: Vec<Place>,
    known_when_true: Vec<Place>,
    known_when_false: Vec<Place>,
}

impl Held {
    fn group(&self, place: Place) -> BTreeSet<Place> {
        group_in(&self.same, place)
    }

    fn must_slot_aliases(&self, place: Place, places: &Places) -> BTreeSet<Place> {
        slot_aliases_with(place, places, &|p| self.group(p))
    }

    fn read(&mut self, call: ExprIdx, place: Option<Place>, owned_field: bool, places: &Places) {
        let holders = place
            .map(|place| container_aliases_with(place, places, &|p| self.group(p)))
            .unwrap_or_default();
        self.known_addresses.extend(holders.iter().copied());
        let owned = owned_field || holders.iter().any(|p| self.owned_places.contains(p));
        let mut entry = OpenRead::from_holders(
            holders,
            self.same.clone(),
            self.may_alias.clone(),
            &places.kept,
            owned,
        );
        // A read repeated by a loop before its release answers for the earlier address too.
        if let Some(earlier) = self.open.get(&call) {
            entry.join(earlier);
        }
        self.open.insert(call, entry);
    }

    fn release(&mut self, place: Place) {
        self.open.retain(|_, state| !state.holders.contains(&place));
    }

    /// Strong overwrite of bare variables (such as a loop variable binding).
    fn overwrite_direct(&mut self, targets: &[Place], places: &Places) {
        for state in self.open.values_mut() {
            state.overwrite_direct(targets, places);
        }
        let stays = |place: &Place| !places.mentions_any(*place, targets);
        apply_same_updates(&mut self.same, targets, &[], places);
        self.may_alias.retain(|&(a, b)| stays(&a) && stays(&b));
        self.owned_places.retain(stays);
        self.known_addresses.retain(stays);
    }

    /// Updates global must/may state for `target = source` (not touching `open`).
    fn apply_global_assign(
        &mut self,
        target: Place,
        source: Option<Place>,
        value_owned_field: bool,
        named_through: &[Vec<Place>],
        places: &Places,
    ) {
        let must_targets: Vec<Place> = self.must_slot_aliases(target, places).into_iter().collect();
        let Some(source) = source else {
            let may_targets = update_may_alias(
                &mut self.may_alias,
                &self.same,
                target,
                None,
                &must_targets,
                named_through,
                places,
            );
            let stays = |place: &Place| !places.mentions_any(*place, &may_targets);
            apply_same_updates(&mut self.same, &may_targets, &[], places);
            self.owned_places.retain(stays);
            self.known_addresses.retain(stays);
            return;
        };
        if self.group(target).contains(&source) {
            if value_owned_field {
                self.owned_places.extend(must_targets);
            }
            return;
        }
        let source_group = container_aliases_with(source, places, &|p| self.group(p));
        let source_is_owned =
            value_owned_field || source_group.iter().any(|p| self.owned_places.contains(p));
        let source_is_known = source_group.iter().any(|p| self.known_addresses.contains(p));

        let may_targets = update_may_alias(
            &mut self.may_alias,
            &self.same,
            target,
            Some(source),
            &must_targets,
            named_through,
            places,
        );
        let gen_targets = stable_targets(&must_targets, &may_targets, places);
        let must_copies = compute_must_copies(
            source,
            &gen_targets,
            &may_targets,
            &self.same,
            named_through,
            places,
        );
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
        if source_is_known {
            self.known_addresses.extend(gen_targets.iter().copied());
        }
        self.known_addresses.extend(known_copies);
        apply_same_updates(&mut self.same, &may_targets, &must_copies, places);
        sync_same_into_may(&self.same, &mut self.may_alias);
    }

    fn join(&mut self, other: &Held) {
        intersect_same(&mut self.same, &other.same);
        self.may_alias.extend(other.may_alias.iter().copied());
        self.owned_places.retain(|place| other.owned_places.contains(place));
        self.known_addresses.retain(|place| other.known_addresses.contains(place));
        for (&read, theirs) in &other.open {
            self.open
                .entry(read)
                .and_modify(|ours| ours.join(theirs))
                .or_insert_with(|| theirs.clone());
        }
        self.checked = Checked::default();
    }
}

impl Lattice for Addresses {
    fn join(&self, other: &Self) -> Self {
        let mut joined = self.clone();
        joined.join_in_place(other);
        joined
    }

    fn join_in_place(&mut self, other: &Self) {
        match (&mut self.0, &other.0) {
            (Some(ours), Some(theirs)) => ours.join(theirs),
            (None, Some(theirs)) => self.0 = Some(theirs.clone()),
            (_, None) => {}
        }
    }

    fn widen_in_place(&mut self, old: &Self) {
        self.join_in_place(old);
        if let Some(held) = &mut self.0 {
            for state in held.open.values_mut() {
                collapse_to_single_branch(&mut state.kept_paths);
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

    fn is_owned_field(&self, body: &Body, expr: ExprIdx) -> bool {
        matches!(body.expr_idx(expr), Expr::Field { base, .. } if self.provider.owns_addresses(*base))
    }

    fn evaluate(&self, body: &Body, call: ExprIdx, held: &mut Held) {
        match self.calls.get(&call) {
            Some(AddressCall::Read(address)) => {
                let owned = self.is_owned_field(body, *address);
                let place = match self.calls.get(address) {
                    Some(AddressCall::Put(inner)) => self
                        .place(*inner)
                        .filter(|p| held.known_addresses.contains(p))
                        .or_else(|| self.place(*address)),
                    _ => self.place(*address),
                };
                held.read(call, place, owned, &self.places);
            }
            Some(AddressCall::Release(address)) => {
                if let Some(place) = self.place(*address) {
                    held.release(place);
                    if !matches!(self.calls.get(address), Some(AddressCall::Put(_))) {
                        held.known_addresses.extend(held.group(place));
                    }
                }
                if let Some(AddressCall::Put(inner)) = self.calls.get(address) {
                    if let Some(place) = self.place(*inner) {
                        held.release(place);
                    }
                }
            }
            Some(AddressCall::Put(_) | AddressCall::Allocate | AddressCall::Check { .. })
            | None => {}
        }
    }

    fn assign(&self, body: &Body, target: ExprIdx, value: ExprIdx, held: &mut Held) {
        let Some(target) = self.place(target) else { return };
        let value_owned_field = self.is_owned_field(body, value);
        let (global_source, put_address) = match self.calls.get(&value) {
            Some(AddressCall::Put(address)) => {
                let addr_place = self.place(*address);
                let known = addr_place.filter(|p| held.known_addresses.contains(p));
                (known, addr_place)
            }
            Some(AddressCall::Allocate) => (None, None),
            _ => {
                let src = match body.expr_idx(value) {
                    Expr::Path(_) | Expr::Field { .. } | Expr::Index { .. } => self.place(value),
                    _ => None,
                };
                (src, None)
            }
        };

        for state in held.open.values_mut() {
            let read_source =
                global_source.or_else(|| put_address.filter(|addr| state.holders.contains(addr)));
            state.apply_assign(target, read_source, &self.named_through, &self.places);
        }
        held.apply_global_assign(
            target,
            global_source,
            value_owned_field,
            &self.named_through,
            &self.places,
        );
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
        let Some(held) = &mut next.0 else { return next };
        let stmt = StmtId::from_raw(stmt_id);
        walk_stmt_subexprs(body, stmt, &mut |expr| self.evaluate(body, expr, held));
        match body.stmt(stmt) {
            Stmt::Assign { target, value } => self.assign(body, *target, *value, held),
            // The caller answers for an address it receives.
            Stmt::Return { value: Some(value) } => {
                if let Some(place) = self.place(*value) {
                    held.release(place);
                }
                if let Some(AddressCall::Put(address)) = self.calls.get(value) {
                    if let Some(place) = self.place(*address) {
                        held.release(place);
                    }
                }
            }
            _ => {}
        }
        next
    }

    fn transfer_expr(&self, expr_id: ExprId, state: &Addresses, body: &Body) -> Addresses {
        let mut next = state.clone();
        if let Some(held) = &mut next.0 {
            walk_expr(body, expr_id.to_idx(), &mut |expr| self.evaluate(body, expr, held));
            held.checked = self.checked(body, expr_id.to_idx());
        }
        next
    }

    fn transfer_edge(&self, edge_kind: CfgEdgeType, state: &Addresses) -> Addresses {
        if !edge_kind.is_executable() {
            return Addresses(None);
        }
        let mut next = state.clone();
        if let Some(held) = &mut next.0 {
            let checked = std::mem::take(&mut held.checked);
            let nothing_to_release = match edge_kind {
                CfgEdgeType::TrueBranch => {
                    for place in checked.known_when_true {
                        held.known_addresses.extend(held.group(place));
                    }
                    checked.when_true
                }
                CfgEdgeType::FalseBranch => {
                    for place in checked.known_when_false {
                        held.known_addresses.extend(held.group(place));
                    }
                    checked.when_false
                }
                _ => Vec::new(),
            };
            for place in nothing_to_release {
                held.release(place);
            }
        }
        next
    }

    fn transfer_loop_var_bind(&self, loop_var: BindingId, state: &mut Addresses, body: &Body) {
        let Some(held) = &mut state.0 else { return };
        let name = body.binding(loop_var).name.as_str();
        let targets: Vec<_> = [local_name(name), state_name(name)]
            .into_iter()
            .filter_map(|head| self.places.numbers.get(&Shape { head, parts: Vec::new() }))
            .copied()
            .collect();
        held.overwrite_direct(&targets, &self.places);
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
