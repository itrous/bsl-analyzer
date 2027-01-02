use super::*;

impl RootDatabaseImpl {
    /// The `Ext/Module.bsl` body file id(s) of the common module `name` visible to
    /// `file_id` — base + the file's own extension. A borrowed module has a base
    /// body and an extension body; both are returned so method/parameter validation
    /// sees the merged surface. The scoped counterpart of the former all-config
    /// `find_common_module_files_anywhere`: body ids come straight from the substrate
    /// when bootstrapped, otherwise from a scoped root-relative URI scan.
    /// Bodies of a metadata object's module that `file_id` may resolve against,
    /// ordered by config-root rank so the base declaration wins.
    ///
    /// The path-derived index answers by PATH order and knows nothing of root
    /// topology, so on its own it hands a caller the body of an extension the
    /// caller never declared a dependency on. Filtering happens here rather than
    /// in `hir-def` because the ranks live here.
    ///
    /// `None` — the file has no configured visibility at all, and the caller keeps
    /// the path index. `Some(empty)` — no VISIBLE root holds such a body, which is
    /// a real absence; see the trait doc for why this differs from the common
    /// module.
    pub fn resolve_mdo_module_files_for_file(
        &self,
        file_id: FileId,
        role: hir::MdoModuleRole,
        mdo_type: bsl_metadata::MdoType,
        name: &str,
    ) -> Option<hir::CommonModuleBodies> {
        let visible_ranks = self.visible_config_root_ranks(file_id)?;

        if let Some(kind) = bsl_metadata::ExternalObjectKind::of_mdo_type(mdo_type) {
            let mut bodies = hir::CommonModuleBodies::default();
            if role != hir::MdoModuleRole::Object {
                return Some(bodies);
            }
            let path = vfs_helpers::get_file_path(self, file_id)?;
            let snapshot = self.workspace_configs_snapshot();
            let Some((configured, canonical, own_kind)) = snapshot.external_root_of_path(&path)
            else {
                return Some(bodies);
            };
            if own_kind != kind {
                return Some(bodies);
            }
            let Some(object) = self.resolve_metadata_object_for_file(file_id, mdo_type, name)
            else {
                return Some(bodies);
            };
            let source_root = self.file_source_root_input(file_id).source_root_id(self);
            let source_root = self.source_root_input(source_root);
            // When the metadata substrate is bootstrapped, derive the body path strictly
            // from the enrolled external descriptor so (a) non-ASCII Russian collection
            // casing on disk (`внешниеобработки`) matches verbatim and (b) a leftover
            // Designer `Name/Ext/ObjectModule.bsl` cannot hijack an active EDT `.mdo` root.
            let enrolled_main = self
                .metadata_listing(&configured.to_string_lossy())
                .or_else(|| self.metadata_listing(&canonical.to_string_lossy()))
                .and_then(|listing| {
                    let main_id =
                        metadata::config_index(self, listing).lookup(mdo_type, &object.name)?.main;
                    let meta_root = self.try_source_root_input(base_db::METADATA_SOURCE_ROOT)?;
                    meta_root
                        .root(self)
                        .file_set()
                        .path_for_file(&main_id)
                        .map(|p| p.as_path().to_path_buf())
                });
            let main_path = enrolled_main.or_else(|| {
                let scoped = bsl_metadata::ScopedFs::new(&snapshot.source_exclusions);
                bsl_metadata::external_object::external_object_xml(&configured, &scoped).or_else(
                    || bsl_metadata::external_object::external_object_xml(&canonical, &scoped),
                )
            });
            if let Some(main_path) = main_path {
                if let Some((candidate_path, modes)) =
                    bsl_metadata::external_object::external_object_module_path_from_descriptor(
                        &main_path,
                    )
                {
                    let mut attempts = vec![candidate_path.clone()];
                    if let Ok(rel) = candidate_path.strip_prefix(&configured) {
                        attempts.push(canonical.join(rel));
                    } else if let Ok(rel) = candidate_path.strip_prefix(&canonical) {
                        attempts.push(configured.join(rel));
                    }
                    // Resolve symlinked object/collection directories below the root
                    // (e.g. `src/ExternalReports/T -> src/physical/T`) where metadata is
                    // keyed by the logical path and BSL bodies by their canonical path.
                    for (canon_target, logical_alias) in self.metadata_symlink_aliases().iter() {
                        if let Ok(rel) = candidate_path.strip_prefix(logical_alias) {
                            attempts.push(canon_target.join(rel));
                        }
                    }
                    if !self.metadata_snapshot_only() {
                        if let Ok(canon_cand) = std::fs::canonicalize(&candidate_path) {
                            attempts.push(canon_cand);
                        } else if let (Some(parent), Some(file_name)) =
                            (candidate_path.parent(), candidate_path.file_name())
                        {
                            if let Ok(canon_parent) = std::fs::canonicalize(parent) {
                                attempts.push(canon_parent.join(file_name));
                            }
                        }
                    }
                    for attempt in attempts {
                        let candidate = attempt.to_string_lossy().into_owned();
                        if let Some(file) =
                            base_db::resolve_vfs_path_ci_query(self, source_root, candidate, modes)
                        {
                            bodies.push(file, self.file_is_unread(file));
                            break;
                        }
                    }
                }
                return Some(bodies);
            }
            'roots: for root in [configured, canonical] {
                for (candidate_path, modes) in
                    bsl_metadata::external_object::external_object_module_candidates(
                        &root,
                        kind,
                        &object.name,
                    )
                {
                    let candidate = candidate_path.to_string_lossy().into_owned();
                    if let Some(file) =
                        base_db::resolve_vfs_path_ci_query(self, source_root, candidate, modes)
                    {
                        bodies.push(file, self.file_is_unread(file));
                        break 'roots;
                    }
                }
            }
            return Some(bodies);
        }

