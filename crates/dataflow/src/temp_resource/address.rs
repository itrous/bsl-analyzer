//! Addresses a body reads data by and has to release: which places hold each address on every
//! path, and which addresses reach the end of the body with nobody left to release them.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use cfg::{CfgEdgeType, ControlFlowGraph};
use hir_def::body::Body;
use hir_def::hir::{BinaryOp, Expr, ExprIdx, Stmt, UnaryOp};
use hir_def::{BindingId, ExprId, IdConversion, StmtId};
use la_arena::RawIdx;
use rustc_hash::FxHashMap;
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

    /// The object answers for the addresses in its fields.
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
    let mut places = Places::default();
    for (expr, _) in body.exprs_iter() {
        places.of_expr(body, provider, expr.to_idx());
    }
    places.add_fields_of_copies(body, &calls);
    let kept = places.kept.clone();
    let named_through = places.named_through();
    let transfer = AddressTransfer { calls, places, named_through };
    let mut solver = DataflowSolver::new(Arc::new(cfg.clone()), body.clone(), transfer);
    solver.set_bottom_factory(|| Addresses(None));
    solver.set_initial_state(Addresses(Some(Held::default())));
    let result = solver.solve()?;
    let Some(Addresses(Some(end))) = result.block_out(cfg.exit()) else {
        return Some(Vec::new());
    };
    Some(
        end.open
            .iter()
            .filter(|(_, holders)| holders.is_disjoint(&kept))
            .map(|(&read, _)| read)
            .collect(),
    )
}

type Place = u32;

/// Copies made in turn of each other name ever longer fields, so the search for them is bounded.
/// Past the bound an address under one more name counts as another address.
const COPIED_FIELDS_LIMIT: usize = 256;

/// The places of a body by their structure, so two spellings of one place are one number.
#[derive(Default)]
struct Places {
    numbers: FxHashMap<Shape, Place>,
    shapes: Vec<Shape>,
    by_expr: FxHashMap<ExprIdx, Option<Place>>,
    /// The places whose value outlives the body.
    kept: BTreeSet<Place>,
}

/// What stands at the top of a place and the places below it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Shape {
    head: String,
    parts: Vec<Place>,
}

impl Places {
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
                if self.kept.contains(&object) || provider.owns_addresses(*base) {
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
    /// needs a place under the other name as well.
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

        let mut added = 0;
        for (_, stmt) in body.stmts_iter() {
            let Stmt::Assign { target, value } = stmt else { continue };
            if !matches!(body.expr_idx(*value), Expr::Path(_) | Expr::Field { .. }) {
                continue;
            }
            let place = |expr: &ExprIdx| self.by_expr.get(expr).copied().flatten();
            let (Some(target), Some(source)) = (place(target), place(value)) else { continue };
            if self.mentions(source, target) || self.mentions(target, source) {
                continue;
            }
            for index in 0..named.len() {
                for (from, to) in [(target, source), (source, target)] {
                    if named[index] == from || !self.mentions(named[index], from) {
                        continue;
                    }
                    let renamed = self.add_renamed(named[index], from, to);
                    if !named.contains(&renamed) {
                        named.push(renamed);
                        added += 1;
                    }
                }
                if added >= COPIED_FIELDS_LIMIT {
                    return;
                }
            }
        }
    }

    /// A field or an element reached without a call.
    fn is_field(&self, place: Place) -> bool {
        !self.shape(place).parts.is_empty() && self.has_no_call(place)
    }

    fn has_no_call(&self, place: Place) -> bool {
        let shape = self.shape(place);
        !shape.head.ends_with("()") && shape.parts.iter().all(|&part| self.has_no_call(part))
    }

    fn add_renamed(&mut self, place: Place, from: Place, to: Place) -> Place {
        if place == from {
            return to;
        }
        let Shape { head, parts } = self.shape(place).clone();
        if parts.is_empty() {
            return place;
        }
        let parts: Vec<_> =
            parts.into_iter().map(|part| self.add_renamed(part, from, to)).collect();
        let object_kept = self.kept.contains(&parts[0]);
        let renamed = self.number(head, parts);
        if object_kept {
            self.kept.insert(renamed);
        }
        renamed
    }

    fn shape(&self, place: Place) -> &Shape {
        &self.shapes[place as usize]
    }

