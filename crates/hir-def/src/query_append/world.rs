//! Concrete abstract execution worlds for [`super::appended_query_texts`].

use indexmap::IndexMap;
use intern::NormName;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::common_module_ref::EnvScope;
use crate::query_text::{LexTailState, PathKey};

/// Maximum distinct live worlds kept across sequential branches and ternaries.
///
/// shortcut: caps combinatorial path explosion (`2^N`) by covering every reachable branch and
/// predecessor world up to `MAX_WORLDS` (preferring lexically-clean tails), keeping emitted
/// query texts `O(N)` in total bytes without fabricating unreachable prefixes.
pub(super) const MAX_WORLDS: usize = 8;

/// Sentinel origin for worlds revived by `Перейти` inside a branch rather than descending from
/// an entry world of the enclosing control-flow statement.
pub(super) const NO_ORIGIN: u8 = u8::MAX;

pub(super) type QueryObjId = u32;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct QueryText {
    pub(super) text: String,
    pub(super) lex_tail: LexTailState,
    /// A later assignment added to the text.
    pub(super) appended: bool,
}

impl QueryText {
    pub(super) fn new(text: String, appended: bool) -> Self {
        let lex_tail = LexTailState::of(&text);
        Self { text, lex_tail, appended }
    }

    pub(super) fn push_str(&mut self, suffix: &str) {
        self.text.push_str(suffix);
        self.lex_tail.advance(suffix);
        self.appended = true;
    }
}

/// One concrete abstract execution world: every variable holds at most one query text, every
/// `Query`-typed path references at most one mutable [`QueryObjId`], and every local variable
/// is either definitely defined or not.
#[derive(Clone)]
pub(super) struct World {
    pub(super) env: EnvScope,
    /// Query texts held in ordinary variables or non-Query object properties (`Текст`, `Данные.Текст`).
    pub(super) vars: IndexMap<PathKey, QueryText>,
    /// Paths referencing a platform `Query` instance (`Новый Запрос`) in this world.
    pub(super) queries: FxHashMap<PathKey, QueryObjId>,
    /// Mutable `.Текст`/`.Text` cell of each live `Query` instance in this world.
    pub(super) query_texts: IndexMap<QueryObjId, QueryText>,
    /// Local variables guaranteed to be initialized (params, `Перем`, prior assignments).
    pub(super) defined_locals: FxHashSet<NormName>,
    /// Stack of predecessor-world indices for each active enclosing control-flow merge scope.
    pub(super) origins: Vec<u8>,
}

impl World {
    pub(super) fn new(env: EnvScope, params: &[NormName], origin_depth: usize) -> Self {
        let mut defined_locals = FxHashSet::default();
        defined_locals.extend(params.iter().copied());
        Self {
            env,
            vars: IndexMap::new(),
            queries: FxHashMap::default(),
            query_texts: IndexMap::new(),
            defined_locals,
            origins: vec![NO_ORIGIN; origin_depth],
        }
    }

    pub(super) fn origin_at(&self, depth: usize) -> Option<usize> {
        self.origins.get(depth).copied().filter(|&o| o != NO_ORIGIN).map(usize::from)
    }

    pub(super) fn has_open_tail(&self) -> bool {
        self.vars.values().any(|q| q.lex_tail.is_open())
            || self.query_texts.values().any(|q| q.lex_tail.is_open())
    }

    pub(super) fn has_appended_text(&self) -> bool {
        self.vars.values().chain(self.query_texts.values()).any(|q| q.appended)
    }

    /// Structural equality up to [`QueryObjId`] renaming so branches that independently
    /// construct identical `Query` alias graphs deduplicate cleanly.
    pub(super) fn same_state(&self, other: &Self) -> bool {
        if self.vars != other.vars
            || self.defined_locals != other.defined_locals
            || self.queries.len() != other.queries.len()
            || self.query_texts.len() != other.query_texts.len()
        {
            return false;
        }
        if self.queries.is_empty() {
            return true;
        }
        let mut a_to_b: FxHashMap<QueryObjId, QueryObjId> = FxHashMap::default();
        let mut b_to_a: FxHashMap<QueryObjId, QueryObjId> = FxHashMap::default();
        for (path, &id_a) in &self.queries {
            let Some(&id_b) = other.queries.get(path) else {
                return false;
            };
            if let Some(&prev_b) = a_to_b.get(&id_a) {
                if prev_b != id_b {
                    return false;
                }
            } else {
                if b_to_a.insert(id_b, id_a).is_some() {
                    return false;
                }
                a_to_b.insert(id_a, id_b);
                if self.query_texts.get(&id_a) != other.query_texts.get(&id_b) {
                    return false;
                }
            }
        }
        true
    }

