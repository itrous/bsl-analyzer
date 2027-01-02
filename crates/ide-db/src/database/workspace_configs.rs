use super::*;

impl RootDatabaseImpl {
    /// Warm body inference for every method of a large module in parallel, before
    /// the sequential `infer_query` fold reads them from cache. Each method infers
    /// its own body and pulls callee return types via `method_return_type`, which
    /// projects `infer_method` — so a method's inference can recurse into another
    /// `infer_method`. Both queries carry salsa Fixpoint recovery, so recursive and
    /// mutually recursive call SCCs converge rather than panic, and the warming
    /// stays cycle safe under cross-thread demand. The payoff is when this module is
    /// the straggler tail of its batch chunk: the inner `par_iter` reclaims the
    /// cores left idle by the finished files. Returns the number of methods warmed,
    /// or 0 if the module has fewer than `min_methods` (priming a small module is
    /// pure overhead).
    pub fn prime_module_inference(&self, file_id: FileId, min_methods: usize) -> usize {
        use hir::HirDatabase;
        use rayon::prelude::*;

        let module_id = ModuleId { file_id };
        let method_ids: Vec<hir::MethodId> = self
            .module_bodies_ref(module_id)
            .iter_bodies()
            .map(|(local_id, _)| hir::MethodId { module: module_id, local_id })
            .collect();
        if method_ids.len() < min_methods {
            return 0;
        }
        let n = method_ids.len();
        method_ids.par_iter().for_each_with(self.clone(), |db, &method_id| {
            let method_input = hir::MethodIdInput::new(&*db, method_id);
            let _ = db.infer_method_ref(method_input);
        });
        n
    }

    /// Compute the source root's foreign handler bindings with the per-file work spread
    /// over the rayon pool. The query itself scans every file of the root one after
    /// another; asked first from inside a batch, it holds the asking worker - and every
    /// form module that asks next - for the whole scan.
    pub fn prime_foreign_handler_bindings(&self, source_root_id: base_db::SourceRootId) {
        self.prime_foreign_handler_bindings_while(source_root_id, || true);
    }

    /// [`Self::prime_foreign_handler_bindings`] for a caller that may be told to stop:
    /// `keep_going` is asked before each file and before the fold itself, and after a
    /// "no" the rest is left to whoever asks for the fold next. The per-file work runs
    /// on handles of its own, which a cancellation of this handle does not reach - the
    /// question is what stops them.
    pub fn prime_foreign_handler_bindings_while(
        &self,
        source_root_id: base_db::SourceRootId,
        keep_going: impl Fn() -> bool + Sync,
    ) {
        use rayon::prelude::*;

        let source_root_input = self.source_root_input(source_root_id);
        hir::foreign_handler_binding_scan_files(self, source_root_input).par_iter().for_each_with(
            self.clone(),
            |db, &file_id| {
                if keep_going() {
                    hir::prime_file_foreign_handler_bindings(&*db, file_id)
                }
            },
        );
        if keep_going() {
            let _ = hir::DefDatabase::workspace_foreign_handler_bindings(self, source_root_id);
        }
    }

    /// Warm the lexical reverse index behind `UnusedParameters`' foreign common-module
    /// callbacks: only the per-file shares and their fold, never semantic inference.
    pub fn prime_notify_module_names(&self, source_root_id: base_db::SourceRootId) {
        self.prime_notify_module_names_while(source_root_id, || true);
    }

    /// [`Self::prime_notify_module_names`] for a caller that may be told to stop; the
    /// remaining shares stay to whoever asks for the fold next.
    pub fn prime_notify_module_names_while(
        &self,
        source_root_id: base_db::SourceRootId,
        keep_going: impl Fn() -> bool + Sync,
    ) {
        use rayon::prelude::*;

        let source_root_input = self.source_root_input(source_root_id);
        hir::foreign_handler_binding_scan_files(self, source_root_input).par_iter().for_each_with(
            self.clone(),
            |db, &file_id| {
                if keep_going() && !db.file_is_unread(file_id) {
                    hir::prime_file_notify_module_names(&*db, file_id);
                }
            },
        );
        if keep_going() {
            let _ = hir::notify_module_name_index_query(self, source_root_input);
        }
    }

