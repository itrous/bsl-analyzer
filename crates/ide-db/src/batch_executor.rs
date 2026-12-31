//! Rayon-backed [`hir::graph_index::BatchExecutor`] adapter.
//!
//! Keeps thread-pool scheduling in the `ide` layer while `hir-def` remains free
//! of any `rayon` dependency.

use hir::graph_index::{largest_first_order, BatchExecutor};

/// Runs [`BatchExecutor`] workloads on a caller-supplied [`rayon::ThreadPool`].
#[derive(Clone, Copy)]
pub struct RayonBatchExecutor<'a>(pub &'a rayon::ThreadPool);

impl BatchExecutor for RayonBatchExecutor<'_> {
    fn map_in_order_largest_first<S, T, R>(
        &self,
        seed: &S,
        items: &[T],
        size: impl Fn(&T) -> usize,
        f: impl Fn(&S, &T) -> R + Sync + Send,
    ) -> Vec<R>
    where
        S: Clone + Send,
        T: Sync,
        R: Send,
    {
        map_in_order_largest_first(self.0, seed, items, size, f)
    }
}

/// Run `f(seed, item)` for every item on `pool`, with the results in `items` order
/// however the items were scheduled. Each job gets its own clone of `seed`. The
/// items run largest first by `size`, every worker taking the next-largest from one
/// cursor — a greedy longest-first schedule, which a split-and-steal `par_iter` over
/// a sorted list would not give (it hands each worker a contiguous run of the list).
pub fn map_in_order_largest_first<S, T, R>(
    pool: &rayon::ThreadPool,
    seed: &S,
    items: &[T],
    size: impl Fn(&T) -> usize,
    f: impl Fn(&S, &T) -> R + Sync + Send,
) -> Vec<R>
where
    S: Clone + Send,
    T: Sync,
    R: Send,
{
    use rayon::prelude::*;

    let order = largest_first_order(items, size);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let jobs = pool.current_num_threads().clamp(1, items.len().max(1));
    let seed = seed.clone();
    let parts: Vec<Vec<(usize, R)>> = pool.install(|| {
        (0..jobs)
            .into_par_iter()
            .with_max_len(1)
            .map_with(seed, |worker_seed, _| {
                let mut done = Vec::new();
                loop {
                    let at = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(&index) = order.get(at) else { break };
                    done.push((index, f(worker_seed, &items[index])));
                }
                done
            })
            .collect()
    });
    let mut results: Vec<Option<R>> = (0..items.len()).map(|_| None).collect();
    for (index, result) in parts.into_iter().flatten() {
        results[index] = Some(result);
    }
    results.into_iter().map(|result| result.expect("every item ran once")).collect()
}

#[cfg(test)]
mod tests {
    use super::map_in_order_largest_first;

    #[test]
    fn results_are_in_item_order_while_work_runs_largest_first() {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap();
        let items = [1usize, 100, 10, 1000];
        let ran = std::sync::Mutex::new(Vec::new());
        let results = map_in_order_largest_first(
            &pool,
            &(),
            &items,
            |&size| size,
            |(), &size| {
                ran.lock().unwrap().push(size);
                size * 2
            },
        );
        assert_eq!(results, vec![2, 200, 20, 2000]);
        assert_eq!(ran.into_inner().unwrap(), vec![1000, 100, 10, 1]);
    }

    #[test]
    fn every_item_runs_once_on_a_wide_pool() {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(8).build().unwrap();
        let items: Vec<usize> = (0..1000).map(|i| (i * 7919) % 97).collect();
        let results = map_in_order_largest_first(&pool, &0u8, &items, |&s| s, |_, &s| s + 1);
        assert_eq!(results, items.iter().map(|s| s + 1).collect::<Vec<_>>());
    }
}