    pub(super) fn query_obj_referenced(&self, obj_id: QueryObjId) -> bool {
        self.queries.values().any(|&id| id == obj_id)
    }
}

pub(super) struct ExitBucket<'a> {
    pub(super) worlds: &'a mut Vec<World>,
    /// `origins` length of worlds inside the owning `While`/`For`/`Try` scope.
    pub(super) origin_depth: usize,
    pub(super) origin_count: usize,
}

impl ExitBucket<'_> {
    pub(super) fn reborrow(&mut self) -> ExitBucket<'_> {
        ExitBucket {
            worlds: self.worlds,
            origin_depth: self.origin_depth,
            origin_count: self.origin_count,
        }
    }
}

#[derive(Default)]
pub(super) struct WalkTargets<'a> {
    /// Post-loop worlds accumulated from `Прервать`.
    pub(super) break_exit: Option<ExitBucket<'a>>,
    /// Post-loop worlds accumulated from `Продолжить`.
    pub(super) continue_exit: Option<ExitBucket<'a>>,
    /// Exception-handler entry worlds accumulated from `ВызватьИсключение` and throwing ops.
    pub(super) except_entry: Option<ExitBucket<'a>>,
}

impl WalkTargets<'_> {
    pub(super) fn reborrow(&mut self) -> WalkTargets<'_> {
        WalkTargets {
            break_exit: self.break_exit.as_mut().map(ExitBucket::reborrow),
            continue_exit: self.continue_exit.as_mut().map(ExitBucket::reborrow),
            except_entry: self.except_entry.as_mut().map(ExitBucket::reborrow),
        }
    }
}

pub(super) fn narrow_worlds(entry: &[World], env: EnvScope) -> Vec<World> {
    entry
        .iter()
        .filter_map(|w| {
            let narrowed = w.env.intersect(env);
            if narrowed.is_dead() {
                return None;
            }
            let mut cloned = w.clone();
            cloned.env = narrowed;
            Some(cloned)
        })
        .collect()
}

fn push_or_union_world(list: &mut Vec<World>, world: World) {
    if world.env.is_dead() {
        return;
    }
    if let Some(existing) = list.iter_mut().find(|w| w.same_state(&world)) {
        existing.env = existing.env.union(world.env);
    } else {
        list.push(world);
    }
}

