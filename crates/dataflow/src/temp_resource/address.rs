//! Addresses a body reads data by and has to release: which places hold each address on every
//! path, and which addresses reach the end of the body with nobody left to release them.

mod places;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use cfg::{CfgEdgeType, ControlFlowGraph};
use hir_def::body::Body;
use hir_def::hir::{BinaryOp, Expr, ExprIdx, Stmt, UnaryOp};
use hir_def::{BindingId, ExprId, IdConversion, StmtId};
use la_arena::RawIdx;
use rustc_hash::FxHashMap;

use self::places::{local_name, state_name, Place, Places, Shape, EXTERNALLY_OWNED};
use super::{walk_expr, walk_stmt_subexprs};
use crate::{DataflowSolver, Lattice, Transfer};

/// Maximum distinct kept-owner alternatives tracked per open read across joined branches.
const MAX_KEPT_PATHS: usize = 16;

/// What a call does with the address in one of its arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressCall {
    /// Reads the data; the address has to be released afterwards.
    Read(ExprIdx),
    /// Releases the address.
    Release(ExprIdx),
    /// Puts data at the address it is given and returns that address.
    Put(ExprIdx),
    /// Answers `Истина` only for an address that has something to release.
    Check(ExprIdx),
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
        places.of_expr(body, provider, expr.to_idx());
    }
    places.add_fields_of_copies(body, &calls);
    places.add_kept_wildcards();
    let named_through = places.named_through();
    let transfer = AddressTransfer { calls, places, named_through, provider };
    let mut solver = DataflowSolver::new(Arc::new(cfg.clone()), body.clone(), transfer);
    solver.set_bottom_factory(|| Addresses(None));
    solver.set_initial_state(Addresses(Some(Held::default())));
    let result = solver.solve().filter(|result| result.converged())?;
    let Some(Addresses(Some(end))) = result.block_out(cfg.exit()) else {
        return Some(Vec::new());
    };
    Some(
        end.open
            .iter()
            .filter(|(_, state)| state.kept_paths.is_none())
            .map(|(&read, _)| read)
            .collect(),
    )
}

/// The state at a point, `None` where no path leads.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Addresses(Option<Held>);

/// One kept storage slot on a path, paired with every alias (kept or local) that named that
/// exact slot on its originating branch. Overwriting any kept container or mutating through any
/// field/index alias invalidates the slot, while rebinding a bare local only drops its alias.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct KeptSlot {
    /// Kept places currently naming this slot (non-empty, subset of `places.kept`).
    kept: BTreeSet<Place>,
    /// All places (kept and local) naming this exact slot on its originating branch.
    aliases: BTreeSet<Place>,
}

impl KeptSlot {
    fn for_place(place: Place, held: &Held, places: &Places) -> Self {
        let aliases = held.slot_aliases(place, places);
        let kept: BTreeSet<Place> =
            aliases.iter().copied().filter(|p| places.kept.contains(p)).collect();
        debug_assert!(!kept.is_empty());
        Self { kept, aliases }
    }

    fn externally_owned() -> Self {
        let set = BTreeSet::from([EXTERNALLY_OWNED]);
        Self { kept: set.clone(), aliases: set }
    }

    fn is_mutated_by(&self, targets: &[Place], places: &Places) -> bool {
        if self.kept.contains(&EXTERNALLY_OWNED) {
            return false;
        }
        // Writing directly to any alias of this slot overwrites the backing storage cell itself.
        if self.aliases.iter().any(|a| targets.contains(a)) {
            return true;
        }
        // Writing to an intermediate container (`0 < steps < depth`) mutates a nested field inside
        // every kept root object reaching this slot, detaching it from module state.
        let min_kept_depth =
            self.kept.iter().map(|&k| places.container_depth(k)).min().unwrap_or(0);
        for &target in targets {
            if self.aliases.iter().any(|&a| {
                places
                    .container_steps_up(a, target)
                    .is_some_and(|steps| steps > 0 && steps < min_kept_depth)
            }) {
                return true;
            }
        }
        false
    }

