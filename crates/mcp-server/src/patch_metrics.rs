//! The reload worker runs the patch synchronously. Buffer observations on that
//! thread so writing logs never extends the SQL watchdog or a reader pause.
use std::{
    cell::RefCell,
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

#[derive(Default)]
struct Sample {
    publication: Option<String>,
    phases: Vec<(&'static str, u64)>,
    counts: std::collections::BTreeMap<&'static str, usize>,
    projection: Option<(&'static str, Instant)>,
}

thread_local! {
    static CURRENT: RefCell<Option<Sample>> = const { RefCell::new(None) };
}

pub(crate) struct Attempt {
    previous: Option<Sample>,
    started: Instant,
    generation: u64,
    number: u64,
    published: bool,
}

impl Attempt {
    pub(crate) fn start(generation: u64) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let sample = tracing::enabled!(tracing::Level::INFO).then(Sample::default);
        Self {
            previous: CURRENT.replace(sample),
            started: Instant::now(),
            generation,
            number: NEXT.fetch_add(1, Ordering::Relaxed),
            published: false,
        }
    }

    pub(crate) fn published(&mut self, id: Option<&str>) {
        self.published = true;
        if let Some(id) = id {
            publication(id);
        }
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        let Some(mut sample) = CURRENT.replace(self.previous.take()) else { return };
        sample.finish_projection();
        tracing::info!(
            graph_operation = "incremental_timing",
            attempt = self.number, generation = self.generation,
            publication_id = sample.publication.as_deref(),
            published = self.published,
            total_us = self.started.elapsed().as_micros() as u64,
            phases_us = ?sample.phases, counts = ?sample.counts,
            "graph patch measurements"
        );
    }
}

fn record(f: impl FnOnce(&mut Sample)) {
    CURRENT.with_borrow_mut(|slot| {
        if let Some(s) = slot {
            f(s)
        }
    });
}

pub(crate) fn publication(id: &str) {
    record(|s| s.publication = Some(id.to_owned()));
}

pub(crate) fn count(key: &'static str, n: usize) {
    record(|s| *s.counts.entry(key).or_default() += n);
}

pub(crate) fn index_input(
    files: usize,
    unread: usize,
    bytes: usize,
    times: [(&'static str, std::time::Duration); 8],
) {
    count("index_input_reads", files);
    count("index_text_materialized", files - unread);
    count("index_materialized_bytes", bytes);
    record(|s| {
        for (name, duration) in times {
            if let Some((_, us)) = s.phases.iter_mut().find(|(key, _)| *key == name) {
                *us += duration.as_micros() as u64;
            } else {
                s.phases.push((name, duration.as_micros() as u64));
            }
        }
    });
}

pub(crate) fn index_pass(pass: &ide::IndexPass) {
    count("warm_pool_misses", pass.pool_misses);
    count("warm_batches", pass.warmups.len());
    for w in pass.warmups.iter().flatten() {
        count("warm_calls", 1);
        count("warm_directory_hits", w.hits);
        count("warm_modules", w.modules);
        count("warm_unique_keys", w.unique);
        count("warm_distinct_directories", w.dirs);
        count("warm_missing_roots", w.missing);
        for (key, value) in [
            ("warm_path_us", w.path),
            ("warm_walk_us", w.walk),
            ("warm_key_us", w.key),
            ("warm_load_us", w.load),
            ("warm_metadata_us", w.metadata),
            ("warm_visible_us", w.visible),
        ] {
            count(key, value.as_micros() as usize);
        }
    }
    count("index_lazy_reads_after_open", pass.lazy_reads as usize);
    let stats = &pass.stats;
    count("index_cache_hits", stats.hits);
    count("index_cache_misses", stats.misses);
    count("index_cache_changed", stats.changed);
    count("index_cache_absent", stats.misses - stats.changed - stats.unread);
    count("index_unread", stats.unread);
    count("index_cache_skipped", stats.skipped);
    count("index_topology_reset", stats.topology_reset);
    count("index_methods", stats.methods);
    count("index_cache_bytes", stats.bytes);
    count("index_lookup_worker_us", stats.lookup_worker_ns / 1000);
    count("index_context_worker_us", stats.context_worker.as_micros() as usize);
    count("index_extract_worker_us", stats.extract_worker.as_micros() as usize);
    count("index_text_worker_us", stats.text_worker.as_micros() as usize);
    for (name, elapsed) in [
        ("index_inventory", stats.inventory),
        ("index_runner_warm", stats.warm),
        ("index_warm_total", stats.warm + stats.inventory),
        ("index_parallel", stats.parallel),
        ("index_db_drop", pass.db_drop),
        ("index_open_batch", pass.open),
        ("index_extract", pass.extract),
        ("index_merge", pass.merge),
        ("index_clear_caches", pass.clear),
        ("index_order", pass.order),
    ] {
        record(|s| s.phases.push((name, elapsed.as_micros() as u64)));
    }
}

pub(crate) struct Timer(&'static str, Instant);

pub(crate) fn time(key: &'static str) -> Timer {
    Timer(key, Instant::now())
}

impl Drop for Timer {
    fn drop(&mut self) {
        record(|s| s.phases.push((self.0, self.1.elapsed().as_micros() as u64)));
    }
}

impl Sample {
    fn finish_projection(&mut self) {
        if let Some((name, start)) = self.projection.take() {
            self.phases.push((name, start.elapsed().as_micros() as u64));
        }
    }
}

pub(crate) fn projection(phase: &str) {
    record(|s| {
        let key = match phase {
            "reproject_index" => "index",
            "reproject_edges" => "edges",
            _ => {
                s.finish_projection();
                return;
            }
        };
        if s.projection.is_none_or(|(name, _)| name != key) {
            s.finish_projection();
            s.projection = Some((key, Instant::now()));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aborted_phases_stay_with_their_attempt() {
        let previous = CURRENT.replace(Some(Sample::default()));
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let run = || -> rusqlite::Result<()> {
            let _timer = time("write");
            conn.execute_batch("BEGIN; SELECT 1; ROLLBACK;")?;
            conn.execute_batch("invalid")
        };
        assert!(run().is_err());
        projection("reproject_index");
        projection("reproject_index");
        projection("reproject_edges");
        projection("done");
        publication("first");
        {
            let _nested = Attempt::start(2);
            publication("second");
        }
        let sample = CURRENT.replace(previous).unwrap();
        assert_eq!(sample.publication.as_deref(), Some("first"));
        assert_eq!(
            sample.phases.iter().map(|p| p.0).collect::<Vec<_>>(),
            ["write", "index", "edges"]
        );
    }
}
