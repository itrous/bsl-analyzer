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

    fn copy_edges(&self, body: &Body) -> Vec<(Place, Place)> {
        let mut edges: Vec<(Place, Place)> = Vec::new();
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
            if target == source || self.mentions(source, target) || self.mentions(target, source) {
                continue;
            }
            edges.push((target, source));
        }
        edges.sort_unstable();
        edges.dedup();
        edges
    }

    fn connected_to_roots(
        &self,
        body: &Body,
        calls: &FxHashMap<ExprIdx, AddressCall>,
    ) -> FxHashSet<Place> {
        let mut adj: Vec<Vec<Place>> = vec![Vec::new(); self.shapes.len()];
        for (idx, shape) in self.shapes.iter().enumerate() {
            let place = idx as Place;
            for &part in &shape.parts {
                adj[place as usize].push(part);
                adj[part as usize].push(place);
            }
        }
        for (_, stmt) in body.stmts_iter() {
            if let Stmt::Assign { target, value } = stmt {
                if let (Some(t), Some(v)) = (
                    self.by_expr.get(target).copied().flatten(),
                    self.by_expr.get(value).copied().flatten(),
                ) {
                    adj[t as usize].push(v);
                    adj[v as usize].push(t);
                }
            }
        }
        let mut connected = FxHashSet::default();
        let mut worklist = Vec::new();
        let mut seed = |place: Place| {
            if connected.insert(place) {
                worklist.push(place);
            }
        };
        for &place in &self.kept {
            seed(place);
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
                seed(*place);
            }
        }
        for (_, stmt) in body.stmts_iter() {
            if let Stmt::Return { value: Some(value) } = stmt {
                if let Some(Some(place)) = self.by_expr.get(value) {
                    seed(*place);
                }
            }
        }
        while let Some(place) = worklist.pop() {
            for &neighbor in &adj[place as usize] {
                if connected.insert(neighbor) {
                    worklist.push(neighbor);
                }
            }
        }
        connected
    }

    /// After `Копия = Настройки` a field named through one of them belongs to both, so an address
    /// needs a place under the other name as well. Expands breadth-first over the component
    /// connected to kept state and temp-storage operations (prioritizing edges touching kept
    /// places) so unrelated copy chains cannot exhaust the synthesis budget before owner copies.
    pub(super) fn add_fields_of_copies(
        &mut self,
        body: &Body,
        calls: &FxHashMap<ExprIdx, AddressCall>,
    ) {
        let connected = self.connected_to_roots(body, calls);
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
            .filter(|&place| connected.contains(&place) && self.is_field(place))
            .collect();
        named.sort_unstable();
        named.dedup();
        let mut named_set: FxHashSet<Place> = named.iter().copied().collect();

        let mut copy_edges: Vec<(Place, Place)> = self
            .copy_edges(body)
            .into_iter()
            .filter(|&(t, s)| connected.contains(&t) && connected.contains(&s))
            .collect();
        copy_edges.sort_unstable_by_key(|&(t, s)| {
            (!(self.kept.contains(&t) || self.kept.contains(&s)), t, s)
        });

        let mut added = 0;
        let mut steps = 0;
        loop {
            let before = named.len();
            for &(target, source) in &copy_edges {
                for index in 0..before {
                    let place = named[index];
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

    fn insert_with_parts(&self, place: Place, set: &mut BTreeSet<Place>) {
        let mut stack = vec![place];
        while let Some(cur) = stack.pop() {
            if set.insert(cur) {
                stack.extend(&self.shape(cur).parts);
            }
        }
    }

    fn is_container_prefix(&self, mut place: Place, prefix: Place) -> bool {
        loop {
            let shape = self.shape(place);
            if !(shape.head.starts_with('.') || shape.head == "[]" || shape.head == "[*]")
                || shape.parts.is_empty()
            {
                return false;
            }
            let base = shape.parts[0];
            if base == prefix {
                return true;
            }
            place = base;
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

    fn is_relevant_write(&self, mut place: Place, relevant: &BTreeSet<Place>) -> bool {
        if relevant.contains(&place) {
            return true;
        }
        loop {
            let shape = self.shape(place);
            if shape.head != "[]" || shape.parts.is_empty() {
                return false;
            }
            let base = shape.parts[0];
            if relevant.contains(&base) {
                return true;
            }
            place = base;
        }
    }

    /// Directed two-phase kept-object reachability: first backward (`flows_to_kept`) to find
    /// local containers written into state, then forward (`may_be_kept`) to find places that can
    /// hold a kept object. Avoids undirected merges across unrelated sources assigned to the same
    /// temporary variable (`Рабочий = Настройки; Рабочий = Пакет`).
    fn may_be_kept(
        &self,
        copy_edges: &[(Place, Place)],
        syntactic_count: Place,
    ) -> FxHashSet<Place> {
        let mut children: Vec<Vec<Place>> = vec![Vec::new(); self.shapes.len()];
        for (idx, shape) in self.shapes.iter().enumerate() {
            if (shape.head.starts_with('.') || shape.head == "[]" || shape.head == "[*]")
                && !shape.parts.is_empty()
            {
                children[shape.parts[0] as usize].push(idx as Place);
            }
        }
        let mut sources_of: Vec<Vec<Place>> = vec![Vec::new(); self.shapes.len()];
        let mut targets_of: Vec<Vec<Place>> = vec![Vec::new(); self.shapes.len()];
        for &(target, source) in copy_edges {
            sources_of[target as usize].push(source);
            targets_of[source as usize].push(target);
        }

        let mut flows_to_kept: FxHashSet<Place> =
            self.kept.iter().copied().filter(|&p| p < syntactic_count).collect();
        let mut worklist: Vec<Place> = flows_to_kept.iter().copied().collect();
        while let Some(place) = worklist.pop() {
            for &child in &children[place as usize] {
                if flows_to_kept.insert(child) {
                    worklist.push(child);
                }
            }
            for &src in &sources_of[place as usize] {
                if flows_to_kept.insert(src) {
                    worklist.push(src);
                }
            }
            for &(target, source) in copy_edges {
                if place != target && self.mentions(place, target) {
                    if let Some(renamed) = self.renamed(place, target, source) {
                        if flows_to_kept.insert(renamed) {
                            worklist.push(renamed);
                        }
                    }
                }
            }
        }

        let mut may_be_kept = flows_to_kept;
        let mut written_kept: FxHashSet<Place> = FxHashSet::default();
        let mut worklist: Vec<Place> = may_be_kept.iter().copied().collect();
        let mut written_worklist: Vec<Place> = Vec::new();
        while !worklist.is_empty() || !written_worklist.is_empty() {
            while let Some(place) = worklist.pop() {
                for &child in &children[place as usize] {
                    if may_be_kept.insert(child) {
                        worklist.push(child);
                    }
                }
                for &dst in &targets_of[place as usize] {
                    if may_be_kept.insert(dst) {
                        worklist.push(dst);
                    }
                    if written_kept.insert(dst) {
                        written_worklist.push(dst);
                    }
                }
                for &(target, source) in copy_edges {
                    if place != source && self.mentions(place, source) {
                        if let Some(renamed) = self.renamed(place, source, target) {
                            if may_be_kept.insert(renamed) {
                                worklist.push(renamed);
                            }
                        }
                    }
                }
            }
            while let Some(place) = written_worklist.pop() {
                for &(target, source) in copy_edges {
                    if place != target && self.mentions(place, target) {
                        if let Some(renamed) = self.renamed(place, target, source) {
                            if written_kept.insert(renamed) {
                                written_worklist.push(renamed);
                            }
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
    /// temp-storage operations: seeded from syntactic `kept` places, temp-storage calls, return
    /// values, and writes into containers that may alias a kept object, then closed via exact
    /// backward assignments and copy-edge renamings (plus kept wildcards).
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
        let copy_edges = self.copy_edges(body);
        let may_be_kept = self.may_be_kept(&copy_edges, syntactic_count);

        let mut relevant = BTreeSet::new();
        for &place in &self.kept {
            if place < syntactic_count {
                self.insert_with_parts(place, &mut relevant);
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
                self.insert_with_parts(*place, &mut relevant);
            }
        }
        for (_, stmt) in body.stmts_iter() {
            if let Stmt::Return { value: Some(value) } = stmt {
                if let Some(Some(place)) = self.by_expr.get(value) {
                    self.insert_with_parts(*place, &mut relevant);
                }
            }
        }
        for &(target, value) in &assign_edges {
            if self.writes_may_be_kept(target, &may_be_kept) {
                self.insert_with_parts(target, &mut relevant);
                if let Some(v) = value {
                    self.insert_with_parts(v, &mut relevant);
                }
            }
        }

        let mut deref_bases: FxHashSet<Place> = FxHashSet::default();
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
            let snapshot: Vec<Place> = deref_bases.iter().copied().collect();
            for place in snapshot {
                for &(a, b) in &copy_edges {
                    for (from, to) in [(a, b), (b, a)] {
                        if place != from && self.is_container_prefix(place, from) {
                            if let Some(renamed) = self.renamed(place, from, to) {
                                deref_bases.insert(renamed);
                            }
                        }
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
                if self.is_relevant_write(target, &relevant) {
                    self.insert_with_parts(target, &mut relevant);
                    if let Some(v) = value {
                        self.insert_with_parts(v, &mut relevant);
                    }
                }
            }
            let snapshot: Vec<Place> = relevant.iter().copied().collect();
            for place in snapshot {
                for &(target, source) in &copy_edges {
                    if place != target && self.mentions(place, target) {
                        if let Some(renamed) = self.renamed(place, target, source) {
                            self.insert_with_parts(renamed, &mut relevant);
                        }
                    }
                    if deref_bases.contains(&target) && self.is_container_prefix(place, source) {
                        if let Some(renamed) = self.renamed(place, source, target) {
                            self.insert_with_parts(renamed, &mut relevant);
                        }
                    }
                }
            }
            if relevant.len() == before {
                break;
            }
        }

        for place in syntactic_count..self.shapes.len() as Place {
            let shape = self.shape(place);
            if shape.head == "[*]" && shape.parts.iter().all(|p| relevant.contains(p)) {
                relevant.insert(place);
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