    pub(super) fn workspace_configs(&self) -> metadata::WorkspaceConfigsInput {
        metadata::WorkspaceConfigsInput::try_get(self)
            .expect("WorkspaceConfigsInput is created in RootDatabaseImpl::new")
    }

    pub(super) fn workspace_load_state(&self) -> metadata::WorkspaceLoadStateInput {
        metadata::WorkspaceLoadStateInput::try_get(self)
            .expect("WorkspaceLoadStateInput is created in RootDatabaseImpl::new")
    }

    /// Whether the host's initial workspace load has completed; see
    /// [`metadata::WorkspaceLoadStateInput`]. Reading it inside a tracked query
    /// records a dependency, so the finalize flip recomputes whatever resolved
    /// against the boot-window stub.
    pub fn workspace_load_complete(&self) -> bool {
        self.workspace_load_state().complete(self)
    }

    pub fn set_workspace_load_complete(&mut self, complete: bool) {
        use salsa::Setter;
        let input = self.workspace_load_state();
        input.set_complete(self).to(complete);
    }

    pub(super) fn global_config_revision_input(&self) -> GlobalConfigRevisionInput {
        GlobalConfigRevisionInput::try_get(self)
            .expect("GlobalConfigRevisionInput is created in RootDatabaseImpl::new")
    }

    /// The current revision for a registered config root, as recorded in its
    /// Salsa [`ConfigRevisionInput`](metadata::ConfigRevisionInput). Reading the
    /// input field here records a dependency on that specific root for the
    /// enclosing tracked query, so a later [`bump_config_revision`] invalidates
    /// only the queries that touched this root. Unregistered roots fall back to
    /// the global revision input, so they still record a dependency (coarse).
    pub fn config_revision(&self, root: &str) -> u32 {
        let key = metadata::canonicalize_configuration_path(root);
        match self.config_revisions.get(&key).map(|e| *e.value()) {
            Some(input) => input.revision(self),
            None => self.global_config_revision_input().revision(self),
        }
    }

    /// The longest registered config root that is a prefix of `path` (the same
    /// matching rule used by both reads and bumps, so their revision keys always
    /// agree). Reading the workspace config paths records a dependency, so a
    /// workspace reload invalidates every config-dependent query.
    pub fn longest_config_root_for_path(&self, path: &Path) -> Option<PathBuf> {
        let snapshot = self.workspace_configs_snapshot();
        let mut best: Option<(usize, PathBuf)> = None;
        snapshot.for_each_prepared_root(|_, _, configured, canonical| {
            if let Some(len) = vfs_helpers::match_root_prefix_len(path, configured, canonical) {
                if best.as_ref().is_none_or(|(best_len, _)| len >= *best_len) {
                    best = Some((len, configured.to_path_buf()));
                }
            }
        });
        best.map(|(_, root)| root)
    }

    /// The revision token to fold into a config's interned key for any reader
    /// concerned with `path` (a source file or a config root). Derives the root
    /// by [`longest_config_root_for_path`] so file readers and per-root config
    /// readers share one key; unmatched paths use the global fallback revision.
    pub fn config_root_revision_for_path(&self, path: &Path) -> u32 {
        match self.longest_config_root_for_path(path) {
            Some(root) => self.config_revision(&root.to_string_lossy()),
            None => self.global_config_revision_input().revision(self),
        }
    }

    pub fn try_file_text(&self, file_id: vfs::FileId) -> Option<base_db::FileTextInput> {
        self.files.try_file_text(file_id)
    }

    /// Create the [`ConfigRevisionInput`](metadata::ConfigRevisionInput) for a
    /// root if it does not exist yet. Must be called outside any tracked query
    /// (Salsa forbids creating inputs during query execution). Idempotent: an
    /// existing root keeps its accumulated revision so previously recorded
    /// dependencies stay valid across workspace reloads.
    pub fn ensure_config_revision_input(&mut self, root: &str) {
        let key = metadata::canonicalize_configuration_path(root);
        if self.config_revisions.contains_key(&key) {
            return;
        }
        let input = metadata::ConfigRevisionInput::builder(0)
            .durability(salsa::Durability::MEDIUM)
            .new(self);
        self.config_revisions.insert(key, input);
    }