/// Selects up to [`MAX_WORLDS`] live worlds across `branches`, guaranteeing coverage of every
/// branch (up to `MAX_WORLDS`) and every predecessor origin `0..origin_count`, preferring
/// worlds with lexically-clean query tails so an open comment/quote on one branch never
/// crowds out clean paths.
pub(super) fn select_worlds(
    branches: Vec<Vec<World>>,
    origin_depth: Option<usize>,
    origin_count: usize,
) -> (Vec<World>, Vec<World>) {
    let mut all_unique: Vec<World> = Vec::new();
    for branch in &branches {
        for w in branch {
            push_or_union_world(&mut all_unique, w.clone());
        }
    }
    if all_unique.len() <= MAX_WORLDS {
        return (all_unique, Vec::new());
    }

    let branch_count = branches.len();
    let origin_slots = if origin_depth.is_some() { origin_count.min(MAX_WORLDS) } else { 0 };
    let mut used: Vec<Vec<bool>> = branches.iter().map(|b| vec![false; b.len()]).collect();
    let mut covered_branch = vec![false; branch_count];
    let mut covered_clean_branch = vec![false; branch_count];
    let mut covered_origin = vec![false; origin_slots];
    let mut selected: Vec<World> = Vec::with_capacity(MAX_WORLDS);

    let world_origin = |w: &World| origin_depth.and_then(|d| w.origin_at(d));

    let pick_from_branch = |b: usize,
                            want_clean: Option<bool>,
                            want_origin: Option<usize>,
                            only_uncovered_origin: bool,
                            used: &mut [Vec<bool>],
                            covered_origin: &[bool]|
     -> Option<usize> {
        branches[b].iter().enumerate().position(|(idx, w)| {
            if used[b][idx] {
                return false;
            }
            if let Some(clean) = want_clean {
                if w.has_open_tail() == clean {
                    return false;
                }
            }
            let origin = world_origin(w);
            if let Some(expected) = want_origin {
                if origin != Some(expected) {
                    return false;
                }
            }
            !(only_uncovered_origin
                && origin.is_some_and(|o| o < covered_origin.len() && covered_origin[o]))
        })
    };

    // Pass 1: give every branch (up to `MAX_WORLDS`) one representative, ordering branches
    // with the fewest clean worlds first so a branch with a unique clean predecessor is not
    // starved by a branch that has many clean choices, while keeping every origin distinct
    // until all origins are covered.
    let mut pass1_order: Vec<(usize, usize)> = (0..branch_count)
        .map(|b| (b, branches[b].iter().filter(|w| !w.has_open_tail()).count()))
        .collect();
    pass1_order.sort_by_key(|&(b, clean_count)| (clean_count == 0, clean_count, b));

    for (b, _) in pass1_order {
        if selected.len() >= MAX_WORLDS {
            break;
        }
        let picked = pick_from_branch(b, Some(true), None, true, &mut used, &covered_origin)
            .or_else(|| pick_from_branch(b, None, None, true, &mut used, &covered_origin))
            .or_else(|| pick_from_branch(b, Some(true), None, false, &mut used, &covered_origin))
            .or_else(|| pick_from_branch(b, None, None, false, &mut used, &covered_origin));
        if let Some(idx) = picked {
            used[b][idx] = true;
            covered_branch[b] = true;
            if !branches[b][idx].has_open_tail() {
                covered_clean_branch[b] = true;
            }
            if let Some(origin) = world_origin(&branches[b][idx]) {
                if origin < covered_origin.len() {
                    covered_origin[origin] = true;
                }
            }
            push_or_union_world(&mut selected, branches[b][idx].clone());
        }
    }

    // Pass 2: cover every remaining uncovered predecessor origin, preferring clean worlds and
    // rotating across branches so branches share origins evenly.
    let mut branch_cursor = 0usize;
    for origin in 0..origin_slots {
        if selected.len() >= MAX_WORLDS {
            break;
        }
        if covered_origin[origin] {
            continue;
        }
        let mut found = None;
        for clean_pref in [Some(true), None] {
            for offset in 0..branch_count {
                let b = (branch_cursor + offset) % branch_count;
                if let Some(idx) =
                    pick_from_branch(b, clean_pref, Some(origin), false, &mut used, &covered_origin)
                {
                    found = Some((b, idx));
                    branch_cursor = (b + 1) % branch_count;
                    break;
                }
            }
            if found.is_some() {
                break;
            }
        }
        if let Some((b, idx)) = found {
            used[b][idx] = true;
            covered_branch[b] = true;
            if !branches[b][idx].has_open_tail() {
                covered_clean_branch[b] = true;
            }
            covered_origin[origin] = true;
            push_or_union_world(&mut selected, branches[b][idx].clone());
        }
    }

    // Pass 2.5: if spare slots remain, give any branch that only got an open-tail world
    // a clean representative before filling round-robin.
    for b in 0..branch_count {
        if selected.len() >= MAX_WORLDS {
            break;
        }
        if covered_clean_branch[b] {
            continue;
        }
        if let Some(idx) = pick_from_branch(b, Some(true), None, false, &mut used, &covered_origin)
        {
            used[b][idx] = true;
            covered_branch[b] = true;
            push_or_union_world(&mut selected, branches[b][idx].clone());
        }
    }

    // Pass 3: fill any remaining slots round-robin, preferring clean worlds.
    for clean_pref in [Some(true), None] {
        while selected.len() < MAX_WORLDS {
            let mut progressed = false;
            for b in 0..branch_count {
                if selected.len() >= MAX_WORLDS {
                    break;
                }
                if let Some(idx) =
                    pick_from_branch(b, clean_pref, None, false, &mut used, &covered_origin)
                {
                    used[b][idx] = true;
                    covered_branch[b] = true;
                    push_or_union_world(&mut selected, branches[b][idx].clone());
                    progressed = true;
                }
            }
            if !progressed {
                break;
            }
        }
    }

    // Fold any unselected duplicate's `EnvScope` into its matching selected world and mark
    // its branch/origin as already represented before collecting evictions.
    for (b, branch) in branches.iter().enumerate() {
        for (idx, w) in branch.iter().enumerate() {
            if used[b][idx] {
                continue;
            }
            if let Some(existing) = selected.iter_mut().find(|s| s.same_state(w)) {
                existing.env = existing.env.union(w.env);
                covered_branch[b] = true;
                if let Some(o) = world_origin(w) {
                    if o < covered_origin.len() {
                        covered_origin[o] = true;
                    }
                }
            }
        }
    }

    let mut evicted = Vec::new();
    for (b, branch) in branches.into_iter().enumerate() {
        let mut branch_evicted = false;
        for (idx, w) in branch.into_iter().enumerate() {
            if used[b][idx] || !w.has_appended_text() {
                continue;
            }
            let uncovered_branch = !covered_branch[b] && !branch_evicted;
            let origin = world_origin(&w);
            let uncovered_origin =
                origin.is_some_and(|o| o < covered_origin.len() && !covered_origin[o]);
            if uncovered_branch || uncovered_origin {
                if uncovered_branch {
                    branch_evicted = true;
                }
                if let Some(o) = origin {
                    if o < covered_origin.len() {
                        covered_origin[o] = true;
                    }
                }
                push_or_union_world(&mut evicted, w);
            }
        }
    }

    (selected, evicted)
}

