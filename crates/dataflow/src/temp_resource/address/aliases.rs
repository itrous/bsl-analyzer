use std::collections::BTreeSet;

use rustc_hash::FxHashMap;

use super::places::{Place, Places, Shape};

type AliasSet = BTreeSet<(Place, Place)>;

/// Prepared target and copy sets for applying an assignment to an `AliasState` and any
/// accompanying ownership or holder sets.
pub(super) struct AssignPlan {
    pub(super) must_targets: Vec<Place>,
    pub(super) may_targets: Vec<Place>,
    pub(super) gen_targets: Vec<Place>,
    pub(super) must_copies: Vec<(BTreeSet<Place>, BTreeSet<Place>)>,
}

/// Must- and may-alias relations on a path family.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct AliasState {
    pub(super) same: Vec<BTreeSet<Place>>,
    pub(super) may_alias: AliasSet,
}

impl AliasState {
    pub(super) fn must_aliases(&self, place: Place, places: &Places) -> BTreeSet<Place> {
        container_aliases_with(place, places, &|p| group_in(&self.same, p))
    }

    pub(super) fn must_slot_aliases(&self, place: Place, places: &Places) -> BTreeSet<Place> {
        slot_aliases_with(place, places, &|p| group_in(&self.same, p))
    }

    pub(super) fn may_slot_targets(&self, target: Place, places: &Places) -> Vec<Place> {
        slot_aliases_with(target, places, &|p| may_group_in(&self.may_alias, p))
            .into_iter()
            .collect()
    }

    pub(super) fn fold_in_place(&mut self, other: &Self) {
        intersect_same(&mut self.same, &other.same);
        self.may_alias.extend(other.may_alias.iter().copied());
    }

    pub(super) fn dominated_by(&self, other: &Self) -> bool {
        other.same == self.same && self.may_alias.is_subset(&other.may_alias)
    }

    /// Cost `(lost_call_backup, lost_call_partners, lost_kept_edges, lost_same_edges)` of folding
    /// `self` with `other`, computed in linear time over the places present in `same`.
    /// A live call place that is itself kept requires a distinct backup kept partner
    /// (`kept_count >= 2`) for `lost_call_backup`; `lost_call_partners` and `lost_kept_edges`
    /// count only places in `kept ∪ live_semantic ∪ live_calls`, so dead or log-only local copies
    /// never outvote live future owners or containers.
    pub(super) fn merge_cost(
        &self,
        other: &Self,
        kept: &BTreeSet<Place>,
        live_calls: &BTreeSet<Place>,
        live_semantic: &BTreeSet<Place>,
    ) -> (usize, usize, usize, usize) {
        let is_live =
            |p: Place| kept.contains(&p) || live_semantic.contains(&p) || live_calls.contains(&p);
        let mut right_group_of: FxHashMap<Place, usize> = FxHashMap::default();
        let mut right_live_counts: Vec<usize> = Vec::with_capacity(other.same.len());
        for (idx, group) in other.same.iter().enumerate() {
            let mut live_count = 0usize;
            for &place in group {
                right_group_of.insert(place, idx);
                if is_live(place) {
                    live_count += 1;
                }
            }
            right_live_counts.push(live_count);
        }
        let mut merged_call_backup = 0usize;
        let mut lost_call_partners = 0usize;
        let mut merged_kept_edges = 0usize;
        let mut merged_edges = 0usize;
        let mut overlaps: FxHashMap<usize, (usize, usize, usize, usize, usize)> =
            FxHashMap::default();
        for left in &self.same {
            overlaps.clear();
            let mut left_live_count = 0usize;
            for &place in left {
                let place_is_live = is_live(place);
                if place_is_live {
                    left_live_count += 1;
                }
                let Some(&right_idx) = right_group_of.get(&place) else { continue };
                let entry = overlaps.entry(right_idx).or_insert((0, 0, 0, 0, 0));
                entry.0 += 1;
                if place_is_live {
                    entry.1 += 1;
                }
                let is_kept = kept.contains(&place);
                if is_kept {
                    entry.2 += 1;
                }
                if live_calls.contains(&place) {
                    if is_kept {
                        entry.4 += 1;
                    } else {
                        entry.3 += 1;
                    }
                }
            }
            for (&right_idx, &(count, live_count, kept_count, non_kept_calls, kept_calls)) in
                &overlaps
            {
                let live_in_overlap = non_kept_calls + kept_calls;
                if live_in_overlap > 0 {
                    let left_lost = left_live_count.saturating_sub(live_count);
                    let right_lost = right_live_counts[right_idx].saturating_sub(live_count);
                    lost_call_partners += live_in_overlap * left_lost.min(right_lost);
                }
                if live_count > 1 && kept_count >= 1 {
                    merged_kept_edges += live_count - 1;
                }
                if count > 1 {
                    merged_edges += count - 1;
                    if kept_count >= 1 {
                        merged_call_backup += non_kept_calls;
                    }
                    if kept_count >= 2 {
                        merged_call_backup += kept_calls;
                    }
                }
            }
        }
        let lost_call_backup = (call_backup_count(&self.same, kept, live_calls)
            + call_backup_count(&other.same, kept, live_calls))
        .saturating_sub(2 * merged_call_backup);
        let lost_kept_edges = (live_kept_edges(&self.same, kept, live_calls, live_semantic)
            + live_kept_edges(&other.same, kept, live_calls, live_semantic))
        .saturating_sub(2 * merged_kept_edges);
        let lost_edges =
            (same_edges(&self.same) + same_edges(&other.same)).saturating_sub(2 * merged_edges);
        (lost_call_backup, lost_call_partners, lost_kept_edges, lost_edges)
    }