    /// Bump one config root's revision, invalidating only the queries that read
    /// that root's configuration. Creates the input first if needed.
    pub fn bump_config_revision(&mut self, root: &str) {
        use salsa::Setter;
        self.clear_dir_root_caches();
        self.ensure_config_revision_input(root);
        let key = metadata::canonicalize_configuration_path(root);
        let input = match self.config_revisions.get(&key).map(|e| *e.value()) {
            Some(input) => input,
            None => return,
        };
        let current = input.revision(self);
        input.set_revision(self).to(current.wrapping_add(1));
    }

    /// Bump the revision for the config root that owns `path`, matched the same
    /// way reads derive their revision key. A path under no registered root bumps
    /// the global fallback instead.
    pub fn bump_config_for_path(&mut self, path: &Path) {
        use salsa::Setter;
        match self.longest_config_root_for_path(path) {
            Some(root) => self.bump_config_revision(&root.to_string_lossy()),
            None => {
                let input = self.global_config_revision_input();
                let current = input.revision(self);
                input.set_revision(self).to(current.wrapping_add(1));
            }
        }
    }

    /// Bump the revision for every config root that owns one of `paths`, each
    /// root at most once (so an N-file batch under one root is a single revision
    /// write, not N). Paths under no registered root bump the global fallback once.
    pub fn bump_config_for_paths<'a, I>(&mut self, paths: I)
    where
        I: IntoIterator<Item = &'a Path>,
    {
        use salsa::Setter;
        let mut roots: Vec<String> = Vec::new();
        let mut bump_global = false;
        for path in paths {
            match self.longest_config_root_for_path(path) {
                Some(root) => {
                    let key = metadata::canonicalize_configuration_path(&root.to_string_lossy());
                    if !roots.contains(&key) {
                        roots.push(key);
                    }
                }
                None => bump_global = true,
            }
        }
        for key in &roots {
            self.bump_config_revision(key);
        }
        if bump_global {
            let input = self.global_config_revision_input();
            let current = input.revision(self);
            input.set_revision(self).to(current.wrapping_add(1));
        }
    }

    /// Bump every config revision (all registered roots plus the global
    /// fallback). Used when the change is not attributable to a single root
    /// (e.g. metadata watch registration completing after the bootstrap load).
    pub fn bump_all_config_revisions(&mut self) {
        use salsa::Setter;
        self.clear_dir_root_caches();
        let inputs: Vec<metadata::ConfigRevisionInput> =
            self.config_revisions.iter().map(|e| *e.value()).collect();
        for input in inputs {
            let current = input.revision(self);
            input.set_revision(self).to(current.wrapping_add(1));
        }
        let global = self.global_config_revision_input();
        let current = global.revision(self);
        global.set_revision(self).to(current.wrapping_add(1));
    }

    /// Set the workspace config roots without dependency topology (every
    /// extension independent — the pre-`dependsOn` semantics). At most ONE entry
    /// may carry the `None` label (the base configuration); every other entry is
    /// an extension with a `Some(name)` label. Two `None` entries would silently be
    /// treated as two bases.
    ///
    /// Zero is legal and means an extension-only project, which has no base at all.
    /// Consumers that split base from extensions must handle it: such a project is
    /// bootstrapped once its own roots are listed, and the readers that take a
    /// single side read the file's visibility chain instead of a base — see
    /// [`Self::substrate_listings`].
    pub fn set_all_config_paths(
        &mut self,
        paths: Vec<(Option<String>, std::path::PathBuf)>,
        extension_scope: Option<bsl_metadata::ExtensionScope>,
    ) {
        let mut snapshot = metadata::WorkspaceConfigsSnapshot::from_paths(paths);
        snapshot.extension_scopes = snapshot
            .kinds
            .iter()
            .map(|kind| if *kind == metadata::RootKind::Extension { extension_scope } else { None })
            .collect();
        self.set_workspace_configs_snapshot(snapshot);
    }