/// Transfers `appended` ownership from an evicted world to selected worlds that cover its
/// [`EnvScope`] and hold the exact same text in the same variable or `Query` owner path,
/// returning only appended texts that still have uncovered environments and therefore must be
/// emitted now.
///
/// shortcut: matching strictly by owner path (rather than pre-branch `QueryObjId`) guarantees
/// an evicted branch that rebinds a `Query` to another variable (`R = Q`) does not lose its
/// accumulated text if only `Q` is appended after the merge; beyond `MAX_WORLDS`, if both `Q`
/// and `R` later append a suffix, the evicted prefix is emitted conservatively alongside it.
pub(super) fn drain_evicted_texts(world: World, selected: &mut [World]) -> Vec<QueryText> {
    let mut unhanded = Vec::new();
    for (path, text) in world.vars {
        if !text.appended {
            continue;
        }
        let mut uncovered_env = world.env;
        let mut matched_worlds = Vec::new();
        for (idx, kept) in selected.iter().enumerate() {
            if !kept.env.may_overlap(uncovered_env) {
                continue;
            }
            if kept.vars.get(&path).is_some_and(|kept_text| kept_text.text == text.text) {
                uncovered_env = uncovered_env.without(kept.env);
                matched_worlds.push(idx);
                if uncovered_env.is_dead() {
                    break;
                }
            }
        }
        if uncovered_env.is_dead() {
            for idx in matched_worlds {
                if let Some(kept_text) = selected[idx].vars.get_mut(&path) {
                    kept_text.appended = true;
                }
            }
        } else {
            unhanded.push(text);
        }
    }
    for (obj_id, text) in world.query_texts {
        if !text.appended {
            continue;
        }
        let mut uncovered_env = world.env;
        let mut matched_cells = Vec::new();
        for (idx, kept) in selected.iter().enumerate() {
            if !kept.env.may_overlap(uncovered_env) {
                continue;
            }
            let same_path_obj = world.queries.iter().find_map(|(path, &id)| {
                if id != obj_id {
                    return None;
                }
                let &kept_id = kept.queries.get(path)?;
                kept.query_texts
                    .get(&kept_id)
                    .is_some_and(|kept_text| kept_text.text == text.text)
                    .then_some(kept_id)
            });
            if let Some(kept_id) = same_path_obj {
                uncovered_env = uncovered_env.without(kept.env);
                matched_cells.push((idx, kept_id));
                if uncovered_env.is_dead() {
                    break;
                }
            }
        }
        if uncovered_env.is_dead() {
            for (idx, kept_id) in matched_cells {
                if let Some(kept_text) = selected[idx].query_texts.get_mut(&kept_id) {
                    kept_text.appended = true;
                }
            }
        } else {
            unhanded.push(text);
        }
    }
    unhanded
}

#[cfg(test)]
mod tests {
    use super::*;

    fn world_with_text(origin: usize, text: String) -> World {
        let mut world = World::new(EnvScope::all(), &[], 0);
        world.origins.push(origin as u8);
        world.vars.insert(vec![NormName::intern("Текст")], QueryText::new(text, true));
        world
    }

    #[test]
    fn select_worlds_covers_all_origins_even_with_open_comment_branch() {
        let branches: Vec<Vec<World>> = [" // note", " WHERE 1=1"]
            .into_iter()
            .map(|suffix| {
                (0..8)
                    .map(|origin| {
                        world_with_text(
                            origin,
                            format!("SELECT 1 AS N FROM Catalog.C{origin}{suffix}"),
                        )
                    })
                    .collect()
            })
            .collect();
        let (kept, evicted) = select_worlds(branches, Some(0), 8);
        for i in 0..8 {
            assert!(
                kept.iter()
                    .chain(&evicted)
                    .any(|w| w.vars.values().any(|q| q.text.contains(&format!("Catalog.C{i}")))),
                "missing Catalog.C{i}"
            );
        }
    }

