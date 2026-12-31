use std::collections::BTreeSet;

use rustc_hash::FxHashMap;

use super::places::{Place, Places, Shape};

pub(super) type AliasSet = BTreeSet<(Place, Place)>;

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
/// `may_group_in` and every must-target is included in `may_targets`.
pub(super) fn sync_same_into_may(same: &[BTreeSet<Place>], may_alias: &mut AliasSet) {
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

pub(super) fn intersect_same(ours: &mut Vec<BTreeSet<Place>>, theirs: &[BTreeSet<Place>]) {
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

pub(super) fn apply_same_updates(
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
    let shape = places.shape(place);
    if shape.head.starts_with('.') {
        if let [object] = shape.parts[..] {
            let obj_aliases = container_aliases_memo(object, places, lookup, memo);
            for alias in obj_aliases {
                aliases.extend(places.renamed(place, object, alias));
            }
        }
    } else if shape.head == "[]" {
        if let [object, index] = shape.parts[..] {
            let obj_aliases = container_aliases_memo(object, places, lookup, memo);
            let idx_aliases = container_aliases_memo(index, places, lookup, memo);
            for &obj_alias in &obj_aliases {
                for &idx_alias in &idx_aliases {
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
    memo.insert(place, aliases.clone());
    aliases
}

pub(super) fn slot_aliases_with(
    place: Place,
    places: &Places,
    lookup: &impl Fn(Place) -> BTreeSet<Place>,
) -> BTreeSet<Place> {
    let mut aliases = BTreeSet::from([place]);
    let shape = places.shape(place);
    let mut memo = FxHashMap::default();
    if shape.head.starts_with('.') {
        if let [object] = shape.parts[..] {
            for alias in container_aliases_memo(object, places, lookup, &mut memo) {
                aliases.extend(places.renamed(place, object, alias));
            }
        }
    } else if shape.head == "[]" {
        if let [object, index] = shape.parts[..] {
            let obj_aliases = container_aliases_memo(object, places, lookup, &mut memo);
            let idx_aliases = container_aliases_memo(index, places, lookup, &mut memo);
            for &obj_alias in &obj_aliases {
                for &idx_alias in &idx_aliases {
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
    unaffected_sources(named_through, source, may_targets, places)
        .into_iter()
        .filter_map(|place| {
            let to: BTreeSet<_> =
                gen_targets.iter().filter_map(|&t| places.renamed(place, source, t)).collect();
            (!to.is_empty()).then(|| (group_in(same, place), to))
        })
        .collect()
}

/// Updates a `may_alias` set for an assignment `target = source` (where `must_targets` are the
/// definite write targets) and returns the `may_targets` that could be overwritten under this
/// alias relation. Strong writes (`must_targets`) kill old may-aliases; weak writes (`may_targets`)
/// leave existing may-aliases intact and add new possible aliases.
pub(super) fn update_may_alias(
    may_alias: &mut AliasSet,
    target: Place,
    source: Option<Place>,
    must_targets: &[Place],
    named_through: &[Vec<Place>],
    places: &Places,
) -> Vec<Place> {
    let may_targets: Vec<Place> =
        slot_aliases_with(target, places, &|p| may_group_in(may_alias, p)).into_iter().collect();
    let gen_may_targets: Vec<Place> = may_targets
        .iter()
        .copied()
        .filter(|&t| !places.parts_mention_any(t, must_targets))
        .collect();
    let may_copies: Vec<(BTreeSet<Place>, BTreeSet<Place>)> = source
        .map(|src| {
            unaffected_sources(named_through, src, must_targets, places)
                .into_iter()
                .filter_map(|place| {
                    let to_may: BTreeSet<Place> = gen_may_targets
                        .iter()
                        .filter_map(|&t| places.renamed(place, src, t))
                        .collect();
                    (!to_may.is_empty()).then(|| (may_group_in(may_alias, place), to_may))
                })
                .collect()
        })
        .unwrap_or_default();
    let must_stays = |place: &Place| !places.mentions_any(*place, must_targets);
    may_alias.retain(|&(a, b)| must_stays(&a) && must_stays(&b));
    for (from_may, to_may) in may_copies {
        let surviving: Vec<Place> = from_may.into_iter().filter(must_stays).collect();
        for &t in &to_may {
            for &f in &surviving {
                add_may_pair(may_alias, f, t);
            }
        }
        let to_vec: Vec<Place> = to_may.into_iter().collect();
        for (i, &a) in to_vec.iter().enumerate() {
            for &b in &to_vec[i + 1..] {
                add_may_pair(may_alias, a, b);
            }
        }
    }
    may_targets
}