    /// Set the full workspace-configs snapshot (roots + dependency closures +
    /// topology fingerprint) as ONE input write, so a project reload is atomic:
    /// no query can observe new paths with old closures or vice versa.
    pub fn set_workspace_configs_snapshot(&mut self, snapshot: metadata::WorkspaceConfigsSnapshot) {
        use salsa::Setter;
        assert_eq!(
            snapshot.paths.len(),
            snapshot.canonical_paths.len(),
            "workspace-configs snapshot: canonical_paths must parallel paths"
        );
        assert_eq!(
            snapshot.paths.len(),
            snapshot.closures.len(),
            "workspace-configs snapshot: closures must parallel paths"
        );
        assert_eq!(
            snapshot.paths.len(),
            snapshot.topological_order.len(),
            "workspace-configs snapshot: topological_order must cover every path"
        );
        assert_eq!(
            snapshot.paths.len(),
            snapshot.kinds.len(),
            "workspace-configs snapshot: kinds must parallel paths"
        );
        assert_eq!(
            snapshot.paths.len(),
            snapshot.extension_scopes.len(),
            "workspace-configs snapshot: extension_scopes must parallel paths"
        );
        assert!(
            snapshot.kinds.iter().zip(&snapshot.extension_scopes).all(|(kind, scope)| {
                matches!((kind, scope), (metadata::RootKind::Extension, _))
                    || (*kind != metadata::RootKind::Extension && scope.is_none())
            }),
            "workspace-configs snapshot: base and external roots cannot declare an extension Scope"
        );
        assert!(
            snapshot.closures.iter().flatten().all(|&dep| dep < snapshot.paths.len()),
            "workspace-configs snapshot: closure indices must point into paths"
        );
        assert!(
            snapshot.topological_order.iter().all(|&idx| idx < snapshot.paths.len()),
            "workspace-configs snapshot: topological_order indices must point into paths"
        );
        let mut unique_order = snapshot.topological_order.clone();
        unique_order.sort_unstable();
        unique_order.dedup();
        assert_eq!(
            unique_order.len(),
            snapshot.paths.len(),
            "workspace-configs snapshot: topological_order must not repeat paths"
        );
        for (_, path, _) in snapshot.prepared_roots() {
            self.ensure_config_revision_input(&path.to_string_lossy());
        }
        self.clear_dir_root_caches();
        let input = self.workspace_configs();
        input.set_snapshot(self).to(Arc::new(snapshot));
    }

    pub fn workspace_configs_snapshot(&self) -> Arc<metadata::WorkspaceConfigsSnapshot> {
        self.workspace_configs().snapshot(self)
    }

    pub fn all_config_paths(&self) -> Vec<(Option<String>, std::path::PathBuf)> {
        self.workspace_configs().snapshot(self).paths.clone()
    }

    /// The base and its extensions in topological order — the designer's view,
    /// with external objects left out. See [`metadata::WorkspaceConfigsSnapshot::designer_order`].
    pub fn designer_config_paths(&self) -> Vec<(Option<String>, std::path::PathBuf)> {
        let snapshot = self.workspace_configs_snapshot();
        snapshot.designer_order().map(|idx| snapshot.paths[idx].clone()).collect()
    }

    pub fn config_root_rank_and_label(&self, file_id: FileId) -> Option<(usize, Option<String>)> {
        let file_path = vfs_helpers::get_file_path(self, file_id)?;
        self.config_root_rank_for_path(&file_path)
    }

