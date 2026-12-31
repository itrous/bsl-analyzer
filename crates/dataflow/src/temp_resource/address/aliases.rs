use std::collections::BTreeSet;

use rustc_hash::FxHashMap;

use super::places::{Place, Places, Shape};

pub(super) type AliasSet = BTreeSet<(Place, Place)>;

/// Must-value, may-value, and may-slot-identity alias relations on a path family.
///
/// `may_slot` records pairs of field/index places that were proven to name the same storage slot
/// on some concrete path before compaction or loop widening, separate from value equality in
/// `may_alias`. This keeps correlated container+index aliases reachable after compaction without
/// synthesizing unreachable cross-branch Cartesian products or preserving old value equalities as
/// slot identity.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct AliasState {
    pub(super) same: Vec<BTreeSet<Place>>,
    pub(super) may_alias: AliasSet,
    pub(super) may_slot: AliasSet,
}

impl AliasState {
    pub(super) fn must_aliases(&self, place: Place, places: &Places) -> BTreeSet<Place> {
        container_aliases_with(place, places, &|p| group_in(&self.same, p))
    }

    pub(super) fn must_slot_aliases(&self, place: Place, places: &Places) -> BTreeSet<Place> {
        slot_aliases_with(place, places, &|p| group_in(&self.same, p))
    }

    pub(super) fn may_slot_targets(
        &self,
        target: Place,
        must_targets: &[Place],
        places: &Places,
    ) -> Vec<Place> {
        let mut must_memo = FxHashMap::default();
        let mut one_may_memo = FxHashMap::default();
        let mut targets = one_may_slot_targets(
            target,
            &self.same,
            &self.may_alias,
            places,
            &mut must_memo,
            &mut one_may_memo,
        );
        for &m in must_targets {
            targets.extend(may_group_in(&self.may_slot, m));
        }
        targets.into_iter().collect()
    }

    pub(super) fn fold_in_place(&mut self, other: &Self, places: &Places) {
        record_same_slots(&self.same, places, &mut self.may_slot);
        record_same_slots(&other.same, places, &mut self.may_slot);
        self.may_slot.extend(other.may_slot.iter().copied());
        intersect_same(&mut self.same, &other.same);
        self.may_alias.extend(other.may_alias.iter().copied());
    }

    pub(super) fn dominated_by(&self, other: &Self) -> bool {
        other.same == self.same
            && self.may_alias.is_subset(&other.may_alias)
            && self.may_slot.is_subset(&other.may_slot)
    }

    pub(super) fn overwrite_direct(&mut self, targets: &[Place], places: &Places) {
        let stays = |place: &Place| !places.mentions_any(*place, targets);
        apply_same_updates(&mut self.same, targets, &[], places);
        self.may_alias.retain(|&(a, b)| stays(&a) && stays(&b));
        self.may_slot.retain(|&(a, b)| {
            !places.parts_mention_any(a, targets) && !places.parts_mention_any(b, targets)
        });
    }