    /// Updates this slot after `targets` were written. Returns `false` if the slot lost ownership.
    fn apply_overwrite(&mut self, targets: &[Place], places: &Places) -> bool {
        if self.kept.contains(&EXTERNALLY_OWNED) {
            return true;
        }
        if self.is_mutated_by(targets, places) {
            return false;
        }
        let prev_kept = std::mem::take(&mut self.kept);
        let mut degraded = BTreeSet::new();
        for place in prev_kept {
            if places.mentions_any(place, targets) {
                if let Some(wildcard) = places.degrade_for_index_change(place, targets) {
                    degraded.insert(wildcard);
                }
            } else {
                self.kept.insert(place);
            }
        }
        self.aliases.retain(|&place| !places.mentions_any(place, targets));
        // Only degrade to a container wildcard when no exact kept alias for this slot survived.
        if self.kept.is_empty() {
            if degraded.is_empty() {
                return false;
            }
            self.kept = degraded.clone();
            self.aliases.extend(degraded);
        }
        true
    }

    fn renamed_aliases(&self, source: Place, targets: &[Place], places: &Places) -> Vec<Place> {
        if self.kept.contains(&EXTERNALLY_OWNED) {
            return Vec::new();
        }
        let mut extra = Vec::new();
        for &alias in &self.aliases {
            if alias == source || !places.mentions(alias, source) {
                continue;
            }
            let through_target =
                |&t: &Place| places.mentions(alias, t) && !places.mentions(source, t);
            if targets.iter().any(through_target) {
                continue;
            }
            for &target in targets {
                if let Some(renamed) = places.renamed(alias, source, target) {
                    extra.push(renamed);
                }
            }
        }
        extra
    }

    fn extend_aliases(&mut self, extra: Vec<Place>, places: &Places) {
        for place in extra {
            if places.kept.contains(&place) {
                self.kept.insert(place);
            }
            self.aliases.insert(place);
        }
    }
}

/// Tracking state of one open read across all paths reaching the current point.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct OpenRead {
    /// Places that hold this read's exact address on EVERY path (must-aliases).
    holders: BTreeSet<Place>,
    /// Kept owners across reaching paths: `None` means some path has no kept owner (leaking);
    /// `Some(paths)` means every path is kept by at least one slot in some `s ∈ paths`.
    kept_paths: Option<Vec<BTreeSet<KeptSlot>>>,
}

impl OpenRead {
    fn from_holders(holders: BTreeSet<Place>, held: &Held, places: &Places, owned: bool) -> Self {
        let mut slots = BTreeSet::new();
        if owned {
            slots.insert(KeptSlot::externally_owned());
        } else {
            for &place in &holders {
                if places.kept.contains(&place) {
                    slots.insert(KeptSlot::for_place(place, held, places));
                }
            }
        }
        let kept_paths = (!slots.is_empty()).then(|| vec![slots]);
        Self { holders, kept_paths }
    }

    fn add_kept_slots(&mut self, extra_slots: &BTreeSet<KeptSlot>) {
        if extra_slots.is_empty() {
            return;
        }
        match &mut self.kept_paths {
            Some(paths) => {
                for set in paths.iter_mut() {
                    set.extend(extra_slots.iter().cloned());
                }
                normalize_kept_paths(paths);
            }
            None => {
                self.kept_paths = Some(vec![extra_slots.clone()]);
            }
        }
    }

    fn overwrite_and_propagate_copy(
        &mut self,
        source: Option<Place>,
        targets: &[Place],
        places: &Places,
    ) {
        self.holders.retain(|place| !places.mentions_any(*place, targets));
        let Some(paths) = &mut self.kept_paths else { return };
        for set in paths.iter_mut() {
            let mut next = BTreeSet::new();
            for mut slot in std::mem::take(set) {
                let extra = source
                    .map(|src| slot.renamed_aliases(src, targets, places))
                    .unwrap_or_default();
                if slot.apply_overwrite(targets, places) {
                    slot.extend_aliases(extra, places);
                    next.insert(slot);
                }
            }
            *set = next;
        }
        if paths.iter().any(BTreeSet::is_empty) {
            self.kept_paths = None;
        } else {
            normalize_kept_paths(paths);
        }
    }