    /// The same ranking, addressed by PATH.
    ///
    /// A caller that already holds the path must not go back through the file id:
    /// graph batches intentionally register text and file→root inputs only for
    /// their own slice. Path lookup can use the shared root's exact FileId without
    /// those registrations, but this method's caller already has the path.
    /// See `CommonModuleCandidates::reflagged` for the same asymmetry.
    pub fn config_root_rank_for_path(
        &self,
        file_path: &std::path::Path,
    ) -> Option<(usize, Option<String>)> {
        let snapshot = self.workspace_configs_snapshot();
        let mut best: Option<(usize, usize, Option<String>)> = None;
        for (rank, &index) in snapshot.topological_order.iter().enumerate() {
            let configured = &snapshot.paths[index].1;
            let canonical = &snapshot.canonical_paths[index];
            if let Some(matched) =
                vfs_helpers::match_root_prefix_components(file_path, configured, canonical)
            {
                if best.as_ref().is_none_or(|(best_len, _, _)| matched >= *best_len) {
                    best = Some((matched, rank, snapshot.paths[index].0.clone()));
                }
            }
        }
        if !snapshot.external_owners.is_empty() {
            let base_rank = snapshot.topological_order.len();
            snapshot.for_each_prepared_root(|index, _, configured, canonical| {
                if index < snapshot.paths.len() {
                    return;
                }
                if let Some(matched) =
                    vfs_helpers::match_root_prefix_components(file_path, configured, canonical)
                {
                    let rank = base_rank + (index - snapshot.paths.len());
                    if best.as_ref().is_none_or(|(best_len, _, _)| matched >= *best_len) {
                        best = Some((matched, rank, None));
                    }
                }
            });
        }
        best.map(|(_, rank, label)| (rank, label))
    }

    pub fn visible_config_root_ranks(&self, file_id: FileId) -> Option<Vec<usize>> {
        let roots = self.visible_roots_for_file(file_id)?;
        Some(
            roots
                .main
                .iter()
                .chain(roots.chain.iter().map(|(_, path)| path))
                .filter_map(|path| self.config_root_rank_for_path(path).map(|(rank, _)| rank))
                .collect(),
        )
    }

    /// Set (or update) one config root's metadata structure listing. Must run
    /// outside any tracked query. On reload it updates the existing input in place
    /// so previously recorded `config_index`/`resolve_metadata_object` dependencies
    /// stay valid and re-derive from the new structure.
    pub fn set_metadata_listing(&mut self, root: &str, listing: metadata::MetadataListingData) {
        self.set_metadata_listing_snapshot(root, listing.into());
    }

    /// Install owner-prepared listing data while creating this storage's own
    /// Salsa input IDs. The Arc payloads can remain shared across storages.
    ///
    /// A field is written only when its value changes: a storage that follows an owner
    /// gets the whole listing again with every publication, and a write sends every
    /// query that read the field back to recompute — the whole configuration's parse
    /// among them.
    pub fn set_metadata_listing_snapshot(
        &mut self,
        root: &str,
        listing: metadata::MetadataListingSnapshot,
    ) {
        use salsa::Setter;
        self.metadata_listings_present.store(true, Ordering::Release);
        let key = metadata::canonicalize_configuration_path(root);
        let metadata::MetadataListingSnapshot {
            entries,
            defined_types,
            common_modules,
            event_subscriptions,
            scheduled_jobs,
            roles,
            http_services,
            web_services,
            integration_services,
            subsystems,
            common_attributes,
            document_journals,
            document_journals_incomplete,
        } = listing;
        match self.metadata_listings.get(&key).map(|e| *e.value()) {
            Some(input) => {
                macro_rules! set_changed {
                    ($($field:ident => $setter:ident),* $(,)?) => {$(
                        if *input.$field(self) != $field {
                            input.$setter(self).to($field);
                        }
                    )*};
                }
                set_changed!(
                    entries => set_entries,
                    defined_types => set_defined_types,
                    common_modules => set_common_modules,
                    event_subscriptions => set_event_subscriptions,
                    scheduled_jobs => set_scheduled_jobs,
                    roles => set_roles,
                    http_services => set_http_services,
                    web_services => set_web_services,
                    integration_services => set_integration_services,
                    subsystems => set_subsystems,
                    common_attributes => set_common_attributes,
                    document_journals => set_document_journals,
                    document_journals_incomplete => set_document_journals_incomplete,
                );
            }
            None => {
                let input = metadata::MetadataListingInput::builder(
                    entries,
                    defined_types,
                    common_modules,
                    event_subscriptions,
                    scheduled_jobs,
                    roles,
                    http_services,
                    web_services,
                    integration_services,
                    subsystems,
                    common_attributes,
                    document_journals,
                    document_journals_incomplete,
                )
                .durability(salsa::Durability::MEDIUM)
                .new(self);
                self.metadata_listings.insert(key, input);
            }
        }
    }

