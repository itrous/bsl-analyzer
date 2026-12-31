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
    /// Puts data at the given argument: returns the same address when it is a temp-storage address,
    /// or allocates a new address when it is an owner UUID.
    Put(ExprIdx),
    /// Allocates a fresh temp-storage address on every invocation (1-arg Put or Put with a UUID).
    Allocate,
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
        places.of_expr(body, provider, &calls, expr.to_idx());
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

/// Tracking state of one open read across all paths reaching the current point.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct OpenRead {
    /// Places that hold this read's exact address on EVERY path (must-aliases).
    holders: BTreeSet<Place>,
    /// Kept owners across reaching paths: `None` means some path has no kept owner (leaking);
    /// `Some(paths)` means every path is kept by at least one place in some `s ∈ paths`.
    kept_paths: Option<Vec<BTreeSet<Place>>>,
}

impl OpenRead {
    fn from_holders(holders: BTreeSet<Place>, kept_all: &BTreeSet<Place>, owned: bool) -> Self {
        let mut kept: BTreeSet<Place> =
            holders.iter().copied().filter(|p| kept_all.contains(p)).collect();
        if owned {
            kept.insert(EXTERNALLY_OWNED);
        }
        let kept_paths = (!kept.is_empty()).then(|| vec![kept]);
        Self { holders, kept_paths }
    }

    fn add_kept(&mut self, extra_kept: &BTreeSet<Place>) {
        if extra_kept.is_empty() {
            return;
        }
        match &mut self.kept_paths {
            Some(paths) => {
                for set in paths.iter_mut() {
                    set.extend(extra_kept.iter().copied());
                }
                normalize_kept_paths(paths);
            }
            None => {
                self.kept_paths = Some(vec![extra_kept.clone()]);
            }
        }
    }