        let source_root_id = self.file_source_root_input(file_id).source_root_id(self);
        let index = <Self as hir::DefDatabase>::module_index(self, source_root_id);
        let name = hir::Name::new(name);

        let candidates: Vec<FileId> = match role {
            hir::MdoModuleRole::Manager => hir::ManagerType::from_mdo_type(mdo_type)
                .map(|manager_type| index.manager_candidates(manager_type, &name).to_vec())
                .unwrap_or_default(),
            hir::MdoModuleRole::Object => index.object_module_candidates(mdo_type, &name).to_vec(),
            hir::MdoModuleRole::RecordSet => index.record_set_candidates(mdo_type, &name).to_vec(),
        };

        // Paths come from the source root's own file set: graph batches resolve
        // against the full root while registering file→root inputs only for their
        // own slice.
        let source_root = self.source_root_input(source_root_id).root(self);
        let file_set = source_root.file_set();
        let rank_of = |file: FileId| -> Option<usize> {
            let path = file_set.path_for_file(&file)?.as_path().to_path_buf();
            self.config_root_rank_for_path(&path).map(|(rank, _)| rank)
        };

        // Only a body whose root is KNOWN and not visible is dropped. A body that
        // sits outside every configured root has no rank, and topology says
        // nothing about it — the path index hands it over today, and removing it
        // here would be a second, unasked-for change of behaviour.
        // `effective_module_exports_query` drops those instead, and can afford to:
        // it composes a surface, while this decides an answer.
        let mut files: Vec<(FileId, usize)> = candidates
            .into_iter()
            .filter_map(|file| match rank_of(file) {
                Some(rank) if !visible_ranks.contains(&rank) => None,
                Some(rank) => Some((file, rank)),
                None if self.file_compilation_context(file_id).is_some() => None,
                None => Some((file, usize::MAX)),
            })
            .collect();
        files.sort_by_key(|&(_, rank)| rank);

