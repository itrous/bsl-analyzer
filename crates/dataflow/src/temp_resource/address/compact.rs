use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};

use super::MAX_PATHS;

pub(super) fn collapse_vec<T>(items: &mut Vec<T>, mut fold: impl FnMut(&mut T, &T)) {
    let mut iter = std::mem::take(items).into_iter();
    let Some(mut merged) = iter.next() else { return };
    for item in iter {
        fold(&mut merged, &item);
    }
    items.push(merged);
}

pub(super) fn normalize_vec<T: Clone + Ord>(
    items: &mut Vec<T>,
    dominated_by: impl Fn(&T, &T) -> bool,
) {
    items.sort();
    items.dedup();
    let entries = std::mem::take(items);
    for (idx, item) in entries.iter().enumerate() {
        let dominated = entries
            .iter()
            .enumerate()
            .any(|(other_idx, other)| other_idx != idx && dominated_by(item, other));
        if !dominated {
            items.push(item.clone());
        }
    }
}

pub(super) fn group_and_fold<T: Clone + Ord, K: Ord>(
    items: &mut Vec<T>,
    key_of: impl Fn(&T) -> K,
    mut fold: impl FnMut(&mut T, &T),
    dominated_by: impl Fn(&T, &T) -> bool,
) {
    let mut grouped: BTreeMap<K, T> = BTreeMap::new();
    for item in std::mem::take(items) {
        let key = key_of(&item);
        grouped.entry(key).and_modify(|existing| fold(existing, &item)).or_insert(item);
    }
    *items = grouped.into_values().collect();
    normalize_vec(items, dominated_by);
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct MergePair<K> {
    cost: K,
    left: usize,
    right: usize,
    left_ver: u32,
    right_ver: u32,
}

pub(super) fn greedy_fold_to_limit<T: Clone + Ord, K: Ord>(
    items: &mut Vec<T>,
    cost_of: impl Fn(&T, &T) -> K,
    mut fold: impl FnMut(&mut T, &T),
    dominated_by: impl Fn(&T, &T) -> bool,
) {
    if items.len() > 4 * MAX_PATHS {
        collapse_vec(items, fold);
        return;
    }
    let n = items.len();
    let mut alive = vec![true; n];
    let mut version = vec![0u32; n];
    let mut remaining = n;
    let mut heap: BinaryHeap<Reverse<MergePair<K>>> = BinaryHeap::with_capacity(n * n / 2);
    for i in 0..n {
        for j in (i + 1)..n {
            heap.push(Reverse(MergePair {
                cost: cost_of(&items[i], &items[j]),
                left: i,
                right: j,
                left_ver: 0,
                right_ver: 0,
            }));
        }
    }
    while remaining > MAX_PATHS {
        let Some(Reverse(pair)) = heap.pop() else { break };
        if !alive[pair.left]
            || !alive[pair.right]
            || version[pair.left] != pair.left_ver
            || version[pair.right] != pair.right_ver
        {
            continue;
        }
        let other = items[pair.right].clone();
        fold(&mut items[pair.left], &other);
        alive[pair.right] = false;
        version[pair.left] += 1;
        remaining -= 1;
        if remaining > MAX_PATHS {
            for (k, &is_alive) in alive.iter().enumerate() {
                if k != pair.left && is_alive {
                    let (left, right) = if pair.left < k { (pair.left, k) } else { (k, pair.left) };
                    heap.push(Reverse(MergePair {
                        cost: cost_of(&items[left], &items[right]),
                        left,
                        right,
                        left_ver: version[left],
                        right_ver: version[right],
                    }));
                }
            }
        }
    }
    let mut compacted = Vec::with_capacity(remaining);
    for (idx, item) in std::mem::take(items).into_iter().enumerate() {
        if alive[idx] {
            compacted.push(item);
        }
    }
    *items = compacted;
    normalize_vec(items, dominated_by);
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[test]
    fn greedy_fold_recomputes_only_merged_slot_pairs() {
        let mut items: Vec<usize> = (0..32).collect();
        let evals = Cell::new(0usize);
        greedy_fold_to_limit(
            &mut items,
            |&a, &b| {
                evals.set(evals.get() + 1);
                a.abs_diff(b)
            },
            |dst, &src| *dst = (*dst).min(src),
            |_, _| false,
        );
        assert_eq!(items.len(), MAX_PATHS);
        // 32*31/2 initial pairs + sum(k=16..30) recomputed pairs = 496 + 345 = 841.
        assert_eq!(evals.get(), 841);
    }
}
