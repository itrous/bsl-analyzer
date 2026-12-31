//! Addresses a body reads data by and has to release: which places hold each address on every
//! path, and which addresses reach the end of the body with nobody left to release them.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use cfg::{CfgEdgeType, ControlFlowGraph};
use hir_def::body::Body;
use hir_def::hir::{BinaryOp, Expr, ExprIdx, Stmt, UnaryOp};
use hir_def::{BindingId, ExprId, IdConversion, StmtId};
use la_arena::RawIdx;
use rustc_hash::{FxHashMap, FxHashSet};
use stdx::case::CaseExt;

use super::{walk_expr, walk_stmt_subexprs};
use crate::{DataflowSolver, Lattice, Transfer};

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

type Place = u32;

/// Sentinel kept place representing ownership by a platform object (such as a details description)
/// evaluated flow-sensitively at the read or copy site. Never overwritten by assignments.
const EXTERNALLY_OWNED: Place = 0;

/// Copies made in turn of each other name ever longer fields, so the search for them is bounded.
/// Past the bound an address under one more name counts as another address.
const COPIED_FIELDS_LIMIT: usize = 256;

/// Caps DAG traversal work during copy-field synthesis so shared subexpressions cannot explode.
const MAX_RENAME_STEPS: usize = 4096;

/// Maximum distinct kept-owner alternatives tracked per open read across joined branches.
const MAX_KEPT_PATHS: usize = 16;

/// The places of a body by their structure, so two spellings of one place are one number.
struct Places {
    numbers: FxHashMap<Shape, Place>,
    shapes: Vec<Shape>,
    by_expr: FxHashMap<ExprIdx, Option<Place>>,
    /// The places whose value outlives the body (module/form/object state and their sub-places,
    /// plus `EXTERNALLY_OWNED`).
    kept: BTreeSet<Place>,
}

/// What stands at the top of a place and the places below it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Shape {
    head: String,
    parts: Vec<Place>,
}