    /// The metadata structure-listing input for a config root, if one was set.
    /// Resolution consumers fold this through `resolve_metadata_object`.
    pub fn metadata_listing(&self, root: &str) -> Option<metadata::MetadataListingInput> {
        let key = metadata::canonicalize_configuration_path(root);
        self.metadata_listings.get(&key).map(|e| *e.value())
    }

    pub(super) fn has_metadata_listings(&self) -> bool {
        self.metadata_listings_present.load(Ordering::Acquire)
    }

    /// Copy a prepared metadata listing into storage-neutral values. A second
    /// Salsa storage must create its own inputs rather than reuse this input ID.
    pub fn metadata_listing_data(&self, root: &str) -> Option<metadata::MetadataListingData> {
        let snapshot = self.metadata_listing_snapshot(root)?;
        Some(metadata::MetadataListingData {
            entries: snapshot.entries.as_ref().clone(),
            defined_types: snapshot.defined_types.as_ref().clone(),
            common_modules: snapshot.common_modules.as_ref().clone(),
            event_subscriptions: snapshot.event_subscriptions.as_ref().clone(),
            scheduled_jobs: snapshot.scheduled_jobs.as_ref().clone(),
            roles: snapshot.roles.as_ref().clone(),
            http_services: snapshot.http_services.as_ref().clone(),
            web_services: snapshot.web_services.as_ref().clone(),
            integration_services: snapshot.integration_services.as_ref().clone(),
            subsystems: snapshot.subsystems.as_ref().clone(),
            common_attributes: snapshot.common_attributes.as_ref().clone(),
            document_journals: snapshot.document_journals.as_ref().clone(),
            document_journals_incomplete: snapshot.document_journals_incomplete,
        })
    }

    /// Clone the prepared Arc-backed fields without copying metadata names or
    /// allocating Salsa IDs from the source storage.
    pub fn metadata_listing_snapshot(
        &self,
        root: &str,
    ) -> Option<metadata::MetadataListingSnapshot> {
        let input = self.metadata_listing(root)?;
        Some(metadata::MetadataListingSnapshot {
            entries: input.entries(self).clone(),
            defined_types: input.defined_types(self).clone(),
            common_modules: input.common_modules(self).clone(),
            event_subscriptions: input.event_subscriptions(self).clone(),
            scheduled_jobs: input.scheduled_jobs(self).clone(),
            roles: input.roles(self).clone(),
            http_services: input.http_services(self).clone(),
            web_services: input.web_services(self).clone(),
            integration_services: input.integration_services(self).clone(),
            subsystems: input.subsystems(self).clone(),
            common_attributes: input.common_attributes(self).clone(),
            document_journals: input.document_journals(self).clone(),
            document_journals_incomplete: *input.document_journals_incomplete(self),
        })
    }

    /// The ONE per-file visibility resolver: the config roots a file may see.
    /// `chain` lists the file's transitive extension dependencies in stable
    /// topological order with the file's own extension LAST — so forward overlay
    /// composition applies dependencies before dependents, and reverse iteration
    /// gives replacement/name-lookup precedence (own first). A base-config file
    /// gets an empty chain; without declared dependencies the chain is exactly
    /// `[own]`, the pre-dependency semantics. `None` when no config roots are
    /// registered or the file's path is unknown.
    pub fn visible_roots_for_file(&self, file_id: FileId) -> Option<VisibleRoots> {
        let file_path = vfs_helpers::get_file_path(self, file_id)?;
        let snapshot = RootDatabaseImpl::workspace_configs_snapshot(self);
        if snapshot.paths.is_empty() {
            return None;
        }

        let mut best: Option<(usize, usize)> = None;
        let mut matched_extra_configured: Option<PathBuf> = None;
        snapshot.for_each_prepared_root(|index, _, configured, canonical| {
            if let Some(len) = vfs_helpers::match_root_prefix_len(&file_path, configured, canonical)
            {
                if best.is_none_or(|(best_len, _)| len >= best_len) {
                    best = Some((len, index));
                    matched_extra_configured =
                        (index >= snapshot.paths.len()).then(|| configured.to_path_buf());
                }
            }
        });
        let matched = best.map(|(_, index)| index);
        if let Some(configured) = matched_extra_configured {
            return Some(VisibleRoots { main: Some(configured), chain: Vec::new() });
        }
        let own = matched.filter(|index| snapshot.paths[*index].0.is_some());
        let main = own.and_then(|index| snapshot.external_owner(index)).map_or_else(
            || {
                snapshot
                    .paths
                    .iter()
                    .find_map(|(label, path)| label.is_none().then(|| path.clone()))
            },
            |owner| {
                owner.compilation_root().map(|root| {
                    let mut found = None;
                    snapshot.for_each_prepared_root(|_, _, configured, canonical| {
                        if found.is_none() && canonical == root.canonical_path {
                            found = Some(configured.to_path_buf());
                        }
                    });
                    found.unwrap_or_else(|| root.path.clone())
                })
            },
        );

        let chain = own
            .map(|own_idx| {
                let entry = |idx: usize| {
                    let (label, path) = &snapshot.paths[idx];
                    (label.clone().unwrap_or_default(), path.clone())
                };
                let mut chain: Vec<(String, PathBuf)> =
                    snapshot.closures[own_idx].iter().map(|&dep| entry(dep)).collect();
                chain.push(entry(own_idx));
                chain
            })
            .unwrap_or_default();

        Some(VisibleRoots { main, chain })
    }

