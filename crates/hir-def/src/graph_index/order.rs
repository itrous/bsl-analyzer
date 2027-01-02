use super::*;

impl GraphRowEncoder<'_> {
    /// The method nodes of the index (the set of [`GraphIndex::method_nodes`]) in the
    /// order of their durable ids: modules by id prefix, methods by name within one.
    /// A store clustered by the id then takes them as appends instead of inserts all
    /// over its tree, and namesake declarations of one module — which share an id —
    /// arrive first-declared first, so which of them the store keeps is the same
    /// every build rather than whichever a hash order put first.
    ///
    /// Only the order within a module is exact: across modules the prefix order
    /// differs from the id order where one prefix is a prefix of another, which costs
    /// the store nothing.
    pub fn method_nodes_in_id_order(&self) -> impl Iterator<Item = MethodId> + '_ {
        self.ordered_methods(self.index.modules())
    }

    /// Exactly the full walk filtered to selected modules. Iterate the original
    /// keys to retain the stable tie order even for identical prefixes and paths.
    pub fn selected_method_nodes(
        &self,
        selected: &FxHashSet<ModuleId>,
    ) -> impl Iterator<Item = MethodId> + '_ {
        self.ordered_methods(
            self.index.modules().filter(|m| selected.contains(m)).collect::<Vec<_>>().into_iter(),
        )
    }

    fn ordered_methods(
        &self,
        modules: impl Iterator<Item = ModuleId>,
    ) -> impl Iterator<Item = MethodId> + '_ {
        let mut modules: Vec<(String, Option<&str>, ModuleId)> = modules
            .map(|module| {
                (
                    self.method_id_prefix(module).0,
                    self.paths.get(&module.file_id).map(String::as_str),
                    module,
                )
            })
            .collect();
        modules.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        modules.into_iter().flat_map(move |(_, _, module)| {
            let mut entries: Vec<&GraphMethodEntry> =
                self.index.module_method_entries(module).unwrap_or_default().iter().collect();
            // Stable, so namesakes keep their declaration order (their ordinal).
            entries.sort_by(|a, b| a.name.as_str().cmp(b.name.as_str()));
            entries.into_iter().map(move |entry| MethodId { module, local_id: entry.local_id })
        })
    }
}
