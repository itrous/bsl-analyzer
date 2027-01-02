//! Only syntax-derived facts can be shared across projection attempts.
use super::*;

impl GraphIndex {
    pub(super) fn declarations(
        db: &dyn ConfigsDatabase,
        module: ModuleId,
        text: &str,
    ) -> Vec<GraphMethodEntry> {
        let item_tree = db.item_tree(module.file_id);
        let mut all = crate::call_graph::extract_graph_methods(&item_tree);
        for entry in &mut all {
            let start = u32::from(entry.name_range.start()) as usize;
            let end = u32::from(entry.sig_end) as usize;
            entry.signature_hash = text.get(start..end).map_or(0, signature_hash);
        }
        all
    }

    pub(super) fn module_context(
        db: &dyn ConfigsDatabase,
        module: ModuleId,
    ) -> (Option<MethodDispatch>, bool, Option<String>) {
        let module_dispatch = db
            .module_metadata(module)
            .execution_context
            .and_then(MethodDispatch::from_execution_context);
        (module_dispatch, db.file_is_unread(module.file_id), db.file_extension_name(module.file_id))
    }
}

// The cache is scoped to one workspace. A scan ordinal is usable only while
// the entire FileId -> walked path mapping is unchanged. The digest is of
// the text actually registered in this batch, never an mtime or a signature.
struct Cached {
    digest: [u8; 32],
    entries: Arc<[GraphMethodEntry]>,
    bytes: usize,
}

pub struct DeclarationCache {
    digest: fn(&str) -> [u8; 32],
    limit: usize,
    paths: FxHashMap<FileId, String>,
    slots: FxHashMap<FileId, Cached>,
    bytes: usize,
}

#[derive(Default)]
pub struct DeclarationStats {
    pub hits: usize,
    pub misses: usize,
    pub changed: usize,
    pub unread: usize,
    pub skipped: usize,
    pub methods: usize,
    pub bytes: usize,
    pub topology_reset: usize,
    /// Aggregate worker time, not the duration of the parallel region.
    pub lookup_worker_ns: usize,
    pub context_worker: std::time::Duration,
    pub extract_worker: std::time::Duration,
    pub text_worker: std::time::Duration,
    pub inventory: std::time::Duration,
    pub warm: std::time::Duration,
    pub parallel: std::time::Duration,
}

impl DeclarationCache {
    pub fn new(limit: usize, digest: fn(&str) -> [u8; 32]) -> Self {
        Self { digest, limit, paths: Default::default(), slots: Default::default(), bytes: 0 }
    }

    pub fn prepare(&mut self, paths: &FxHashMap<FileId, String>, stats: &mut DeclarationStats) {
        if &self.paths == paths {
            return;
        }
        stats.topology_reset = usize::from(!self.paths.is_empty());
        self.slots = FxHashMap::default();
        self.paths = FxHashMap::default();
        self.bytes = 0;
        let estimate = paths
            .values()
            .map(|p| p.len() + 2 * std::mem::size_of::<(FileId, String)>())
            .sum::<usize>();
        if estimate <= self.limit {
            self.paths = paths.clone();
            self.bytes = estimate;
        }
    }

    fn replace(
        &mut self,
        id: FileId,
        digest: Option<[u8; 32]>,
        entries: &Arc<[GraphMethodEntry]>,
        stats: &mut DeclarationStats,
    ) {
        if let Some(old) = self.slots.remove(&id) {
            self.bytes -= old.bytes;
        }
        let Some(digest) = digest else { return };
        // Estimate retained declarations, string payload and hash-table slack.
        let bytes = std::mem::size_of_val(entries.as_ref())
            + entries.iter().map(|e| e.name.as_str().len()).sum::<usize>()
            + 2 * std::mem::size_of::<(FileId, Cached)>()
            + 2 * std::mem::size_of::<usize>();
        if !self.paths.contains_key(&id) || self.bytes.saturating_add(bytes) > self.limit {
            stats.skipped += 1;
            return;
        }
        self.slots.insert(id, Cached { digest, entries: Arc::clone(entries), bytes });
        self.bytes += bytes;
    }
}