    /// Prepares target and copy sets for assigning `source` into `target`. Returns `None` when
    /// `target` is already must-aliased to `source`.
    pub(super) fn prepare_assign(
        &self,
        target: Place,
        source: Option<Place>,
        named_through: &[Vec<Place>],
        places: &Places,
    ) -> Option<AssignPlan> {
        if let Some(src) = source {
            if self.must_aliases(target, places).contains(&src) {
                return None;
            }
        }
        let must_targets: Vec<Place> = self.must_slot_aliases(target, places).into_iter().collect();
        let may_targets = self.may_slot_targets(target, places);
        let gen_targets = stable_targets(&must_targets, &may_targets, places);
        let must_copies = source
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
        Some(AssignPlan { must_targets, may_targets, gen_targets, must_copies })
    }

    pub(super) fn apply_plan(
        &mut self,
        source: Option<Place>,
        plan: &AssignPlan,
        named_through: &[Vec<Place>],
        places: &Places,
    ) {
        self.apply_updates(
            source,
            &plan.must_targets,
            &plan.may_targets,
            &plan.must_copies,
            named_through,
            places,
        );
    }

    pub(super) fn apply_assign(
        &mut self,
        target: Place,
        source: Option<Place>,
        named_through: &[Vec<Place>],
        places: &Places,
    ) {
        if let Some(plan) = self.prepare_assign(target, source, named_through, places) {
            self.apply_plan(source, &plan, named_through, places);
        }
    }

    pub(super) fn overwrite_direct(&mut self, targets: &[Place], places: &Places) {
        let stays = |place: &Place| !places.mentions_any(*place, targets);
        apply_same_updates(&mut self.same, targets, &[], places);
        self.may_alias.retain(|&(a, b)| stays(&a) && stays(&b));
    }

    fn apply_updates(
        &mut self,
        source: Option<Place>,
        must_targets: &[Place],
        may_targets: &[Place],
        must_copies: &[(BTreeSet<Place>, BTreeSet<Place>)],
        named_through: &[Vec<Place>],
        places: &Places,
    ) {
        self.apply_may_alias_updates(source, must_targets, may_targets, named_through, places);
        apply_same_updates(&mut self.same, may_targets, must_copies, places);
        sync_same_into_may(&self.same, &mut self.may_alias);
    }

