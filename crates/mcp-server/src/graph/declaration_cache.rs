//! One bounded, disposable syntax cache per GraphState. No publication,
//! connection or workspace lease is retained. Concurrent passes can miss
//! the cache, but never hold the mutex while reading files or running Rayon.
use ide::graph_index::DeclarationCache;
use std::sync::Mutex;

#[derive(Default)]
pub(crate) struct WorkspaceDeclarations(Mutex<Option<DeclarationCache>>);

impl WorkspaceDeclarations {
    pub(crate) fn take(&self) -> DeclarationCache {
        let prior = super::state::lock_recover(&self.0).take();
        prior.unwrap_or_else(|| {
            DeclarationCache::new(128 * 1024 * 1024, |text| {
                *blake3::hash(text.as_bytes()).as_bytes()
            })
        })
    }

    pub(crate) fn restore(&self, cache: DeclarationCache) {
        let retired = super::state::lock_recover(&self.0).replace(cache);
        drop(retired);
    }
}