    /// Owning extension qualifier for `path`, or `None` for the base configuration, external
    /// objects, or paths outside registered roots. Legacy extensions sharing a basename are
    /// disambiguated via [`bsl_config::extension_graph_qualifiers`].
    pub fn extension_name_for_path(&self, file_path: &Path) -> Option<String> {
        let snapshot = RootDatabaseImpl::workspace_configs_snapshot(self);
        let mut best: Option<(usize, usize)> = None;
        snapshot.for_each_prepared_root(|index, _, configured, canonical| {
            if let Some(len) = vfs_helpers::match_root_prefix_len(file_path, configured, canonical)
            {
                if best.is_none_or(|(best_len, _)| len >= best_len) {
                    best = Some((len, index));
                }
            }
        });
        let (_, index) = best?;
        if index >= snapshot.paths.len() || snapshot.kinds[index] != metadata::RootKind::Extension {
            return None;
        }
        let ext_entries: Vec<(usize, (String, PathBuf))> = snapshot
            .paths
            .iter()
            .enumerate()
            .filter(|(i, _)| snapshot.kinds[*i] == metadata::RootKind::Extension)
            .filter_map(|(i, (label, path))| Some((i, (label.clone()?, path.clone()))))
            .collect();
        let pos = ext_entries.iter().position(|(i, _)| *i == index)?;
        let pairs: Vec<(String, PathBuf)> = ext_entries.into_iter().map(|(_, pair)| pair).collect();
        bsl_config::extension_graph_qualifiers(&pairs).into_iter().nth(pos)
    }

    /// For `file_id`: the structure listing of the main config root and the
    /// listings of the file's visibility chain (dependencies first, own extension
    /// last), plus whether the per-MDO substrate is populated (the bootstrap ran
    /// for the roots this resolution touches). `None` if the file has no config
    /// root. Shared by the per-file resolvers so they pick the same roots and
    /// make the same bootstrapped-vs-fallback decision.
    pub(super) fn metadata_listings_for_file(
        &self,
        file_id: FileId,
    ) -> Option<(
        Option<metadata::MetadataListingInput>,
        Vec<Option<metadata::MetadataListingInput>>,
        bool,
    )> {
        let roots = match self.visible_roots_for_file(file_id) {
            Some(roots) => roots,
            // No registered config roots (single-file / batch mode): report "not
            // bootstrapped" with empty listings so callers reach their
            // whole-config fallback, exactly as before the chain resolver.
            // `None` overall remains reserved for a file with no known path.
            None => {
                vfs_helpers::get_file_path(self, file_id)?;
                VisibleRoots { main: None, chain: Vec::new() }
            }
        };

        let main_listing = roots.main.as_ref().map(|p| self.metadata_listing(&p.to_string_lossy()));
        let chain_listings: Vec<Option<metadata::MetadataListingInput>> =
            roots.chain.iter().map(|(_, p)| self.metadata_listing(&p.to_string_lossy())).collect();
        // "Bootstrapped" means every listing this resolution needs is present.
        // Which listings those are depends on the project: one with a base needs the
        // base listed, while an extension-only project has no base to list and is
        // served entirely by the chain. Demanding a base listing from a project that
        // has none would pin it to the whole-config fallback forever.
        //
        // With no config roots registered at all (the batch / CLI path that never
        // calls `set_workspace_configs`) the chain is empty and nothing is
        // bootstrapped, so callers reach their whole-config fallback. A root present
        // but without a listing (batch/graph/tests) is likewise not bootstrapped —
        // EVERY chain root must be listed, or the per-MDO path would silently drop a
        // dependency's objects.
        let base_ready = match roots.main {
            Some(_) => matches!(main_listing, Some(Some(_))),
            None => !roots.chain.is_empty(),
        };
        let bootstrapped = base_ready && chain_listings.iter().all(|l| l.is_some());

        Some((main_listing.flatten(), chain_listings, bootstrapped))
    }