    fn apply_may_alias_updates(
        &mut self,
        source: Option<Place>,
        must_targets: &[Place],
        may_targets: &[Place],
        named_through: &[Vec<Place>],
        places: &Places,
    ) {
        let gen_may_targets: Vec<Place> = may_targets
            .iter()
            .copied()
            .filter(|&t| !places.parts_mention_any(t, must_targets))
            .collect();
        let mut memo = FxHashMap::default();
        let may_copies: Vec<(BTreeSet<Place>, BTreeSet<Place>)> = source
            .map(|src| {
                unaffected_sources(named_through, src, must_targets, places)
                    .into_iter()
                    .filter_map(|place| {
                        let to_may: BTreeSet<Place> = gen_may_targets
                            .iter()
                            .filter_map(|&t| places.renamed(place, src, t))
                            .collect();
                        (!to_may.is_empty()).then(|| {
                            (
                                container_aliases_memo(
                                    place,
                                    places,
                                    &|p| may_group_in(&self.may_alias, p),
                                    &mut memo,
                                ),
                                to_may,
                            )
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let must_stays = |place: &Place| !places.mentions_any(*place, must_targets);
        self.may_alias.retain(|&(a, b)| must_stays(&a) && must_stays(&b));
        for (from_may, to_may) in may_copies {
            let surviving: Vec<Place> = from_may.into_iter().filter(must_stays).collect();
            for &t in &to_may {
                for &f in &surviving {
                    add_may_pair(&mut self.may_alias, f, t);
                }
            }
        }
    }
}

fn same_edges(same: &[BTreeSet<Place>]) -> usize {
    same.iter().map(|group| group.len().saturating_sub(1)).sum()
}

fn live_kept_edges(
    same: &[BTreeSet<Place>],
    kept: &BTreeSet<Place>,
    live_calls: &BTreeSet<Place>,
    live_semantic: &BTreeSet<Place>,
) -> usize {
    same.iter()
        .filter_map(|group| {
            let mut live_count = 0usize;
            let mut has_kept = false;
            for &p in group {
                if kept.contains(&p) {
                    has_kept = true;
                    live_count += 1;
                } else if live_semantic.contains(&p) || live_calls.contains(&p) {
                    live_count += 1;
                }
            }
            (has_kept && live_count > 1).then(|| live_count - 1)
        })
        .sum()
}

fn call_backup_count(
    same: &[BTreeSet<Place>],
    kept: &BTreeSet<Place>,
    live_calls: &BTreeSet<Place>,
) -> usize {
    same.iter()
        .filter(|group| group.len() > 1)
        .map(|group| {
            let kept_count = group.iter().filter(|p| kept.contains(p)).count();
            if kept_count == 0 {
                return 0;
            }
            group
                .iter()
                .filter(|p| live_calls.contains(p) && (!kept.contains(p) || kept_count >= 2))
                .count()
        })
        .sum()
}

pub(super) fn relevant_same_key(
    same: &[BTreeSet<Place>],
    relevant: &BTreeSet<Place>,
) -> Vec<BTreeSet<Place>> {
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

pub(super) fn kept_same_key(
    same: &[BTreeSet<Place>],
    relevant: &BTreeSet<Place>,
    kept: &BTreeSet<Place>,
) -> Vec<BTreeSet<Place>> {
    let mut key: Vec<BTreeSet<Place>> = same
        .iter()
        .filter_map(|group| {
            let projected: BTreeSet<Place> =
                group.iter().copied().filter(|p| relevant.contains(p)).collect();
            (projected.len() > 1 && projected.iter().any(|p| kept.contains(p))).then_some(projected)
        })
        .collect();
    key.sort();
    key
}

fn alias_pair(a: Place, b: Place) -> (Place, Place) {
    if a < b {
        (a, b)
    } else {
        (b, a)
    }
}

fn add_may_pair(aliases: &mut AliasSet, a: Place, b: Place) {
    if a != b {
        aliases.insert(alias_pair(a, b));
    }
}

/// Preserves the invariant `same ⊆ may_alias` so every must-alias pair is also visible to
/// `may_group_in`.
fn sync_same_into_may(same: &[BTreeSet<Place>], may_alias: &mut AliasSet) {
    for group in same {
        let members: Vec<Place> = group.iter().copied().collect();
        for (i, &a) in members.iter().enumerate() {
            for &b in &members[i + 1..] {
                add_may_pair(may_alias, a, b);
            }
        }
    }
}

pub(super) fn group_in(same: &[BTreeSet<Place>], place: Place) -> BTreeSet<Place> {
    same.iter()
        .find(|group| group.contains(&place))
        .cloned()
        .unwrap_or_else(|| BTreeSet::from([place]))
}

fn intersect_same(ours: &mut Vec<BTreeSet<Place>>, theirs: &[BTreeSet<Place>]) {
    let mut common = Vec::new();
    for left in ours.iter() {
        for right in theirs {
            let both: BTreeSet<_> = left.intersection(right).copied().collect();
            if both.len() > 1 {
                common.push(both);
            }
        }
    }
    common.sort();
    *ours = common;
}

fn apply_same_updates(
    same: &mut Vec<BTreeSet<Place>>,
    kill_targets: &[Place],
    copies: &[(BTreeSet<Place>, BTreeSet<Place>)],
    places: &Places,
) {
    let stays = |place: &Place| !places.mentions_any(*place, kill_targets);
    for group in same.iter_mut() {
        group.retain(stays);
    }
    same.retain(|group| group.len() > 1);
    for (from, to) in copies {
        let mut group: BTreeSet<_> = from.iter().copied().filter(stays).collect();
        group.extend(to.iter().copied());
        same.retain(|other| {
            let apart = other.is_disjoint(&group);
            if !apart {
                group.extend(other.iter().copied());
            }
            apart
        });
        if group.len() > 1 {
            same.push(group);
        }
    }
    same.sort();
}

fn may_group_in(aliases: &AliasSet, place: Place) -> BTreeSet<Place> {
    let mut group = BTreeSet::from([place]);
    for &(a, b) in aliases {
        if a == place {
            group.insert(b);
        } else if b == place {
            group.insert(a);
        }
    }
    group
}

fn expand_slot_parts(
    place: Place,
    places: &Places,
    aliases: &mut BTreeSet<Place>,
    expand: &mut impl FnMut(Place, bool) -> BTreeSet<Place>,
) {
    let shape = places.shape(place);
    if !shape.is_slot() {
        return;
    }
    if shape.head.starts_with('.') {
        if let [object] = shape.parts[..] {
            for alias in expand(object, false) {
                aliases.extend(places.renamed(place, object, alias));
            }
        }
    } else if shape.head == "[]" {
        if let [object, index] = shape.parts[..] {
            let objects = expand(object, false);
            let indices = expand(index, true);
            for &obj_alias in &objects {
                for &idx_alias in &indices {
                    if let Some(&aliased) = places
                        .numbers
                        .get(&Shape { head: "[]".to_owned(), parts: vec![obj_alias, idx_alias] })
                    {
                        aliases.insert(aliased);
                    }
                }
            }
        }
    }
}

fn container_aliases_memo(
    place: Place,
    places: &Places,
    lookup: &impl Fn(Place) -> BTreeSet<Place>,
    memo: &mut FxHashMap<Place, BTreeSet<Place>>,
) -> BTreeSet<Place> {
    if let Some(cached) = memo.get(&place) {
        return cached.clone();
    }
    let mut aliases = lookup(place);
    aliases.insert(place);
    expand_slot_parts(place, places, &mut aliases, &mut |part, _| {
        container_aliases_memo(part, places, lookup, memo)
    });
    memo.insert(place, aliases.clone());
    aliases
}

pub(super) fn container_aliases_with(
    place: Place,
    places: &Places,
    lookup: &impl Fn(Place) -> BTreeSet<Place>,
) -> BTreeSet<Place> {
    let mut memo = FxHashMap::default();
    container_aliases_memo(place, places, lookup, &mut memo)
}

pub(super) fn slot_aliases_with(
    place: Place,
    places: &Places,
    lookup: &impl Fn(Place) -> BTreeSet<Place>,
) -> BTreeSet<Place> {
    let mut aliases = BTreeSet::from([place]);
    let mut memo = FxHashMap::default();
    expand_slot_parts(place, places, &mut aliases, &mut |part, _| {
        container_aliases_memo(part, places, lookup, &mut memo)
    });
    aliases
}

pub(super) fn must_container_may_index_targets(
    place: Place,
    same: &[BTreeSet<Place>],
    may_alias: &AliasSet,
    places: &Places,
) -> BTreeSet<Place> {
    let mut aliases = BTreeSet::from([place]);
    let mut must_memo = FxHashMap::default();
    let mut may_memo = FxHashMap::default();
    expand_slot_parts(place, places, &mut aliases, &mut |part, is_index| {
        if is_index {
            container_aliases_memo(part, places, &|p| may_group_in(may_alias, p), &mut may_memo)
        } else {
            must_container_may_index_memo(
                part,
                same,
                may_alias,
                places,
                &mut must_memo,
                &mut may_memo,
            )
        }
    });
    aliases
}

fn must_container_may_index_memo(
    place: Place,
    same: &[BTreeSet<Place>],
    may_alias: &AliasSet,
    places: &Places,
    must_memo: &mut FxHashMap<Place, BTreeSet<Place>>,
    may_memo: &mut FxHashMap<Place, BTreeSet<Place>>,
) -> BTreeSet<Place> {
    if let Some(cached) = must_memo.get(&place) {
        return cached.clone();
    }
    let mut aliases = group_in(same, place);
    expand_slot_parts(place, places, &mut aliases, &mut |part, is_index| {
        if is_index {
            container_aliases_memo(part, places, &|p| may_group_in(may_alias, p), may_memo)
        } else {
            must_container_may_index_memo(part, same, may_alias, places, must_memo, may_memo)
        }
    });
    must_memo.insert(place, aliases.clone());
    aliases
}

/// Collects `named_through[source]` entries that do not depend on any target in `targets`
/// outside `source` itself (so `А = А.Адрес` retains `А.Адрес`, while `Курсор.Узел = Позиция.Узел.Следующий`
/// excludes `Позиция.Узел.Адреса[Позиция.Узел.Следующий.Номер]` when `Позиция.Узел` is in `targets`).
fn unaffected_sources(
    named_through: &[Vec<Place>],
    source: Place,
    targets: &[Place],
    places: &Places,
) -> Vec<Place> {
    named_through[source as usize]
        .iter()
        .copied()
        .filter(|&place| !places.mentions_any_outside(place, source, targets))
        .collect()
}

fn stable_targets(must_targets: &[Place], may_targets: &[Place], places: &Places) -> Vec<Place> {
    must_targets.iter().copied().filter(|&t| !places.parts_mention_any(t, may_targets)).collect()
}

fn compute_must_copies(
    source: Place,
    gen_targets: &[Place],
    may_targets: &[Place],
    same: &[BTreeSet<Place>],
    named_through: &[Vec<Place>],
    places: &Places,
) -> Vec<(BTreeSet<Place>, BTreeSet<Place>)> {
    if gen_targets.is_empty() {
        return Vec::new();
    }
    let mut memo = FxHashMap::default();
    unaffected_sources(named_through, source, may_targets, places)
        .into_iter()
        .filter_map(|place| {
            let to: BTreeSet<_> =
                gen_targets.iter().filter_map(|&t| places.renamed(place, source, t)).collect();
            (!to.is_empty()).then(|| {
                (container_aliases_memo(place, places, &|p| group_in(same, p), &mut memo), to)
            })
        })
        .collect()
}
