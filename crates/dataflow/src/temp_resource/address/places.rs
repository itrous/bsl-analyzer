use std::collections::BTreeSet;

use hir_def::body::Body;
use hir_def::hir::{Expr, ExprIdx, Stmt};
use rustc_hash::{FxHashMap, FxHashSet};
use stdx::case::CaseExt;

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

    /// After `Копия = Настройки` a field named through one of them belongs to both, so an address
    /// needs a place under the other name as well. Iterates to a bounded fixpoint so transitive
    /// copy chains (`Первая = Настройки; Вторая = Первая; Вторая.Адрес`) are also linked.
    pub(super) fn add_fields_of_copies(
        &mut self,
        body: &Body,
        calls: &FxHashMap<ExprIdx, AddressCall>,
    ) {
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
            if !matches!(
                body.expr_idx(*value),
                Expr::Path(_) | Expr::Field { .. } | Expr::Index { .. }
            ) {
                continue;
            }
            let place = |expr: &ExprIdx| self.by_expr.get(expr).copied().flatten();
            let (Some(target), Some(source)) = (place(target), place(value)) else { continue };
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

    fn insert_relevant(
        &self,
        place: Place,
        relevant: &mut BTreeSet<Place>,
        relevant_fields: &mut FxHashSet<String>,
    ) {
        let mut stack = vec![place];
        while let Some(cur) = stack.pop() {
            if relevant.insert(cur) {
                let shape = self.shape(cur);
                if shape.head.starts_with('.') {
                    relevant_fields.insert(shape.head.clone());
                }
                stack.extend(&shape.parts);
            }
        }
    }

    fn writes_may_be_kept(&self, target: Place, may_be_kept: &FxHashSet<Place>) -> bool {
        if self.kept.contains(&target) {
            return true;
        }
        let shape = self.shape(target);
        (shape.head.starts_with('.') || shape.head == "[]")
            && shape.parts.first().is_some_and(|base| may_be_kept.contains(base))
    }

    fn target_affects_relevant(
        &self,
        mut place: Place,
        relevant: &BTreeSet<Place>,
        relevant_fields: &FxHashSet<String>,
    ) -> bool {
        if relevant.contains(&place) {
            return true;
        }
        loop {
            let shape = self.shape(place);
            if shape.parts.is_empty() {
                return false;
            }
            let step_relevant = shape.head == "[]"
                || (shape.head.starts_with('.') && relevant_fields.contains(&shape.head));
            if !step_relevant {
                return false;
            }
            let base = shape.parts[0];
            if relevant.contains(&base) {
                return true;
            }
            place = base;
        }
    }

    fn may_be_kept(&self, assign_edges: &[(Place, Option<Place>)]) -> FxHashSet<Place> {
        let mut children: Vec<Vec<Place>> = vec![Vec::new(); self.shapes.len()];
        for (idx, shape) in self.shapes.iter().enumerate() {
            if (shape.head.starts_with('.') || shape.head == "[]" || shape.head == "[*]")
                && !shape.parts.is_empty()
            {
                children[shape.parts[0] as usize].push(idx as Place);
            }
        }
        let mut assign_neighbors: Vec<Vec<Place>> = vec![Vec::new(); self.shapes.len()];
        let mut copy_edges: Vec<(Place, Place)> = Vec::new();
        for &(target, value) in assign_edges {
            if let Some(value) = value {
                if target != value {
                    assign_neighbors[target as usize].push(value);
                    assign_neighbors[value as usize].push(target);
                    if !self.mentions(target, value) && !self.mentions(value, target) {
                        copy_edges.push((target, value));
                    }
                }
            }
        }
        copy_edges.sort_unstable();
        copy_edges.dedup();

        let mut may_be_kept: FxHashSet<Place> = self.kept.iter().copied().collect();
        let mut worklist: Vec<Place> = self.kept.iter().copied().collect();
        while let Some(place) = worklist.pop() {
            for &child in &children[place as usize] {
                if may_be_kept.insert(child) {
                    worklist.push(child);
                }
            }
            for &neighbor in &assign_neighbors[place as usize] {
                if may_be_kept.insert(neighbor) {
                    worklist.push(neighbor);
                }
            }
            for &(a, b) in &copy_edges {
                for (from, to) in [(a, b), (b, a)] {
                    if place != from && self.mentions(place, from) {
                        if let Some(renamed) = self.renamed(place, from, to) {
                            if may_be_kept.insert(renamed) {
                                worklist.push(renamed);
                            }
                        }
                    }
                }
            }
        }
        may_be_kept
    }

    /// Places whose alias relations can affect container/index resolution, kept ownership, or
    /// temp-storage operations: seeded from `kept` places, temp-storage calls, return values, and
    /// assignments mutating containers that may alias a kept object, then closed backward along
    /// field-sensitive assignments and extended to synthesized copy/wildcard places.
    /// Must be called after `add_fields_of_copies` and `add_kept_wildcards`.
    pub(super) fn relevant_places(
        &self,
        body: &Body,
        calls: &FxHashMap<ExprIdx, AddressCall>,
        syntactic_count: Place,
    ) -> BTreeSet<Place> {
        let assign_edges: Vec<(Place, Option<Place>)> = body
            .stmts_iter()
            .filter_map(|(_, stmt)| {
                let Stmt::Assign { target, value } = stmt else { return None };
                let target_place = self.by_expr.get(target).copied().flatten()?;
                let value_place = self.by_expr.get(value).copied().flatten();
                Some((target_place, value_place))
            })
            .collect();
        let may_be_kept = self.may_be_kept(&assign_edges);

        let mut relevant = BTreeSet::new();
        let mut relevant_fields = FxHashSet::default();
        for &place in &self.kept {
            if place < syntactic_count {
                self.insert_relevant(place, &mut relevant, &mut relevant_fields);
            }
        }
        for call in calls.values() {
            let expr = match *call {
                AddressCall::Read(e)
                | AddressCall::Release(e)
                | AddressCall::Put(e)
                | AddressCall::Check { address: e, .. } => e,
                AddressCall::Allocate => continue,
            };
            if let Some(Some(place)) = self.by_expr.get(&expr) {
                self.insert_relevant(*place, &mut relevant, &mut relevant_fields);
            }
        }
        for (_, stmt) in body.stmts_iter() {
            if let Stmt::Return { value: Some(value) } = stmt {
                if let Some(Some(place)) = self.by_expr.get(value) {
                    self.insert_relevant(*place, &mut relevant, &mut relevant_fields);
                }
            }
        }
        for &(target, value) in &assign_edges {
            if self.writes_may_be_kept(target, &may_be_kept) {
                self.insert_relevant(target, &mut relevant, &mut relevant_fields);
                if let Some(v) = value {
                    self.insert_relevant(v, &mut relevant, &mut relevant_fields);
                }
            }
        }

        let mut deref_bases = BTreeSet::new();
        for shape in &self.shapes[..syntactic_count as usize] {
            if (shape.head.starts_with('.') || shape.head == "[]") && !shape.parts.is_empty() {
                deref_bases.insert(shape.parts[0]);
            }
        }
        loop {
            let before = deref_bases.len();
            for &(target, value) in &assign_edges {
                if deref_bases.contains(&target) {
                    if let Some(v) = value {
                        deref_bases.insert(v);
                    }
                }
            }
            if deref_bases.len() == before {
                break;
            }
        }

        loop {
            let before = relevant.len();
            for &(target, value) in &assign_edges {
                let value_relevant = value.is_some_and(|v| relevant.contains(&v));
                if self.target_affects_relevant(target, &relevant, &relevant_fields)
                    || (deref_bases.contains(&target) && value_relevant)
                {
                    self.insert_relevant(target, &mut relevant, &mut relevant_fields);
                    if let Some(v) = value {
                        self.insert_relevant(v, &mut relevant, &mut relevant_fields);
                    }
                }
            }
            if relevant.len() == before {
                break;
            }
        }

        loop {
            let before = relevant.len();
            for place in syntactic_count..self.shapes.len() as Place {
                if relevant.contains(&place) {
                    continue;
                }
                let shape = self.shape(place);
                if !shape.parts.is_empty()
                    && shape.parts.iter().all(|p| relevant.contains(p))
                    && (!shape.head.starts_with('.') || relevant_fields.contains(&shape.head))
                {
                    relevant.insert(place);
                }
            }
            if relevant.len() == before {
                break;
            }
        }
        relevant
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