        let mut out = hir::CommonModuleBodies::default();
        for (file, _) in files {
            out.push(file, self.file_is_unread(file));
        }
        Some(out)
    }

    pub fn resolve_common_module_files_for_file(
        &self,
        file_id: FileId,
        name: &str,
    ) -> hir::CommonModuleBodies {
        let mut out = hir::CommonModuleBodies::default();
        let Some((main_listing, chain_listings, bootstrapped)) =
            self.metadata_listings_for_file(file_id)
        else {
            return out;
        };

        if bootstrapped {
            for listing in
                chain_listings.iter().rev().cloned().chain(std::iter::once(main_listing)).flatten()
            {
                let index = metadata::common_module_index(self, listing);
                let readable = index.lookup_module_file(name);
                let unread = index.lookup_unread_module_file(name);
                if let Some(fid) = readable {
                    out.push(fid, self.file_is_unread(fid));
                }
                if let Some(fid) = unread {
                    out.push(fid, self.file_is_unread(fid));
                }
                if index.lookup(name).is_some() && readable.is_none() && unread.is_none() {
                    out.mark_missing_expected_body();
                }
            }
            return out;
        }

        use bsl_metadata::traits::Module;

        let Some(file_path) = vfs_helpers::get_file_path(self, file_id) else {
            return out;
        };
        let paths = RootDatabaseImpl::all_config_paths(self);

        let body_in = |root: &std::path::Path| -> (bool, Option<FileId>) {
            let path_input = metadata::intern_configuration_path(
                self,
                &root.to_string_lossy(),
                self.config_root_revision_for_path(root),
            );
            let config = self.load_configuration(path_input);
            let Some(module) = config.find_common_module(name) else {
                return (false, None);
            };
            let body = module.uri().and_then(|uri| {
                let vfs_path = vfs::VfsPath::new(root.join(uri).to_string_lossy().into_owned());
                self.resolve_vfs_path(SourceRootId(0), &vfs_path)
            });
            (true, body)
        };

        // The scan resolves a URI to an id without ever reading it, so readability is
        // asked here — the same question the substrate branch answers from its index.
        let admit = |out: &mut hir::CommonModuleBodies, fid: FileId| {
            out.push(fid, self.file_is_unread(fid))
        };

        if paths.is_empty() {
            if let Some(root) = vfs_helpers::find_configuration_root(self, &file_path) {
                let (declared, body) = body_in(&root);
                if let Some(fid) = body {
                    admit(&mut out, fid);
                } else if declared {
                    out.mark_missing_expected_body();
                }
            }
            return out;
        }

        let Some(roots) = self.visible_roots_for_file(file_id) else {
            return out;
        };
        for root in roots.chain.iter().rev().map(|(_, p)| p).chain(roots.main.as_ref()) {
            let (declared, body) = body_in(root);
            if let Some(fid) = body {
                admit(&mut out, fid);
            } else if declared {
                out.mark_missing_expected_body();
            }
        }
        out
    }

    /// Fixed application-module body files visible to `file_id`, in overlay
    /// composition order (base first). An empty result is complete: every visible
    /// root was examined and none contained that fixed path.
    pub fn resolve_application_module_files_for_file(
        &self,
        file_id: FileId,
        kind: hir::ApplicationModuleKind,
    ) -> Option<hir::CommonModuleBodies> {
        let file_id_input = base_db::FileIdInput::new(self, file_id);
        queries::application_module_files_query(self, file_id_input, kind)
    }

    pub(super) fn resolve_application_module_files_uncached_impl(
        &self,
        file_id: FileId,
        kind: hir::ApplicationModuleKind,
    ) -> Option<hir::CommonModuleBodies> {
        use base_db::SourceDatabase;
        if self
            .file_compilation_context(file_id)
            .is_some_and(|context| context.origin == hir::CompilationContextOrigin::Unknown)
        {
            return None;
        }

        let file_path = vfs_helpers::get_file_path(self, file_id)?;
        let roots = if RootDatabaseImpl::all_config_paths(self).is_empty() {
            vec![vfs_helpers::find_configuration_root(self, &file_path)?]
        } else {
            let visible = self.visible_roots_for_file(file_id)?;
            visible
                .main
                .into_iter()
                .chain(visible.chain.into_iter().map(|(_, path)| path))
                .collect()
        };
        let source_root_id = self.file_source_root_input(file_id).source_root_id(self);
        let source_root = self.source_root_input(source_root_id);
        let relative_path = kind.relative_path();
        let file_name = relative_path.file_name().and_then(|n| n.to_str())?;
        let metadata_root = self.try_source_root_input(base_db::METADATA_SOURCE_ROOT);
        let mut bodies = hir::CommonModuleBodies::default();
        for root in roots {
            let format = metadata_root
                .and_then(|meta_root| {
                    bsl_metadata::source_layout::header_candidates_with_format(&root)
                        .into_iter()
                        .find_map(|(fmt, cand, modes)| {
                            base_db::resolve_vfs_path_ci_query(
                                self,
                                meta_root,
                                cand.to_string_lossy().into_owned(),
                                modes,
                            )
                            .map(|_| fmt)
                        })
                })
                .unwrap_or_else(|| {
                    bsl_metadata::source_layout::detect_root_format_in(
                        &root,
                        &bsl_conventions::RealFs,
                    )
                });
            let (candidate_path, modes) =
                bsl_metadata::source_layout::application_module_candidate(&root, format, file_name);
            let candidate = candidate_path.to_string_lossy().into_owned();
            if let Some(found) =
                base_db::resolve_vfs_path_ci_query(self, source_root, candidate, modes)
            {
                bodies.push(found, self.file_is_unread(found));
            }
        }
        Some(bodies)
    }

    pub(super) fn features(&self) -> FeaturesInput {
        FeaturesInput::try_get(self).expect("FeaturesInput is created in RootDatabaseImpl::new")
    }

    pub fn type_narrowing_enabled(&self) -> bool {
        self.features().type_narrowing(self)
    }

    pub fn set_type_narrowing_enabled(&mut self, enabled: bool) {
        use salsa::Setter;
        let input = self.features();
        input.set_type_narrowing(self).to(enabled);
    }

    pub fn map_key_types_enabled(&self) -> bool {
        self.features().map_key_types(self)
    }

    pub fn set_map_key_types_enabled(&mut self, enabled: bool) {
        use salsa::Setter;
        let input = self.features();
        input.set_map_key_types(self).to(enabled);
    }

    pub fn env_options(&self) -> hir::execution_env::EnvOptions {
        self.features().env_options(self)
    }

    pub fn set_env_options(&mut self, options: hir::execution_env::EnvOptions) {
        use salsa::Setter;
        let input = self.features();
        input.set_env_options(self).to(options);
    }

    pub fn target_platform_version(&self) -> Option<Arc<str>> {
        self.features().target_platform_version(self)
    }

    pub fn set_target_platform_version(&mut self, version: Option<Arc<str>>) {
        use salsa::Setter;
        let input = self.features();
        input.set_target_platform_version(self).to(version);
    }

    pub fn min_platform_version(&self) -> Option<Arc<str>> {
        self.features().min_platform_version(self)
    }

    pub fn set_min_platform_version(&mut self, version: Option<Arc<str>>) {
        use salsa::Setter;
        let input = self.features();
        input.set_min_platform_version(self).to(version);
    }

    pub fn compatibility_mode(&self) -> Option<Arc<str>> {
        self.features().compatibility_mode(self)
    }

    pub fn set_compatibility_mode(&mut self, mode: Option<Arc<str>>) {
        use salsa::Setter;
        let input = self.features();
        input.set_compatibility_mode(self).to(mode);
    }

    pub fn vendor_support(&self) -> Option<Arc<bsl_metadata::VendorSupport>> {
        self.features().vendor_support(self)
    }

    pub fn set_vendor_support(&mut self, support: Option<Arc<bsl_metadata::VendorSupport>>) {
        use salsa::Setter;
        let input = self.features();
        input.set_vendor_support(self).to(support);
    }

    /// The vendor support map when `file_id` lies in the MAIN configuration. Only
    /// the main configuration is ever on support: an extension or an external
    /// object is the developer's own whatever uuids it carries.
    pub fn vendor_support_for_file(
        &self,
        file_id: FileId,
    ) -> Option<Arc<bsl_metadata::VendorSupport>> {
        let support = self.vendor_support()?;
        let (_, label) = self.config_root_rank_and_label(file_id)?;
        label.is_none().then_some(support)
    }

    pub(crate) fn get_file_path(&self, file_id: FileId) -> Option<PathBuf> {
        // Graph batch databases publish the full BSL FileSet but register a
        // file→root input only for the batch whose text they load.
        let source_root_id = match self.files.try_file_source_root(file_id) {
            Some(input) => input.source_root_id(self),
            None => {
                // The miss is not a salsa read. Record the epoch so a later
                // registration, a new input, invalidates whoever memoised this path.
                self.note_unregistered_file_root();
                BSL_SOURCE_ROOT
            }
        };
        let Some(source_root_input) = self.try_source_root_input(source_root_id) else {
            self.note_unregistered_file_root();
            return None;
        };
        let source_root = source_root_input.root(self);
        let file_set = source_root.file_set();
        let vfs_path = file_set.path_for_file(&file_id)?;
        Some(PathBuf::from(vfs_path.as_path()))
    }

    pub(super) fn note_unregistered_file_root(&self) {
        self.file_root_lookup_miss.store(true, Ordering::Release);
        let _epoch = self.file_root_lookup_epoch();
    }

    pub(super) fn file_root_lookup_epoch(&self) -> u64 {
        FileRootLookupEpoch::try_get(self)
            .expect("FileRootLookupEpoch is created in RootDatabaseImpl::new")
            .epoch(self)
    }

    pub(super) fn bump_file_root_lookup_epoch_if_observed(&mut self) {
        if !self.file_root_lookup_miss.load(Ordering::Acquire) {
            return;
        }
        use salsa::Setter;
        let input = FileRootLookupEpoch::try_get(self)
            .expect("FileRootLookupEpoch is created in RootDatabaseImpl::new");
        let current = input.epoch(self);
        input.set_epoch(self).to(current.wrapping_add(1));
    }

    /// The whole-config load key for `file_path`: the root attributed from disk,
    /// carried at the revision of the declared root the file sits under.
    ///
    /// Shared by the lazy read and the pre-pool warm-up on purpose. The two parts
    /// come from different places — the path from the filesystem walk, the
    /// revision from the declared-root prefix — so a warm-up building the key its
    /// own way would memoise under a key the readers never ask for, and warm
    /// nothing.
    pub(crate) fn configuration_input_for_path<'db>(
        &'db self,
        file_path: &Path,
    ) -> Option<metadata::ConfigurationPathInput<'db>> {
        // Two answers. The registered root is the identity every key is built on,
        // so it wins whenever both name the same directory — in either spelling:
        // the walk finds the canonical one through a symlinked root, and taking
        // that spelling would intern a second key for one configuration. The walk
        // wins only when it stops strictly INSIDE the registered root: a nested
        // configuration nothing declared still owns its files by its own markers.
        // An external object's root carries no marker, so the walk passes it by
        // and the registered root is the only answer.
        self.configuration_input_with_walk(file_path, self.find_configuration_root(file_path))
    }

    /// [`Self::configuration_input_for_path`] given the answer of the marker walk
    /// ([`Self::find_configuration_root`]) for `file_path`.
    pub(super) fn configuration_input_with_walk<'db>(
        &'db self,
        file_path: &Path,
        walked: Option<PathBuf>,
    ) -> Option<metadata::ConfigurationPathInput<'db>> {
        let snapshot = self.workspace_configs_snapshot();
        let registered = snapshot
            .owner_of_path(file_path)
            .map(|idx| (snapshot.paths[idx].1.clone(), snapshot.canonical_paths[idx].clone()));
        let config_root = match (registered, walked) {
            (Some((configured, canonical)), Some(walked)) => {
                let strictly_inside = |root: &Path| walked.starts_with(root) && walked != root;
                if strictly_inside(&configured) || strictly_inside(&canonical) {
                    walked
                } else {
                    configured
                }
            }
            (Some((configured, _)), None) => configured,
            (None, walked) => walked?,
        };
        Some(metadata::intern_configuration_path(
            self,
            &config_root.to_string_lossy(),
            self.config_root_revision_for_path(file_path),
        ))
    }

    pub(crate) fn find_configuration_root(&self, file_path: &Path) -> Option<PathBuf> {
        vfs_helpers::find_configuration_root_cached(&self.dir_config_root_cache, file_path)
    }
}