    #[test]
    fn select_worlds_keeps_unique_clean_branch_representative() {
        let branch0: Vec<World> = (0..8)
            .map(|origin| {
                let prefix = if origin == 0 { " " } else { " //note\n" };
                world_with_text(origin, format!("SELECT 1 AS N{prefix} FROM Catalog.Reasons"))
            })
            .collect();
        let branch1: Vec<World> = (0..8)
            .map(|origin| {
                let prefix = if origin == 0 { " " } else { " //note" };
                world_with_text(origin, format!("SELECT 1 AS N{prefix} FROM Catalog.Settings"))
            })
            .collect();
        let (kept, _) = select_worlds(vec![branch0, branch1], Some(0), 8);
        assert!(kept
            .iter()
            .any(|w| !w.has_open_tail() && w.vars.values().any(|q| q.text.contains("Settings"))));
        assert!(kept
            .iter()
            .any(|w| !w.has_open_tail() && w.vars.values().any(|q| q.text.contains("Reasons"))));
    }

    #[test]
    fn select_worlds_covers_incomplete_origin_set_across_five_branches() {
        let branches: Vec<Vec<World>> = (0..5)
            .map(|b| {
                (0..7)
                    .map(|origin| {
                        world_with_text(
                            origin,
                            format!("SELECT 1 AS N FROM Catalog.C{origin} WHERE {b}=1"),
                        )
                    })
                    .collect()
            })
            .collect();
        let (kept, evicted) = select_worlds(branches, Some(0), 7);
        for i in 0..7 {
            assert!(
                kept.iter()
                    .chain(&evicted)
                    .any(|w| w.vars.values().any(|q| q.text.contains(&format!("Catalog.C{i} ")))),
                "missing Catalog.C{i}"
            );
        }
    }

    #[test]
    fn select_worlds_pass3_continues_past_duplicate_round_robin_step() {
        let mk = |names: &[&str]| -> Vec<World> {
            names
                .iter()
                .map(|name| world_with_text(0, format!("SELECT 1 AS N FROM Catalog.{name}")))
                .collect()
        };
        let (kept, _) = select_worlds(
            vec![mk(&["A", "B", "C", "D", "I"]), mk(&["B", "A", "D", "C", "E", "F", "G", "H"])],
            Some(0),
            1,
        );
        assert_eq!(kept.len(), MAX_WORLDS);
    }

    #[test]
    fn straight_line_append_preserves_string_capacity() {
        let mut world = World::new(EnvScope::all(), &[], 0);
        world.queries.insert(vec![NormName::intern("Q")], 1);
        let mut q = QueryText::new("SELECT 1 WHERE 1=1".into(), false);
        q.text.reserve(4096);
        let capacity = q.text.capacity();
        world.query_texts.insert(1, q);
        for _ in 0..32 {
            world.query_texts.get_mut(&1).expect("q").push_str(" AND 1=1");
        }
        assert_eq!(world.query_texts[&1].text.capacity(), capacity);
    }

    #[test]
    fn same_state_compares_query_aliases_up_to_id_renaming() {
        let q_path = vec![NormName::intern("Q")];
        let r_path = vec![NormName::intern("R")];
        let mut a = World::new(EnvScope::all(), &[], 0);
        a.queries.insert(q_path.clone(), 1);
        a.queries.insert(r_path.clone(), 1);
        a.query_texts.insert(1, QueryText::new("SELECT 1".into(), false));

        let mut b = World::new(EnvScope::all(), &[], 0);
        b.queries.insert(q_path.clone(), 9);
        b.queries.insert(r_path.clone(), 9);
        b.query_texts.insert(9, QueryText::new("SELECT 1".into(), false));
        assert!(a.same_state(&b));

        let mut c = World::new(EnvScope::all(), &[], 0);
        c.queries.insert(q_path, 9);
        c.queries.insert(r_path, 10);
        c.query_texts.insert(9, QueryText::new("SELECT 1".into(), false));
        c.query_texts.insert(10, QueryText::new("SELECT 1".into(), false));
        assert!(!a.same_state(&c));
    }
}