    fn overwrite(
        &mut self,
        targets: &[Place],
        places: &Places,
        has_surviving_slot_alias: &impl Fn(Place, &BTreeSet<Place>) -> bool,
    ) {
        self.holders.retain(|place| !places.mentions_any(*place, targets));
        let Some(paths) = &mut self.kept_paths else { return };
        for set in paths.iter_mut() {
            let prev = std::mem::take(set);
            for &place in &prev {
                if !places.mentions_any(place, targets) {
                    set.insert(place);
                } else if !has_surviving_slot_alias(place, &prev) {
                    if let Some(wildcard) = places.degrade_for_index_change(place, targets) {
                        set.insert(wildcard);
                    }
                }
            }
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
fn normalize_kept_paths(paths: &mut Vec<BTreeSet<Place>>) {
    paths.sort();
    paths.dedup();
    let mut minimal: Vec<BTreeSet<Place>> = Vec::with_capacity(paths.len());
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
    left: Option<&Vec<BTreeSet<Place>>>,
    right: Option<&Vec<BTreeSet<Place>>>,
) -> Option<Vec<BTreeSet<Place>>> {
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
        common.retain(|place| set.contains(place));
    }
    (!common.is_empty()).then(|| vec![common])
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Held {
    /// Places that hold one value on EVERY path (must-aliases), two or more in a group.
    same: Vec<BTreeSet<Place>>,
    /// Symmetric pairs `(a, b)` with `a < b` that hold the same value on SOME path (may-aliases).
    may_alias: BTreeSet<(Place, Place)>,
    /// Unreleased reads with their must-holders and per-path kept owners.
    open: BTreeMap<ExprIdx, OpenRead>,
    /// Places holding an address owned by an external platform object on every path.
    owned_places: BTreeSet<Place>,
    /// Places proven to hold a temp-storage address string (not an owner UUID) on every path.
    known_addresses: BTreeSet<Place>,
    /// What the condition evaluated last says on its two branches.
    checked: Checked,
}

/// Places that hold nothing to release when a condition holds and when it does not.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Checked {
    when_true: Vec<Place>,
    when_false: Vec<Place>,
    known_when_true: Vec<Place>,
    known_when_false: Vec<Place>,
}

fn alias_pair(a: Place, b: Place) -> (Place, Place) {
    if a < b {
        (a, b)
    } else {
        (b, a)
    }
}

fn group_in(same: &[BTreeSet<Place>], place: Place) -> BTreeSet<Place> {
    same.iter()
        .find(|group| group.contains(&place))
        .cloned()
        .unwrap_or_else(|| BTreeSet::from([place]))
}

impl Held {
    fn group(&self, place: Place) -> BTreeSet<Place> {
        group_in(&self.same, place)
    }

    fn may_group(&self, place: Place) -> BTreeSet<Place> {
        let mut group = self.group(place);
        for &(a, b) in &self.may_alias {
            if a == place {
                group.insert(b);
            } else if b == place {
                group.insert(a);
            }
        }
        group
    }

    fn container_aliases_with(
        place: Place,
        places: &Places,
        lookup: &impl Fn(Place) -> BTreeSet<Place>,
    ) -> BTreeSet<Place> {
        let mut aliases = lookup(place);
        aliases.insert(place);
        let shape = places.shape(place);
        if shape.head.starts_with('.') {
            if let [object] = shape.parts[..] {
                for alias in Self::container_aliases_with(object, places, lookup) {
                    aliases.extend(places.renamed(place, object, alias));
                }
            }
        } else if shape.head == "[]" {
            if let [object, index] = shape.parts[..] {
                let obj_aliases = Self::container_aliases_with(object, places, lookup);
                let idx_aliases = Self::container_aliases_with(index, places, lookup);
                for &obj_alias in &obj_aliases {
                    for &idx_alias in &idx_aliases {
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

    fn slot_aliases_with(
        place: Place,
        places: &Places,
        lookup: &impl Fn(Place) -> BTreeSet<Place>,
    ) -> BTreeSet<Place> {
        let mut aliases = BTreeSet::from([place]);
        let shape = places.shape(place);
        if shape.head.starts_with('.') {
            if let [object] = shape.parts[..] {
                for alias in Self::container_aliases_with(object, places, lookup) {
                    aliases.extend(places.renamed(place, object, alias));
                }
            }
        } else if shape.head == "[]" {
            if let [object, index] = shape.parts[..] {
                let obj_aliases = Self::container_aliases_with(object, places, lookup);
                let idx_aliases = Self::container_aliases_with(index, places, lookup);
                for &obj_alias in &obj_aliases {
                    for &idx_alias in &idx_aliases {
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

    fn must_slot_aliases(&self, place: Place, places: &Places) -> BTreeSet<Place> {
        Self::slot_aliases_with(place, places, &|p| self.group(p))
    }

    fn may_slot_aliases(&self, place: Place, places: &Places) -> BTreeSet<Place> {
        Self::slot_aliases_with(place, places, &|p| self.may_group(p))
    }

    fn add_may_pair(&mut self, a: Place, b: Place) {
        if a != b {
            self.may_alias.insert(alias_pair(a, b));
        }
    }

    fn read(&mut self, call: ExprIdx, place: Option<Place>, owned_field: bool, places: &Places) {
        let holders = place.map(|place| self.group(place)).unwrap_or_default();
        self.known_addresses.extend(holders.iter().copied());
        let owned = owned_field || holders.iter().any(|p| self.owned_places.contains(p));
        let mut entry = OpenRead::from_holders(holders, &places.kept, owned);
        // A read repeated by a loop before its release answers for the earlier address too.
        if let Some(earlier) = self.open.get(&call) {
            entry.join(earlier);
        }
        self.open.insert(call, entry);
    }

    fn release(&mut self, place: Place) {
        self.open.retain(|_, state| !state.holders.contains(&place));
    }

    /// The places get new values, so whatever is named through them is another place now.
    fn overwrite(&mut self, targets: &[Place], places: &Places) {
        let same = &self.same;
        let has_surviving_slot_alias = |place: Place, prev: &BTreeSet<Place>| {
            Self::slot_aliases_with(place, places, &|p| group_in(same, p)).into_iter().any(
                |alias| {
                    alias != place
                        && prev.contains(&alias)
                        && places.kept.contains(&alias)
                        && !places.mentions_any(alias, targets)
                },
            )
        };
        for state in self.open.values_mut() {
            state.overwrite(targets, places, &has_surviving_slot_alias);
        }
        let stays = |place: &Place| !places.mentions_any(*place, targets);
        for group in &mut self.same {
            group.retain(stays);
        }
        self.same.retain(|group| group.len() > 1);
        self.may_alias.retain(|&(a, b)| stays(&a) && stays(&b));
        self.owned_places.retain(stays);
        self.known_addresses.retain(stays);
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
                    if let Some(place) =
                        self.place(*inner).filter(|p| held.known_addresses.contains(p))
                    {
                        held.release(place);
                    }
                }
            }
            Some(AddressCall::Put(_) | AddressCall::Allocate | AddressCall::Check(_)) | None => {}
        }
    }

    fn assign(&self, body: &Body, target: ExprIdx, value: ExprIdx, held: &mut Held) {
        let Some(target) = self.place(target) else { return };
        let must_targets: Vec<Place> =
            held.must_slot_aliases(target, &self.places).into_iter().collect();
        let may_targets: Vec<Place> =
            held.may_slot_aliases(target, &self.places).into_iter().collect();

        let value_owned_field = self.is_owned_field(body, value);
        let source = match self.calls.get(&value) {
            // Put with a proven temp-storage address overwrites in place and returns that address.
            Some(AddressCall::Put(address)) => {
                self.place(*address).filter(|p| held.known_addresses.contains(p))
            }
            Some(AddressCall::Allocate) => None,
            _ => match body.expr_idx(value) {
                Expr::Path(_) | Expr::Field { .. } | Expr::Index { .. } => self.place(value),
                _ => None,
            },
        };
        let Some(source) = source else {
            held.overwrite(&may_targets, &self.places);
            return;
        };
        if held.group(target).contains(&source) {
            if value_owned_field {
                held.owned_places.extend(must_targets);
            }
            return;
        }
        let source_group = held.group(source);
        let source_is_owned =
            value_owned_field || source_group.iter().any(|p| held.owned_places.contains(p));
        let source_is_known = source_group.iter().any(|p| held.known_addresses.contains(p));

        // The value is computed before the target changes: `А = А.Адрес` loses the object only.
        let sources: Vec<Place> = self.named_through[source as usize]
            .iter()
            .copied()
            .filter(|&place| {
                let through_target =
                    |&t: &Place| self.places.mentions(place, t) && !self.places.mentions(source, t);
                !may_targets.iter().any(through_target)
            })
            .collect();
        let mut must_copies: Vec<(BTreeSet<Place>, BTreeSet<Place>)> = Vec::new();
        let mut may_copies: Vec<(BTreeSet<Place>, BTreeSet<Place>)> = Vec::new();
        for place in sources {
            let must_to: BTreeSet<_> = must_targets
                .iter()
                .filter_map(|&t| self.places.renamed(place, source, t))
                .collect();
            if !must_to.is_empty() {
                must_copies.push((held.group(place), must_to));
            }
            let may_to: BTreeSet<_> =
                may_targets.iter().filter_map(|&t| self.places.renamed(place, source, t)).collect();
            if !may_to.is_empty() {
                may_copies.push((held.may_group(place), may_to));
            }
        }
        let holding: Vec<(ExprIdx, BTreeSet<Place>)> = held
            .open
            .iter()
            .map(|(&read, state)| {
                let to = must_copies.iter().filter(|(from, _)| !from.is_disjoint(&state.holders));
                (read, to.flat_map(|(_, to)| to.iter().copied()).collect())
            })
            .collect();
        let owned_copies: BTreeSet<Place> = must_copies
            .iter()
            .filter(|(from, _)| from.iter().any(|p| held.owned_places.contains(p)))
            .flat_map(|(_, to)| to.iter().copied())
            .collect();
        let known_copies: BTreeSet<Place> = must_copies
            .iter()
            .filter(|(from, _)| from.iter().any(|p| held.known_addresses.contains(p)))
            .flat_map(|(_, to)| to.iter().copied())
            .collect();

        // Kill every place that may have been overwritten, then generate facts for definite targets.
        held.overwrite(&may_targets, &self.places);
        if source_is_owned {
            held.owned_places.extend(must_targets.iter().copied());
        }
        held.owned_places.extend(owned_copies);
        if source_is_known {
            held.known_addresses.extend(must_targets.iter().copied());
        }
        held.known_addresses.extend(known_copies);

        let stays = |place: &Place| !self.places.mentions_any(*place, &may_targets);
        for (from, to) in must_copies {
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
        for (from_may, to_may) in may_copies {
            let surviving: Vec<Place> = from_may.into_iter().filter(stays).collect();
            for &t in &to_may {
                for &f in &surviving {
                    held.add_may_pair(f, t);
                }
            }
            let to_vec: Vec<Place> = to_may.into_iter().collect();
            for (i, &a) in to_vec.iter().enumerate() {
                for &b in &to_vec[i + 1..] {
                    held.add_may_pair(a, b);
                }
            }
        }
        for (read, to) in holding {
            let extra_kept: BTreeSet<Place> =
                to.iter().copied().filter(|p| self.places.kept.contains(p)).collect();
            if let Some(state) = held.open.get_mut(&read) {
                state.holders.extend(to);
                state.add_kept(&extra_kept);
            }
        }
    }

    fn checked(&self, body: &Body, condition: ExprIdx) -> Checked {
        if let Some(AddressCall::Check(address)) = self.calls.get(&condition) {
            let places: Vec<Place> = self.place(*address).into_iter().collect();
            return Checked {
                when_false: places.clone(),
                when_true: Vec::new(),
                known_when_true: places,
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
                    if let Some(place) =
                        self.place(*address).filter(|p| held.known_addresses.contains(p))
                    {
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