    /// A part always gets its number before the place it belongs to, so the walk ends.
    fn mentions(&self, place: Place, part: Place) -> bool {
        place == part || self.shape(place).parts.iter().any(|&below| self.mentions(below, part))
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
        if place == from {
            return Some(to);
        }
        let shape = self.shape(place);
        if shape.parts.is_empty() {
            return Some(place);
        }
        let parts =
            shape.parts.iter().map(|&part| self.renamed(part, from, to)).collect::<Option<_>>()?;
        self.numbers.get(&Shape { head: shape.head.clone(), parts }).copied()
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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Held {
    /// Places that hold one value on every path, two or more in a group.
    same: Vec<BTreeSet<Place>>,
    /// Unreleased reads with the places that hold the address on every path.
    open: BTreeMap<ExprIdx, BTreeSet<Place>>,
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

    fn read(&mut self, call: ExprIdx, place: Option<Place>) {
        let mut holders = place.map(|place| self.group(place)).unwrap_or_default();
        // A read repeated by a loop before its release answers for the earlier address too.
        if let Some(earlier) = self.open.get(&call) {
            holders.retain(|place| earlier.contains(place));
        }
        self.open.insert(call, holders);
    }

    fn release(&mut self, place: Place) {
        self.open.retain(|_, holders| !holders.contains(&place));
    }

    /// The places get new values, so whatever is named through them is another place now.
    fn overwrite(&mut self, targets: &[Place], places: &Places) {
        let stays = |place: &Place| !targets.iter().any(|&target| places.mentions(*place, target));
        for group in &mut self.same {
            group.retain(stays);
        }
        self.same.retain(|group| group.len() > 1);
        for holders in self.open.values_mut() {
            holders.retain(stays);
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
        for (&read, theirs) in &other.open {
            self.open
                .entry(read)
                .and_modify(|ours| ours.retain(|place| theirs.contains(place)))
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

struct AddressTransfer {
    calls: FxHashMap<ExprIdx, AddressCall>,
    places: Places,
    /// For every place, the places that mention it, itself included.
    named_through: Vec<Vec<Place>>,
}

impl AddressTransfer {
    fn place(&self, expr: ExprIdx) -> Option<Place> {
        self.places.by_expr.get(&expr).copied().flatten()
    }

    fn evaluate(&self, call: ExprIdx, held: &mut Held) {
        match self.calls.get(&call) {
            Some(AddressCall::Read(address)) => held.read(call, self.place(*address)),
            Some(AddressCall::Release(address)) => {
                if let Some(place) = self.place(*address) {
                    held.release(place);
                }
            }
            Some(AddressCall::Put(_) | AddressCall::Check(_)) | None => {}
        }
    }

    fn assign(&self, body: &Body, target: ExprIdx, value: ExprIdx, held: &mut Held) {
        let Some(target) = self.place(target) else { return };
        let mut targets = vec![target];
        // A field is one place under every name of its object.
        let shape = self.places.shape(target);
        if let [object] = shape.parts[..] {
            for alias in held.group(object) {
                targets.extend(self.places.renamed(target, object, alias));
            }
        }
        targets.sort_unstable();
        targets.dedup();

        if let Some(AddressCall::Put(address)) = self.calls.get(&value) {
            let kept =
                self.place(*address).is_some_and(|address| held.group(target).contains(&address));
            if kept {
                return;
            }
        }
        let source = match body.expr_idx(value) {
            Expr::Path(_) | Expr::Field { .. } | Expr::Index { .. } => self.place(value),
            _ => None,
        };
        let Some(source) = source else {
            held.overwrite(&targets, &self.places);
            return;
        };
        if held.group(target).contains(&source) {
            return;
        }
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
            .map(|(&read, holders)| {
                let to = copies.iter().filter(|(from, _)| !from.is_disjoint(holders));
                (read, to.flat_map(|(_, to)| to.iter().copied()).collect())
            })
            .collect();
        held.overwrite(&targets, &self.places);
        for (from, to) in copies {
            let stays =
                |place: &Place| !targets.iter().any(|&target| self.places.mentions(*place, target));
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
            if let Some(holders) = held.open.get_mut(&read) {
                holders.extend(to);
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

impl Transfer<Addresses> for AddressTransfer {
    fn transfer_stmt(&self, stmt_id: RawIdx, state: &Addresses, body: &Body) -> Addresses {
        let mut next = state.clone();
        let Some(held) = &mut next.0 else { return next };
        let stmt = StmtId::from_raw(stmt_id);
        walk_stmt_subexprs(body, stmt, &mut |expr| self.evaluate(expr, held));
        match body.stmt(stmt) {
            Stmt::Assign { target, value } => self.assign(body, *target, *value, held),
            // The caller answers for an address it receives.
            Stmt::Return { value: Some(value) } => {
                if let Some(place) = self.place(*value) {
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
            walk_expr(body, expr_id.to_idx(), &mut |expr| self.evaluate(expr, held));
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