    fn join(&mut self, other: &Self) {
        self.holders.retain(|place| other.holders.contains(place));
        self.kept_paths = join_kept_paths(self.kept_paths.as_ref(), other.kept_paths.as_ref());
    }
}

/// Drops redundant supersets (keeping stricter subsets) and sorts for canonical lattice equality.
fn normalize_kept_paths(paths: &mut Vec<BTreeSet<KeptSlot>>) {
    paths.sort();
    paths.dedup();
    let mut minimal: Vec<BTreeSet<KeptSlot>> = Vec::with_capacity(paths.len());
    for candidate in paths.drain(..) {
        if minimal.iter().any(|existing| existing.is_subset(&candidate)) {
            continue;
        }
        minimal.retain(|existing| !candidate.is_subset(existing));
        minimal.push(candidate);
    }
    minimal.sort();
    *paths = minimal;
}

fn join_kept_paths(
    left: Option<&Vec<BTreeSet<KeptSlot>>>,
    right: Option<&Vec<BTreeSet<KeptSlot>>>,
) -> Option<Vec<BTreeSet<KeptSlot>>> {
    let (Some(l), Some(r)) = (left, right) else { return None };
    let mut combined = l.clone();
    combined.extend(r.iter().cloned());
    normalize_kept_paths(&mut combined);
    if combined.len() <= MAX_KEPT_PATHS {
        return Some(combined);
    }
    // Past the cap, fall back to the intersection across all alternatives (monotone toward None).
    let mut common = combined[0].clone();
    for set in &combined[1..] {
        common.retain(|slot| set.contains(slot));
    }
    (!common.is_empty()).then(|| vec![common])
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Held {
    /// Places that hold one value on every path, two or more in a group.
    same: Vec<BTreeSet<Place>>,
    /// Unreleased reads with their must-holders and per-path kept owners.
    open: BTreeMap<ExprIdx, OpenRead>,
    /// Places holding an address owned by an external platform object on every path.
    owned_places: BTreeSet<Place>,
    /// What the condition evaluated last says on its two branches.
    checked: Checked,
}

/// Places that hold nothing to release when a condition holds and when it does not.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Checked {
    when_true: Vec<Place>,
    when_false: Vec<Place>,
}

impl Held {
    fn group(&self, place: Place) -> BTreeSet<Place> {
        self.same
            .iter()
            .find(|group| group.contains(&place))
            .cloned()
            .unwrap_or_else(|| BTreeSet::from([place]))
    }

    /// All places naming the exact same storage cell as `place` via current container/index aliases.
    fn slot_aliases(&self, place: Place, places: &Places) -> BTreeSet<Place> {
        let mut aliases = BTreeSet::from([place]);
        let shape = places.shape(place);
        if shape.head.starts_with('.') {
            if let [object] = shape.parts[..] {
                for alias in self.group(object) {
                    aliases.extend(places.renamed(place, object, alias));
                }
            }
        } else if shape.head == "[]" {
            if let [object, index] = shape.parts[..] {
                for obj_alias in self.group(object) {
                    for idx_alias in self.group(index) {
                        if let Some(&aliased) = places.numbers.get(&Shape {
                            head: "[]".to_owned(),
                            parts: vec![obj_alias, idx_alias],
                        }) {
                            aliases.insert(aliased);
                        }
                    }
                }
            }
        }
        aliases
    }

    fn read(&mut self, call: ExprIdx, place: Option<Place>, owned_field: bool, places: &Places) {
        let holders = place.map(|place| self.group(place)).unwrap_or_default();
        let owned = owned_field || holders.iter().any(|p| self.owned_places.contains(p));
        let mut entry = OpenRead::from_holders(holders, self, places, owned);
        // A read repeated by a loop before its release answers for the earlier address too.
        if let Some(earlier) = self.open.get(&call) {
            entry.join(earlier);
        }
        self.open.insert(call, entry);
    }