    pub(super) fn apply_updates(
        &mut self,
        source: Option<Place>,
        must_targets: &[Place],
        may_targets: &[Place],
        must_copies: &[(BTreeSet<Place>, BTreeSet<Place>)],
        named_through: &[Vec<Place>],
        places: &Places,
    ) {
        self.apply_may_alias_updates(source, must_targets, may_targets, named_through, places);
        let prev_slot = self.may_slot.clone();
        self.may_slot.retain(|&(a, b)| {
            slot_pair_survives(a, b, must_targets, &self.same, &prev_slot, places)
        });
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
        let mut must_memo = FxHashMap::default();
        let mut one_may_memo = FxHashMap::default();
        let may_copies: Vec<(BTreeSet<Place>, BTreeSet<Place>)> = source
            .map(|src| {
                unaffected_sources(named_through, src, must_targets, places)
                    .into_iter()
                    .filter_map(|place| {
                        let to_may: BTreeSet<Place> = gen_may_targets
                            .iter()
                            .filter_map(|&t| places.renamed(place, src, t))
                            .collect();
                        if to_may.is_empty() {
                            return None;
                        }
                        let mut from_may = one_may_aliases_memo(
                            place,
                            &self.same,
                            &self.may_alias,
                            places,
                            &mut must_memo,
                            &mut one_may_memo,
                        );
                        from_may.extend(may_group_in(&self.may_slot, place));
                        Some((from_may, to_may))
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

fn record_same_slots(same: &[BTreeSet<Place>], places: &Places, may_slot: &mut AliasSet) {
    if same.is_empty() {
        return;
    }
    for place in 0..places.shapes.len() as Place {
        let shape = places.shape(place);
        if !shape.head.starts_with('.') && shape.head != "[]" {
            continue;
        }
        for alias in slot_aliases_with(place, places, &|p| group_in(same, p)) {
            add_may_pair(may_slot, place, alias);
        }
    }
}

/// Returns true when two places that named the same storage slot before a strong write to
/// `must_targets` still name the same storage slot afterwards.
fn slot_pair_survives(
    a: Place,
    b: Place,
    must_targets: &[Place],
    same: &[BTreeSet<Place>],
    may_slot: &AliasSet,
    places: &Places,
) -> bool {
    if !places.parts_mention_any(a, must_targets) && !places.parts_mention_any(b, must_targets) {
        return true;
    }
    let sa = places.shape(a);
    let sb = places.shape(b);
    if sa.head != sb.head || sa.parts.len() != sb.parts.len() || sa.parts.is_empty() {
        return false;
    }
    sa.parts.iter().zip(&sb.parts).all(|(&pa, &pb)| {
        if !places.mentions_any(pa, must_targets) && !places.mentions_any(pb, must_targets) {
            return true;
        }
        let same_slot_part = pa == pb
            || may_slot.contains(&alias_pair(pa, pb))
            || slot_aliases_with(pa, places, &|p| group_in(same, p)).contains(&pb);
        same_slot_part && slot_pair_survives(pa, pb, must_targets, same, may_slot, places)
    })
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

pub(super) fn may_group_in(aliases: &AliasSet, place: Place) -> BTreeSet<Place> {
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

fn insert_index_aliases(
    places: &Places,
    aliases: &mut BTreeSet<Place>,
    objects: &BTreeSet<Place>,
    indices: &BTreeSet<Place>,
) {
    for &obj_alias in objects {
        for &idx_alias in indices {
            if let Some(&aliased) = places
                .numbers
                .get(&Shape { head: "[]".to_owned(), parts: vec![obj_alias, idx_alias] })
            {
                aliases.insert(aliased);
            }
        }
    }
}

fn expand_slot_parts(
    place: Place,
    places: &Places,
    aliases: &mut BTreeSet<Place>,
    expand: &mut impl FnMut(Place, bool) -> BTreeSet<Place>,
) {
    let shape = places.shape(place);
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
            insert_index_aliases(places, aliases, &objects, &indices);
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

pub(super) fn stable_targets(
    must_targets: &[Place],
    may_targets: &[Place],
    places: &Places,
) -> Vec<Place> {
    must_targets.iter().copied().filter(|&t| !places.parts_mention_any(t, may_targets)).collect()
}

pub(super) fn compute_must_copies(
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

fn expand_one_may_parts(
    place: Place,
    same: &[BTreeSet<Place>],
    may_alias: &AliasSet,
    places: &Places,
    aliases: &mut BTreeSet<Place>,
    must_memo: &mut FxHashMap<Place, BTreeSet<Place>>,
    one_may_memo: &mut FxHashMap<Place, BTreeSet<Place>>,
) {
    let shape = places.shape(place);
    if shape.head.starts_with('.') {
        if let [object] = shape.parts[..] {
            for alias in
                one_may_aliases_memo(object, same, may_alias, places, must_memo, one_may_memo)
            {
                aliases.extend(places.renamed(place, object, alias));
            }
        }
    } else if shape.head == "[]" {
        if let [object, index] = shape.parts[..] {
            let must_objects =
                container_aliases_memo(object, places, &|p| group_in(same, p), must_memo);
            let must_indices =
                container_aliases_memo(index, places, &|p| group_in(same, p), must_memo);
            let may_objects =
                one_may_aliases_memo(object, same, may_alias, places, must_memo, one_may_memo);
            let may_indices =
                one_may_aliases_memo(index, same, may_alias, places, must_memo, one_may_memo);
            insert_index_aliases(places, aliases, &may_objects, &must_indices);
            insert_index_aliases(places, aliases, &must_objects, &may_indices);
        }
    }
}

/// Expands `place` using at most one `may_alias` step (plus arbitrary `same` steps) so copying
/// a nested place propagates parent-induced may-aliases without forming a cross-branch Cartesian
/// product of independently may-aliased containers and indices.
fn one_may_aliases_memo(
    place: Place,
    same: &[BTreeSet<Place>],
    may_alias: &AliasSet,
    places: &Places,
    must_memo: &mut FxHashMap<Place, BTreeSet<Place>>,
    one_may_memo: &mut FxHashMap<Place, BTreeSet<Place>>,
) -> BTreeSet<Place> {
    if let Some(cached) = one_may_memo.get(&place) {
        return cached.clone();
    }
    let mut aliases = may_group_in(may_alias, place);
    expand_one_may_parts(place, same, may_alias, places, &mut aliases, must_memo, one_may_memo);
    one_may_memo.insert(place, aliases.clone());
    aliases
}

/// Expands a slot target using at most one `may_alias` step (plus arbitrary `same` steps)
/// without collapsing the slot itself through value aliases.
fn one_may_slot_targets(
    place: Place,
    same: &[BTreeSet<Place>],
    may_alias: &AliasSet,
    places: &Places,
    must_memo: &mut FxHashMap<Place, BTreeSet<Place>>,
    one_may_memo: &mut FxHashMap<Place, BTreeSet<Place>>,
) -> BTreeSet<Place> {
    let mut aliases = BTreeSet::from([place]);
    expand_one_may_parts(place, same, may_alias, places, &mut aliases, must_memo, one_may_memo);
    aliases
}