impl Places {
    fn new() -> Self {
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

    fn of_expr(
        &mut self,
        body: &Body,
        provider: &dyn AddressProvider,
        expr: ExprIdx,
    ) -> Option<Place> {
        if let Some(&known) = self.by_expr.get(&expr) {
            return known;
        }
        let place = self.build(body, provider, expr);
        self.by_expr.insert(expr, place);
        place
    }

    fn build(
        &mut self,
        body: &Body,
        provider: &dyn AddressProvider,
        expr: ExprIdx,
    ) -> Option<Place> {
        match body.expr_idx(expr) {
            Expr::Path(name) if provider.is_state(expr) => Some(self.state(name.as_str())),
            Expr::Path(name) => Some(self.number(local_name(name.as_str()), Vec::new())),
            Expr::Field { base, field } if provider.is_state_member(*base, field.as_str()) => {
                Some(self.state(field.as_str()))
            }
            Expr::Field { base, field } => {
                let object = self.of_expr(body, provider, *base)?;
                let place = self.number(format!(".{}", field.as_str().fold_lower()), vec![object]);
                if self.kept.contains(&object) {
                    self.kept.insert(place);
                }
                Some(place)
            }
            Expr::Index { base, index } => {
                let object = self.of_expr(body, provider, *base)?;
                let index = self.of_expr(body, provider, *index)?;
                let place = self.number("[]".to_owned(), vec![object, index]);
                if self.kept.contains(&object) {
                    self.kept.insert(place);
                }
                Some(place)
            }
            // A repeated call with the same arguments is taken for the same address.
            Expr::Call { callee, args } => {
                let mut parts = vec![self.of_expr(body, provider, *callee)?];
                for &arg in args.iter() {
                    parts.push(self.of_expr(body, provider, arg)?);
                }
                Some(self.number("()".to_owned(), parts))
            }
            Expr::MethodCall { receiver, method, args } => {
                let mut parts = vec![self.of_expr(body, provider, *receiver)?];
                for &arg in args.iter() {
                    parts.push(self.of_expr(body, provider, arg)?);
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

    /// After `Копия = Настройки` a field named through one of them belongs to both, so an address
    /// needs a place under the other name as well. Iterates to a bounded fixpoint so transitive
    /// copy chains (`Первая = Настройки; Вторая = Первая; Вторая.Адрес`) are also linked.
    fn add_fields_of_copies(&mut self, body: &Body, calls: &FxHashMap<ExprIdx, AddressCall>) {
        let addresses = calls.values().map(|call| match *call {
            AddressCall::Read(address)
            | AddressCall::Release(address)
            | AddressCall::Put(address)
            | AddressCall::Check(address) => address,
        });
        let assigned = body
            .stmts_iter()
            .filter_map(|(_, stmt)| match stmt {
                Stmt::Assign { target, value } => Some([*target, *value]),
                _ => None,
            })
            .flatten();
        let mut named: Vec<Place> = addresses
            .chain(assigned)
            .filter_map(|expr| self.by_expr.get(&expr).copied().flatten())
            .filter(|&place| self.is_field(place))
            .collect();
        named.sort_unstable();
        named.dedup();
        let mut named_set: FxHashSet<Place> = named.iter().copied().collect();

        let mut copy_edges: Vec<(Place, Place)> = Vec::new();
        for (_, stmt) in body.stmts_iter() {
            let Stmt::Assign { target, value } = stmt else { continue };
            let rhs_expr = match calls.get(value) {
                Some(AddressCall::Put(address)) => *address,
                _ if matches!(
                    body.expr_idx(*value),
                    Expr::Path(_) | Expr::Field { .. } | Expr::Index { .. }
                ) =>
                {
                    *value
                }
                _ => continue,
            };
            let place = |expr: &ExprIdx| self.by_expr.get(expr).copied().flatten();
            let (Some(target), Some(source)) = (place(target), place(&rhs_expr)) else { continue };
            if self.mentions(source, target) || self.mentions(target, source) {
                continue;
            }
            copy_edges.push((target, source));
        }
        copy_edges.sort_unstable();
        copy_edges.dedup();

        let mut added = 0;
        let mut steps = 0;
        loop {
            let before = named.len();
            for &(target, source) in &copy_edges {
                let mut index = 0;
                while index < named.len() {
                    let place = named[index];
                    index += 1;
                    for (from, to) in [(target, source), (source, target)] {
                        if place == from || !self.mentions(place, from) {
                            continue;
                        }
                        let mut memo = FxHashMap::default();
                        let Some(renamed) =
                            self.add_renamed(place, from, to, &mut memo, &mut steps)
                        else {
                            return;
                        };
                        if named_set.insert(renamed) {
                            named.push(renamed);
                            added += 1;
                            if added >= COPIED_FIELDS_LIMIT {
                                return;
                            }
                        }
                    }
                }
            }
            if named.len() == before {
                break;
            }
        }
    }

    /// Pre-allocates a wildcard element place `container[*]` for every container of a kept
    /// indexed place, so changing an index variable preserves container ownership without
    /// growing the place table during solving.
    fn add_kept_wildcards(&mut self) {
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
    fn is_field(&self, place: Place) -> bool {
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

    fn shape(&self, place: Place) -> &Shape {
        &self.shapes[place as usize]
    }

    /// Iterative DAG reachability so shared subexpressions are visited at most once.
    fn mentions(&self, place: Place, part: Place) -> bool {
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

    fn mentions_any(&self, place: Place, targets: &[Place]) -> bool {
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

    /// True when `place` itself or any container along its owner chain (`parts[0]`) is in
    /// `targets` — unlike `mentions_any`, ignores changes to index expressions (`parts[1]`).
    fn container_overwritten(&self, mut place: Place, targets: &[Place]) -> bool {
        loop {
            if targets.contains(&place) {
                return true;
            }
            let shape = self.shape(place);
            if matches!(shape.head.as_str(), "[]" | "[*]") || shape.head.starts_with('.') {
                if let Some(&container) = shape.parts.first() {
                    place = container;
                    continue;
                }
            }
            return false;
        }
    }

    /// When a kept place mentions `targets` only inside an index expression (not its own
    /// container chain), degrades it to the enclosing container's wildcard element `container[*]`.
    fn degrade_for_index_change(&self, place: Place, targets: &[Place]) -> Option<Place> {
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

    fn named_through(&self) -> Vec<Vec<Place>> {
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
    fn renamed(&self, place: Place, from: Place, to: Place) -> Option<Place> {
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

fn local_name(name: &str) -> String {
    format!("local {}", name.fold_lower())
}

fn state_name(name: &str) -> String {
    format!("state {}", name.fold_lower())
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
    fn from_holders(holders: BTreeSet<Place>, kept: &BTreeSet<Place>, owned: bool) -> Self {
        let mut kept_set: BTreeSet<Place> =
            holders.iter().copied().filter(|p| kept.contains(p)).collect();
        if owned {
            kept_set.insert(EXTERNALLY_OWNED);
        }
        let kept_paths = (!kept_set.is_empty()).then(|| vec![kept_set]);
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

    fn overwrite(&mut self, targets: &[Place], places: &Places) {
        self.holders.retain(|place| !places.mentions_any(*place, targets));
        let Some(paths) = &mut self.kept_paths else { return };
        for set in paths.iter_mut() {
            let mut next = BTreeSet::new();
            for &place in set.iter() {
                if place == EXTERNALLY_OWNED {
                    next.insert(place);
                } else if places.container_overwritten(place, targets) {
                    // Storage itself was overwritten; ownership through this place is lost.
                } else if places.mentions_any(place, targets) {
                    // Only an index variable changed; keep ownership on the enclosing container.
                    if let Some(wildcard) = places.degrade_for_index_change(place, targets) {
                        next.insert(wildcard);
                    }
                } else {
                    next.insert(place);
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
        common.retain(|p| set.contains(p));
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

    fn read(&mut self, call: ExprIdx, place: Option<Place>, owned_field: bool, places: &Places) {
        let holders = place.map(|place| self.group(place)).unwrap_or_default();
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
        let stays = |place: &Place| !places.mentions_any(*place, targets);
        for group in &mut self.same {
            group.retain(stays);
        }
        self.same.retain(|group| group.len() > 1);
        self.owned_places.retain(stays);
        for state in self.open.values_mut() {
            state.overwrite(targets, places);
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
                let target_expr = match self.calls.get(address) {
                    Some(AddressCall::Put(inner)) => *inner,
                    _ => *address,
                };
                if let Some(place) = self.place(target_expr) {
                    held.release(place);
                }
            }
            Some(AddressCall::Put(_) | AddressCall::Check(_)) | None => {}
        }
    }

    fn expand_targets(&self, target: Place, held: &Held) -> Vec<Place> {
        let mut targets = vec![target];
        let shape = self.places.shape(target);
        if shape.head.starts_with('.') {
            if let [object] = shape.parts[..] {
                for alias in held.group(object) {
                    targets.extend(self.places.renamed(target, object, alias));
                }
            }
        } else if shape.head == "[]" {
            if let [object, index] = shape.parts[..] {
                for obj_alias in held.group(object) {
                    for idx_alias in held.group(index) {
                        if let Some(&aliased) = self.places.numbers.get(&Shape {
                            head: "[]".to_owned(),
                            parts: vec![obj_alias, idx_alias],
                        }) {
                            targets.push(aliased);
                        }
                    }
                }
            }
        }
        targets.sort_unstable();
        targets.dedup();
        targets
    }

    fn assign(&self, body: &Body, target: ExprIdx, value: ExprIdx, held: &mut Held) {
        let Some(target) = self.place(target) else { return };
        let targets = self.expand_targets(target, held);

        let value_expr = match self.calls.get(&value) {
            Some(AddressCall::Put(address)) => *address,
            _ => value,
        };
        let value_owned_field = self.is_owned_field(body, value_expr);
        let source = match body.expr_idx(value_expr) {
            Expr::Path(_) | Expr::Field { .. } | Expr::Index { .. } => self.place(value_expr),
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
        held.overwrite(&targets, &self.places);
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
            if let Some(state) = held.open.get_mut(&read) {
                let extra_kept: BTreeSet<Place> =
                    to.iter().copied().filter(|p| self.places.kept.contains(p)).collect();
                state.holders.extend(to);
                state.add_kept(&extra_kept);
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
                let ret_expr = match self.calls.get(value) {
                    Some(AddressCall::Put(address)) => *address,
                    _ => *value,
                };
                if let Some(place) = self.place(ret_expr) {
                    held.release(place);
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
