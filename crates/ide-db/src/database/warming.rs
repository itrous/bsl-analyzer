//! Batch-local observations. Never hold a lock during a query or filesystem walk.
use super::*;
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};
#[derive(Default)]
pub(super) struct Probe {
    samples: Mutex<Vec<WarmStats>>,
    misses: AtomicUsize,
}
#[derive(Default)]
pub struct WarmStats {
    pub modules: usize,
    pub unique: usize,
    pub dirs: usize,
    pub hits: usize,
    pub missing: usize,
    pub path: Duration,
    pub walk: Duration,
    pub key: Duration,
    pub load: Duration,
    pub metadata: Duration,
    pub visible: Duration,
}
impl RootDatabaseImpl {
    pub fn observe_graph_warmup(&mut self) {
        self.warm_probe = Some(Arc::default());
    }
    pub fn take_graph_warmup(&self) -> (Vec<WarmStats>, usize) {
        let Some(p) = &self.warm_probe else { return Default::default() };
        let stats = p.samples.lock().unwrap().drain(..).collect();
        (stats, p.misses.load(Ordering::Relaxed))
    }
    pub(super) fn note_pool_miss(&self) {
        if let Some(p) = &self.warm_probe {
            p.misses.fetch_add(1, Ordering::Relaxed);
        }
    }
    pub(super) fn warm_graph_roots(
        &self,
        modules: &[ModuleId],
        batch_cache: Option<&DirConfigRootCache>,
    ) {
        // Load each root through its own key rather than through
        // `module_metadata`: that query returns early for service modules whose
        // service resolves out of the DECLARED roots, so a representative can
        // report success without its attributed root ever being read — and the
        // dedup below would then skip every remaining module of that root.
        //
        // Deduped on the interned key, not the root path: two files of one root
        // under different declared roots carry different revisions, and it is
        // the key that the loader memoises.
        let mut warmed = rustc_hash::FxHashSet::default();
        let mut walked = rustc_hash::FxHashMap::default();
        let mut stats = WarmStats { modules: modules.len(), ..Default::default() };
        let timer = || self.warm_probe.as_ref().map(|_| Instant::now());

        let prepared = batch_cache.map(|cache| {
            use rayon::prelude::*;
            let start = timer();
            let paths: Vec<_> = modules
                .iter()
                .map(|module| vfs_helpers::get_file_path(self, module.file_id))
                .collect();
            if let Some(start) = start {
                stats.path = start.elapsed();
            }
            let start = timer();
            // Only paths cross the pool boundary. Loading and representative
            // selection stay on the caller in the original module order.
            let jobs: Vec<_> = paths
                .into_par_iter()
                .map(|path| {
                    path.map(|path| {
                        let (root, hit) = vfs_helpers::walk_cached(cache, &path);
                        (path, root, hit)
                    })
                })
                .collect();
            if let Some(start) = start {
                stats.walk = start.elapsed();
            }
            jobs
        });
        for (idx, module) in modules.iter().enumerate() {
            let (path, root) = if let Some(jobs) = &prepared {
                let Some((path, root, hit)) = &jobs[idx] else { continue };
                stats.hits += usize::from(*hit);
                (path.clone(), root.clone())
            } else {
                let Some(path) = vfs_helpers::get_file_path(self, module.file_id) else { continue };
                let root = find_configuration_root_in_pass(&path, &mut walked, &mut stats.hits);
                (path, root)
            };
            let start = timer();
            let Some(path_input) = self.configuration_input_with_walk(&path, root) else {
                stats.missing += 1;
                continue;
            };
            if let Some(start) = start {
                stats.key += start.elapsed();
            }
            if warmed.insert(path_input) {
                let start = timer();
                let _ = metadata::MetadataDb::load_configuration(self, path_input);
                if let Some(start) = start {
                    stats.load += start.elapsed();
                }
                let start = timer();
                // The per-file memos a batch also parks on (the extension merge
                // above all) hang off `module_metadata`, so one representative
                // still pays for them here rather than inside the pool.
                let _ = hir::DefDatabase::module_metadata(self, *module);
                if let Some(start) = start {
                    stats.metadata += start.elapsed();
                }
                let start = timer();
                // Inference resolves global names over every root the module sees, not
                // only its own; a root reached only that way would otherwise load first
                // inside a pool job, where the loader's `rayon::scope` lets the waiting
                // worker steal a sibling job that carries another database clone.
                let _ = RootDatabase::get_all_configurations(self, module.file_id);
                if let Some(start) = start {
                    stats.visible += start.elapsed();
                }
            }
        }
        if let Some(probe) = &self.warm_probe {
            stats.unique = warmed.len();
            stats.dirs = batch_cache.map_or_else(|| walked.len(), |cache| cache.len());
            let mut samples = probe.samples.lock().unwrap();
            samples.push(stats);
        }
    }
}

impl RootDatabaseImpl {
    /// These owners can affect form attributes or register fields, but their metadata
    /// builders never override the module type's execution context. Resolve everything
    /// else (in particular adopted common modules) through the full visibility chain.
    pub(super) fn index_dispatch_context(&self, module: ModuleId) -> Option<hir::ExecutionContext> {
        use bsl_metadata::ModuleType;
        let kind = vfs_helpers::get_file_path(self, module.file_id)
            .and_then(|path| metadata::get_module_type_from_uri(&path.to_string_lossy()));
        match kind {
            Some(
                kind @ (ModuleType::FormModule
                | ModuleType::CommandModule
                | ModuleType::ObjectModule
                | ModuleType::ManagerModule
                | ModuleType::RecordSetModule
                | ModuleType::ValueManagerModule),
            ) => hir::default_execution_context(kind),
            _ => hir::DefDatabase::module_metadata(self, module).execution_context,
        }
    }
}
