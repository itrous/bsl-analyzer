use bsl_search::FileKey;

use super::GraphDb;

/// Bridges [`bsl_search::GraphContextProvider`] to the live [`crate::graph::GraphStore`].
///
/// It holds no handle of its own. Every render borrows one from the store for the
/// generation the provider was made for and returns it before the search engine goes on, so
/// no graph handle is held across embedding, queueing or a write to the search store.
pub(crate) struct GraphDbContextProvider {
    store: crate::graph::GraphStore,
    generation: u64,
    roots: Option<bsl_search::WorkspaceRoots>,
    owed: Option<crate::graph::OwedContextMarks>,
}

impl GraphDbContextProvider {
    /// `owed` is where marks for renders this provider failed are reported; without it they
    /// wait in the search store for the next consumption of leftover marks.
    pub(crate) fn new(
        store: crate::graph::GraphStore,
        generation: u64,
        roots: Option<&bsl_search::WorkspaceRoots>,
        owed: Option<crate::graph::OwedContextMarks>,
    ) -> Self {
        Self { store, generation, roots: roots.cloned(), owed }
    }

    fn method_id_for_key(&self, key: &FileKey, symbol_name: &str) -> Option<String> {
        let known =
            self.roots.as_ref().map_or(key.root_id == bsl_search::CONFIGURATION_ROOT_ID, |roots| {
                roots.contains_id(&key.root_id)
            });
        let ext = known.then(|| self.roots.as_ref().and_then(|r| r.extension_name_for_key(key)))?;
        ide::method_id_for_path_in_extension(&key.path, symbol_name, ext)
    }

    fn read_context(
        &self,
        id: Option<String>,
        render: impl FnOnce(&GraphDb, &str) -> anyhow::Result<Option<String>>,
    ) -> Result<Option<String>, bsl_search::GraphContextError> {
        let Some(id) = id else { return Ok(None) };
        self.store
            .read_if_available(Some(self.generation), |snapshot| render(&snapshot.graph, &id))
            .map_err(|e| bsl_search::GraphContextError(e.to_string()))?
            .map_err(|e| bsl_search::GraphContextError(e.to_string()))
    }
}

impl bsl_search::GraphContextProvider for GraphDbContextProvider {
    fn graph_context(&self, rel_path: &str, symbol_name: &str, kind: &str) -> Option<String> {
        self.try_graph_context(rel_path, symbol_name, kind).ok().flatten()
    }

    fn context_marks_owed(&self, mark_high: i64) {
        if let Some(owed) = &self.owed {
            owed.record(mark_high);
        }
    }

    fn try_graph_context(
        &self,
        rel_path: &str,
        symbol_name: &str,
        _kind: &str,
    ) -> Result<Option<String>, bsl_search::GraphContextError> {
        let path = std::path::Path::new(rel_path);
        let ext = if path.is_absolute() {
            self.roots.as_ref().and_then(|r| r.extension_name_for_path(path))
        } else if self.roots.as_ref().is_some_and(|r| r.has_extensions()) {
            return Ok(None);
        } else {
            None
        };
        self.read_context(
            ide::method_id_for_path_in_extension(rel_path, symbol_name, ext),
            |g, id| g.graph_context(id, self.roots.as_ref()),
        )
    }

    fn try_graph_context_for_key(
        &self,
        source_key: &FileKey,
        symbol_name: &str,
        _kind: &str,
    ) -> Result<Option<String>, bsl_search::GraphContextError> {
        self.read_context(self.method_id_for_key(source_key, symbol_name), |g, id| {
            g.graph_context(id, self.roots.as_ref())
        })
    }

    fn try_graph_context_with_source(
        &self,
        source_key: &FileKey,
        symbol_name: &str,
        _kind: &str,
        source: &str,
    ) -> Result<Option<String>, bsl_search::GraphContextError> {
        self.read_context(self.method_id_for_key(source_key, symbol_name), |g, id| {
            g.graph_context_with_source(id, source_key, source, self.roots.as_ref())
        })
    }
}