    /// The listings a per-file lookup reads once the substrate is populated: the
    /// base when the project has one, otherwise the file's own visibility chain.
    ///
    /// Lookups that compose a base with an overlay take `main` and the chain apart
    /// themselves; this is for the ones that read a single side. Reading `main`
    /// alone would answer "not found" for an extension-only project, which has no
    /// base — while the whole-config fallback answers correctly from the extension.
    pub(super) fn substrate_listings(
        main_listing: Option<metadata::MetadataListingInput>,
        chain_listings: &[Option<metadata::MetadataListingInput>],
    ) -> Vec<metadata::MetadataListingInput> {
        match main_listing {
            Some(listing) => vec![listing],
            // The chain is stored dependencies-first with the file's own extension
            // last, but replacement runs the other way: the extension that owns the
            // file wins over the one it borrows from. Reading it forward would hand
            // back a dependency's object and quietly disagree with the whole-config
            // path, which composes the overlay.
            None => chain_listings.iter().rev().flatten().copied().collect(),
        }
    }

    /// Event subscriptions do not overlay another object's metadata: declarations
    /// in the base and every visible extension remain independently active. Keep
    /// the base first so a duplicate name retains the established base-first lookup.
    pub(super) fn visible_event_subscription_listings(
        main_listing: Option<metadata::MetadataListingInput>,
        chain_listings: &[Option<metadata::MetadataListingInput>],
    ) -> Vec<metadata::MetadataListingInput> {
        main_listing.into_iter().chain(chain_listings.iter().flatten().copied()).collect()
    }

    /// Names collected from several listings, deduplicated the way
    /// [`Self::subsystem_names_for_file`] does it: one chain can declare the same
    /// object in a dependency and in the extension that borrows it, and a list shown
    /// to the user must carry it once. Case-insensitive, because BSL names are.
    pub(super) fn dedup_names(names: impl IntoIterator<Item = String>) -> Vec<String> {
        let mut seen = HashSet::new();
        names.into_iter().filter(|name| seen.insert(name.fold_lower())).collect()
    }

    pub(super) fn extension_common_attributes_for_listing(
        &self,
        listing: metadata::MetadataListingInput,
        main_listing: Option<metadata::MetadataListingInput>,
        mdo_type: bsl_metadata::MdoType,
        name: &str,
    ) -> Option<bsl_metadata::ObjectCommonAttributes> {
        let snapshot = self.workspace_configs_snapshot();
        let owner = snapshot.paths.iter().enumerate().find_map(|(idx, (_, path))| {
            (self.metadata_listing(&path.to_string_lossy()) == Some(listing)).then_some(idx)
        })?;
        if snapshot.kinds[owner] != metadata::RootKind::Extension {
            return None;
        }
        let local = metadata::common_attribute_set(self, listing);
        let main = main_listing.map(|listing| metadata::common_attribute_set(self, listing));
        Some(match snapshot.extension_scopes[owner] {
            Some(scope) => local.for_extension_object(main.as_deref(), scope, mdo_type, name),
            None => local.for_legacy_object(mdo_type, name),
        })
    }
}