impl GraphIndex {
    /// Preserve the ordinary batch load, unread barrier and effective dispatch.
    /// Only the item tree and header extraction can be skipped on a hit.
    pub fn add_batch_cached<DB: ConfigsDatabase + Clone + Send>(
        &mut self,
        executor: &impl BatchExecutor,
        db: &DB,
        batch: &[ModuleId],
        lengths: &[usize],
        cache: &mut DeclarationCache,
        stats: &mut DeclarationStats,
    ) -> (std::time::Duration, std::time::Duration) {
        let start = std::time::Instant::now();
        assert_eq!(batch.len(), lengths.len());
        let mut times = scheduling::ScheduleTimes::default();
        let jobs: Vec<_> = batch.iter().copied().zip(lengths.iter().copied()).collect();
        let extracted = scheduling::run_cached_index_batch(
            executor,
            db,
            &jobs,
            batch,
            |job| job.1,
            |db, &(module, _)| {
                let text_start = std::time::Instant::now();
                let text = db.file_text(module.file_id);
                let text_time = text_start.elapsed();
                let context_start = std::time::Instant::now();
                let dispatch = db
                    .index_execution_context(module)
                    .and_then(MethodDispatch::from_execution_context);
                let unread = db.file_is_unread(module.file_id);
                let extension = db.file_extension_name(module.file_id);
                let context = context_start.elapsed();
                let lookup = std::time::Instant::now();
                let digest = (!unread).then(|| (cache.digest)(&text));
                let cached = digest
                    .and_then(|hash| cache.slots.get(&module.file_id).filter(|c| c.digest == hash));
                let lookup_ns = lookup.elapsed().as_nanos() as usize;
                let extract_start = std::time::Instant::now();
                let entries = cached.map_or_else(
                    || Self::declarations(db, module, &text).into(),
                    |c| Arc::clone(&c.entries),
                );
                (
                    module,
                    dispatch,
                    unread,
                    extension,
                    digest,
                    cached.is_some(),
                    entries,
                    lookup_ns,
                    text_time,
                    context,
                    extract_start.elapsed(),
                )
            },
            &mut times,
        );
        stats.inventory += times.inventory;
        stats.warm += times.warm;
        stats.parallel += times.parallel;
        let extract = start.elapsed();
        let merge = std::time::Instant::now();
        for (
            module,
            dispatch,
            unread,
            extension,
            digest,
            hit,
            entries,
            lookup_ns,
            text_time,
            context,
            method_time,
        ) in extracted
        {
            stats.text_worker += text_time;
            stats.context_worker += context;
            if !hit {
                stats.extract_worker += method_time;
            }
            stats.lookup_worker_ns += lookup_ns;
            stats.methods += entries.len();
            if hit {
                stats.hits += 1;
            } else {
                stats.misses += 1;
                stats.changed += usize::from(!unread && cache.slots.contains_key(&module.file_id));
                stats.unread += usize::from(unread);
                cache.replace(module.file_id, digest, &entries, stats);
            }
            self.insert_shared(module, entries, dispatch, unread, extension);
        }
        stats.bytes = cache.bytes;
        (extract, merge.elapsed())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn declaration_cache_bounds_growth_and_releases_entries() {
        let mut cache = DeclarationCache::new(4096, |_| [0; 32]);
        let mut stats = DeclarationStats::default();
        let id = FileId(1);
        let mut paths = FxHashMap::from_iter([(id, "/a".to_owned())]);
        cache.prepare(&paths, &mut stats);
        let entry: Arc<[GraphMethodEntry]> = Arc::from([]);
        let weak = Arc::downgrade(&entry);
        cache.replace(id, Some([1; 32]), &entry, &mut stats);
        let size = cache.bytes;
        drop(entry);
        assert!(weak.upgrade().is_some());
        for i in 2..=101 {
            cache.replace(id, Some([i; 32]), &Arc::from([]), &mut stats);
            assert_eq!(cache.bytes, size);
        }
        assert!(weak.upgrade().is_none());
        paths.insert(id, "/renamed".into());
        cache.prepare(&paths, &mut stats);
        assert_eq!(stats.topology_reset, 1);
        assert!(cache.slots.is_empty());
        let mut tiny = DeclarationCache::new(1, |_| [0; 32]);
        tiny.prepare(&paths, &mut stats);
        tiny.replace(id, Some([1; 32]), &Arc::from([]), &mut stats);
        assert!(tiny.slots.is_empty());
        assert_eq!(stats.skipped, 1);
    }
}
