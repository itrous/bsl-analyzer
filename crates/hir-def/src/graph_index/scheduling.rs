use super::*;
use std::time::{Duration, Instant};
#[derive(Default)]
pub(super) struct ScheduleTimes {
    pub inventory: Duration,
    pub warm: Duration,
    pub parallel: Duration,
}

pub(super) fn run_cached_index_batch<DB, T, R, F>(
    executor: &impl BatchExecutor,
    db: &DB,
    items: &[T],
    warm: &[ModuleId],
    size: impl Fn(&T) -> usize,
    f: F,
    times: &mut ScheduleTimes,
) -> Vec<R>
where
    DB: ConfigsDatabase + Clone + Send,
    T: Sync,
    R: Send,
    F: Fn(&DB, &T) -> R + Sync + Send,
{
    // Warm the configuration loader ONCE on THIS thread before the parallel region.
    // `bsl_metadata::load_from_directory` (reached through the lru-cached
    // `load_configuration` query) fans out over its own `rayon::scope`; if it ran
    // inside a parallel job, a free worker could steal a sibling job — carrying a
    // different `db` clone — into that scope and attach a second database to a thread
    // mid-query, which Salsa forbids. The clones share the `Zalsa`, so the per-module
    // jobs below find the loader cached and never open a nested scope; their own
    // per-file metadata/visibility work runs in the pool. It is the only internally
    // parallel query the build reaches (no type inference), so this warm-up closes
    // the window.
    //
    // Two disjoint root sets have to be covered. `configurations_inventory` loads the
    // DECLARED roots, which is what the resolvers' visibility path reads. That leaves
    // the roots the items' own files attribute to on disk — the same set only when
    // discovery declared every configuration present, and short by exactly the nested
    // ones when it did not.
    if !warm.is_empty() {
        // Preserve first-touch order from the eager loader followed by the runner.
        let start = Instant::now();
        db.warm_index_roots(warm);
        times.warm += start.elapsed();
        let start = Instant::now();
        let _ = db.configurations_inventory();
        times.inventory += start.elapsed();
    }
    let start = Instant::now();
    let results = executor.map_in_order_largest_first(db, items, size, |db, item| {
        let _guard = stdx::par_guard::enter_no_nested_parallelism();
        f(db, item)
    });
    times.parallel += start.elapsed();
    results
}