    fn is_open_holder(&self, place: Place) -> bool {
        self.open.values().any(|state| state.holders.contains(&place))
    }

    fn release(&mut self, place: Place) {
        self.open.retain(|_, state| !state.holders.contains(&place));
    }

    /// The places get new values, so whatever is named through them is another place now.
    fn overwrite(&mut self, targets: &[Place], places: &Places) {
        self.overwrite_with_copy(None, targets, places);
    }

    fn overwrite_with_copy(&mut self, source: Option<Place>, targets: &[Place], places: &Places) {
        let stays = |place: &Place| !places.mentions_any(*place, targets);
        for group in &mut self.same {
            group.retain(stays);
        }
        self.same.retain(|group| group.len() > 1);
        self.owned_places.retain(stays);
        for state in self.open.values_mut() {
            state.overwrite_and_propagate_copy(source, targets, places);
        }
    }

    fn join(&mut self, other: &Held) {
        let mut same = Vec::new();
        for ours in &self.same {
            for theirs in &other.same {
                let both: BTreeSet<_> = ours.intersection(theirs).copied().collect();
                if both.len() > 1 {
                    same.push(both);
                }
            }
        }
        same.sort();
        self.same = same;
        self.owned_places.retain(|place| other.owned_places.contains(place));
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
                held.read(call, self.place(*address), owned, &self.places);
            }
            Some(AddressCall::Release(address)) => {
                if let Some(place) = self.place(*address) {
                    held.release(place);
                }
                if let Some(AddressCall::Put(inner)) = self.calls.get(address) {
                    if let Some(place) = self.place(*inner).filter(|&p| held.is_open_holder(p)) {
                        held.release(place);
                    }
                }
            }
            Some(AddressCall::Put(_) | AddressCall::Check(_)) | None => {}
        }
    }

    fn assign(&self, body: &Body, target: ExprIdx, value: ExprIdx, held: &mut Held) {
        let Some(target) = self.place(target) else { return };
        let targets: Vec<Place> = held.slot_aliases(target, &self.places).into_iter().collect();

        if let Some(AddressCall::Put(address)) = self.calls.get(&value) {
            let Some(addr_place) = self.place(*address) else {
                held.overwrite(&targets, &self.places);
                return;
            };
            // Only propagate when the 2nd argument is already a proven open temp-storage address;
            // an untyped owner UUID allocates a distinct address on each Put call.
            if !held.is_open_holder(addr_place) {
                held.overwrite(&targets, &self.places);
                return;
            }
            if held.group(target).contains(&addr_place) {
                return;
            }
            let matching_reads: Vec<ExprIdx> = held
                .open
                .iter()
                .filter(|(_, state)| state.holders.contains(&addr_place))
                .map(|(&read, _)| read)
                .collect();
            held.overwrite(&targets, &self.places);
            let extra_slots: BTreeSet<KeptSlot> = targets
                .iter()
                .copied()
                .filter(|p| self.places.kept.contains(p))
                .map(|p| KeptSlot::for_place(p, held, &self.places))
                .collect();
            for read in matching_reads {
                if let Some(state) = held.open.get_mut(&read) {
                    state.holders.extend(targets.iter().copied());
                    state.add_kept_slots(&extra_slots);
                }
            }
            return;
        }
        let value_owned_field = self.is_owned_field(body, value);
        let source = match body.expr_idx(value) {
            Expr::Path(_) | Expr::Field { .. } | Expr::Index { .. } => self.place(value),
            _ => None,
        };
        let Some(source) = source else {
            held.overwrite(&targets, &self.places);
            return;
        };
        if held.group(target).contains(&source) {
            if value_owned_field {
                held.owned_places.extend(targets);
            }
            return;
        }
        let source_is_owned =
            value_owned_field || held.group(source).iter().any(|p| held.owned_places.contains(p));
        // The value is computed before the target changes: `А = А.Адрес` loses the object only.
        let mut copies: Vec<(BTreeSet<Place>, BTreeSet<Place>)> = Vec::new();
        let sources: Vec<Place> = self.named_through[source as usize]
            .iter()
            .copied()
            .filter(|&place| {
                let through_target = |&target: &Place| {
                    self.places.mentions(place, target) && !self.places.mentions(source, target)
                };
                !targets.iter().any(through_target)
            })
            .collect();
        for place in sources {
            let to: BTreeSet<_> = targets
                .iter()
                .filter_map(|&target| self.places.renamed(place, source, target))
                .collect();
            if !to.is_empty() {
                copies.push((held.group(place), to));
            }
        }
        let holding: Vec<(ExprIdx, BTreeSet<Place>)> = held
            .open
            .iter()
            .map(|(&read, state)| {
                let to = copies.iter().filter(|(from, _)| !from.is_disjoint(&state.holders));
                (read, to.flat_map(|(_, to)| to.iter().copied()).collect())
            })
            .collect();
        let owned_copies: BTreeSet<Place> = copies
            .iter()
            .filter(|(from, _)| from.iter().any(|p| held.owned_places.contains(p)))
            .flat_map(|(_, to)| to.iter().copied())
            .collect();
        held.overwrite_with_copy(Some(source), &targets, &self.places);
        if source_is_owned {
            held.owned_places.extend(targets.iter().copied());
        }
        held.owned_places.extend(owned_copies);
        for (from, to) in copies {
            let stays = |place: &Place| !self.places.mentions_any(*place, &targets);
            let mut group: BTreeSet<_> = from.into_iter().filter(stays).collect();
            group.extend(to);
            held.same.retain(|other| {
                let apart = other.is_disjoint(&group);
                if !apart {
                    group.extend(other.iter().copied());
                }
                apart
            });
            if group.len() > 1 {
                held.same.push(group);
            }
        }
        held.same.sort();
        for (read, to) in holding {
            let extra_slots: BTreeSet<KeptSlot> = to
                .iter()
                .copied()
                .filter(|p| self.places.kept.contains(p))
                .map(|p| KeptSlot::for_place(p, held, &self.places))
                .collect();
            if let Some(state) = held.open.get_mut(&read) {
                state.holders.extend(to);
                state.add_kept_slots(&extra_slots);
            }
        }
    }

    fn checked(&self, body: &Body, condition: ExprIdx) -> Checked {
        if let Some(AddressCall::Check(address)) = self.calls.get(&condition) {
            let when_false = self.place(*address).into_iter().collect();
            return Checked { when_false, when_true: Vec::new() };
        }
        match body.expr_idx(condition) {
            Expr::UnaryOp { expr, op: UnaryOp::Not } => {
                let Checked { when_true, when_false } = self.checked(body, *expr);
                Checked { when_true: when_false, when_false: when_true }
            }
            Expr::BinaryOp { lhs, rhs, op: BinaryOp::And } => {
                let (mut left, right) = (self.checked(body, *lhs), self.checked(body, *rhs));
                left.when_true.extend(right.when_true);
                Checked { when_true: left.when_true, when_false: Vec::new() }
            }
            Expr::BinaryOp { lhs, rhs, op: BinaryOp::Or } => {
                let (mut left, right) = (self.checked(body, *lhs), self.checked(body, *rhs));
                left.when_false.extend(right.when_false);
                Checked { when_true: Vec::new(), when_false: left.when_false }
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
                    if let Some(place) = self.place(*address).filter(|&p| held.is_open_holder(p)) {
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
                CfgEdgeType::TrueBranch => checked.when_true,
                CfgEdgeType::FalseBranch => checked.when_false,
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
        held.overwrite(&targets, &self.places);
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
        let branches = "Если Флаг Тогда\nСообщить(1);\nКонецЕсли;\n".repeat(3500);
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
