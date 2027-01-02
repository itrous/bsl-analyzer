use super::*;

#[salsa::db]
impl hir::HirDatabase for RootDatabaseImpl {
    fn infer(&self, file_id: FileId) -> Arc<hir::InferenceResult> {
        let file_id_input = FileIdInput::new(self, file_id);
        hir::infer_query(self, file_id_input)
    }

    fn type_of_expr(
        &self,
        file_id: FileId,
        owner: hir::DefWithBodyId,
        expr: hir::ExprId,
    ) -> hir::TypeId {
        hir::type_of_expr_query(self, file_id, owner, expr)
    }

    fn narrow(
        &self,
        file_id: FileId,
        owner: hir::DefWithBodyId,
    ) -> Option<Arc<hir::NarrowSolution>> {
        hir::narrow_query(self, file_id, owner)
    }

    fn method_arg_diagnostics(
        &self,
        method: hir::MethodIdInput<'_>,
    ) -> Arc<Vec<hir::InferenceDiagnostic>> {
        hir::method_arg_diagnostics_query(self, method)
    }

    fn module_code_arg_diagnostics(&self, file_id: FileId) -> Arc<Vec<hir::InferenceDiagnostic>> {
        let file_id_input = FileIdInput::new(self, file_id);
        hir::module_code_arg_diagnostics_query(self, file_id_input)
    }

    fn arg_diagnostics(
        &self,
        file_id: FileId,
    ) -> Arc<Vec<(hir::DefWithBodyId, hir::InferenceDiagnostic)>> {
        Arc::new(hir::file_arg_diagnostics(self, file_id))
    }

    fn type_narrowing_enabled(&self) -> bool {
        RootDatabaseImpl::type_narrowing_enabled(self)
    }

    fn map_key_types_enabled(&self) -> bool {
        RootDatabaseImpl::map_key_types_enabled(self)
    }

    fn env_options(&self) -> hir::execution_env::EnvOptions {
        RootDatabaseImpl::env_options(self)
    }

    fn target_platform_version(&self) -> Option<Arc<str>> {
        RootDatabaseImpl::target_platform_version(self)
    }

    fn min_platform_version(&self) -> Option<Arc<str>> {
        RootDatabaseImpl::min_platform_version(self)
    }

    fn compatibility_mode(&self) -> Option<Arc<str>> {
        RootDatabaseImpl::compatibility_mode(self)
    }

    fn workspace_load_complete(&self) -> bool {
        RootDatabaseImpl::workspace_load_complete(self)
    }

    fn proc_signature(
        &self,
        method_input: hir::MethodIdInput<'_>,
    ) -> Arc<hir::proc_signature::ProcSignature> {
        hir::proc_signature::proc_signature_query(self, method_input).clone()
    }

    fn infer_method(&self, method: hir::MethodIdInput<'_>) -> Arc<hir::BodyInferenceResult> {
        self.infer_method_ref(method).clone()
    }

    fn infer_method_ref<'db>(
        &'db self,
        method: hir::MethodIdInput<'db>,
    ) -> &'db Arc<hir::BodyInferenceResult> {
        hir::infer_method_query(self, method)
    }

    fn infer_module_code(&self, file_id: FileId) -> Arc<hir::ModuleCodeInferenceResult> {
        self.infer_module_code_ref(file_id).clone()
    }

    fn infer_module_code_ref(&self, file_id: FileId) -> &Arc<hir::ModuleCodeInferenceResult> {
        let file_id_input = FileIdInput::new(self, file_id);
        hir::infer_module_code_query(self, file_id_input)
    }

    fn module_code_reaching_definitions(
        &self,
        file_id: FileId,
    ) -> Option<Arc<hir::dataflow::reaching_defs::ReachingDefsResult>> {
        let file_id_input = FileIdInput::new(self, file_id);
        queries::module_code_reaching_definitions_query(self, file_id_input)
    }

    fn method_reaching_definitions(
        &self,
        method: hir::MethodIdInput<'_>,
    ) -> Option<Arc<hir::dataflow::reaching_defs::ReachingDefsResult>> {
        queries::reaching_definitions_query(self, method)
    }

    fn method_cfg(&self, method: hir::MethodIdInput<'_>) -> Arc<hir::cfg::ControlFlowGraph> {
        method_cfg_query(self, method)
    }

    fn module_code_cfg(&self, file_id: FileId) -> Arc<hir::cfg::ControlFlowGraph> {
        queries::module_level_cfg_query(self, FileIdInput::new(self, file_id))
    }

    fn method_body_events(&self, method: hir::MethodIdInput<'_>) -> Arc<hir::BodyEvents> {
        queries::method_body_events_query(self, method)
    }

    fn module_code_body_events(&self, file_id: FileId) -> Option<Arc<hir::BodyEvents>> {
        queries::module_code_body_events_query(self, FileIdInput::new(self, file_id))
    }
}

#[salsa::db]
impl RootDatabase for RootDatabaseImpl {
    fn get_configuration(&self, file_id: FileId) -> Option<Arc<bsl_metadata::Configuration>> {
        let file_path = vfs_helpers::get_file_path(self, file_id)?;
        let path_input = self.configuration_input_for_path(&file_path)?;
        Some(self.load_configuration(path_input))
    }

    fn source_module_metadata(&self, file_id: FileId) -> Option<hir::ModuleMetadata> {
        if !self.workspace_load_complete() || !self.has_metadata_listings() {
            return None;
        }
        let path = vfs_helpers::get_file_path(self, file_id)?;
        let input = self.configuration_input_for_path(&path)?;
        let listing = self.metadata_listing(input.path(self))?;
        if let Some(info) = metadata::parse_module_path(&path.to_string_lossy()) {
            if let Some(name) = info.name {
                let alias_kind = if info.module_type == bsl_metadata::ModuleType::CommonModule
                    && self.common_module_for_file_id(file_id).is_none()
                {
                    Some(bsl_metadata::MdoType::CommonModule)
                } else {
                    info.mdo_type.filter(|kind| {
                        kind.is_register()
                            && matches!(
                                info.module_type,
                                bsl_metadata::ModuleType::ManagerModule
                                    | bsl_metadata::ModuleType::ObjectModule
                                    | bsl_metadata::ModuleType::RecordSetModule
                                    | bsl_metadata::ModuleType::ValueManagerModule
                            )
                            && !metadata::resolve_register(self, listing, *kind, name.clone())
                                .is_some_and(|object| {
                                    stdx::case::eq_ignore_case(object.name(), &name)
                                })
                    })
                };
                if alias_kind.is_some_and(|kind| {
                    metadata::has_declared_name_alias(self, listing, kind, &name)
                }) {
                    // A legacy directory load is needed only for a proven descriptor
                    // alias; it also preserves body URI and Module.bin protection.
                    return None;
                }
            }
        }
        Some(metadata::source_module_metadata(self, file_id, &path, listing))
    }

    fn privileged_common_module_names_from_inputs(&self, file_id: FileId) -> Option<Vec<String>> {
        if !self.workspace_load_complete() {
            return Some(Vec::new());
        }
        if !self.has_metadata_listings() {
            return None;
        }
        let (main, chain, bootstrapped) = self.metadata_listings_for_file(file_id)?;
        if !bootstrapped {
            return None;
        }
        Some(
            main.into_iter()
                .chain(chain.into_iter().flatten())
                .flat_map(|listing| {
                    metadata::privileged_common_module_names(self, listing).iter().cloned()
                })
                .collect(),
        )
    }

    fn metadata_object_roots_from_inputs(
        &self,
        file_id: FileId,
        kind: bsl_metadata::MdoType,
        name: &str,
    ) -> Option<Vec<PathBuf>> {
        if !self.workspace_load_complete() {
            return Some(Vec::new());
        }
        if !self.has_metadata_listings() {
            return None;
        }
        let (_, _, bootstrapped) = self.metadata_listings_for_file(file_id)?;
        if !bootstrapped {
            return None;
        }
        let roots = self.visible_roots_for_file(file_id)?;
        Some(
            roots
                .main
                .into_iter()
                .chain(roots.chain.into_iter().map(|(_, root)| root))
                .filter(|root| {
                    let Some(listing) = self.metadata_listing(&root.to_string_lossy()) else {
                        return false;
                    };
                    let declared = if kind.is_register() {
                        metadata::resolve_register(self, listing, kind, name.to_owned())
                            .is_some_and(|object| stdx::case::eq_ignore_case(object.name(), name))
                    } else {
                        metadata::resolve_metadata_object(self, listing, kind, name.to_owned())
                            .is_some_and(|object| stdx::case::eq_ignore_case(&object.name, name))
                    };
                    if declared {
                        return true;
                    }
                    // Only a real manager body can make the old path lookup succeed.
                    // Ordinary absent names must not scan unrelated XML headers.
                    let source_id = self.file_source_root_input(file_id).source_root_id(self);
                    let source = self.source_root_input(source_id).root(self);
                    let has_body = hir::ManagerType::from_mdo_type(kind).is_some_and(|manager| {
                        self.module_index(source_id)
                            .manager_candidates(manager, &hir::Name::new(name))
                            .iter()
                            .any(|candidate| {
                                source
                                    .file_set()
                                    .path_for_file(candidate)
                                    .and_then(|path| {
                                        self.configuration_input_for_path(path.as_path())
                                    })
                                    .and_then(|input| self.metadata_listing(input.path(self)))
                                    == Some(listing)
                            })
                    });
                    has_body
                        && metadata::has_declared_name_alias(self, listing, kind, name)
                        && self.configuration_for_root(root).has_metadata_object(kind, name)
                })
                .collect(),
        )
    }

    fn source_metadata_object(
        &self,
        file_id: FileId,
        kind: bsl_metadata::MdoType,
        name: &str,
    ) -> Option<Arc<bsl_metadata::MetadataObject>> {
        let path = vfs_helpers::get_file_path(self, file_id)?;
        let input = self.configuration_input_for_path(&path)?;
        if self.workspace_load_complete() {
            if let Some(listing) = self.metadata_listing(input.path(self)) {
                let object =
                    metadata::resolve_metadata_object(self, listing, kind, name.to_owned())
                        .filter(|object| stdx::case::eq_ignore_case(&object.name, name));
                if object.is_some() || !metadata::has_declared_name_alias(self, listing, kind, name)
                {
                    return object;
                }
            }
        }
        self.load_configuration(input).find_metadata_object(kind, name).cloned().map(Arc::new)
    }

    fn get_all_configurations(
        &self,
        file_id: FileId,
    ) -> Vec<(Option<String>, Arc<bsl_metadata::Configuration>)> {
        let load = |path: &std::path::Path| {
            let path_input = metadata::intern_configuration_path(
                self,
                &path.to_string_lossy(),
                self.config_root_revision_for_path(path),
            );
            self.load_configuration(path_input)
        };

        let Some(roots) = self.visible_roots_for_file(file_id) else {
            return self.get_configuration(file_id).into_iter().map(|c| (None, c)).collect();
        };

        roots
            .main
            .iter()
            .map(|p| (None, load(p)))
            .chain(roots.chain.iter().map(|(name, p)| (Some(name.clone()), load(p))))
            .collect()
    }

    fn all_configurations_inventory(
        &self,
    ) -> Vec<(Option<String>, Arc<bsl_metadata::Configuration>)> {
        let snapshot = self.workspace_configs_snapshot();
        snapshot
            .inventory_order()
            .map(|idx| snapshot.paths[idx].clone())
            .map(|(name, path)| {
                let path_input = metadata::intern_configuration_path(
                    self,
                    &path.to_string_lossy(),
                    self.config_root_revision_for_path(&path),
                );
                let config = self.load_configuration(path_input);
                (name, config)
            })
            .collect()
    }

    fn all_config_paths(&self) -> Vec<(Option<String>, std::path::PathBuf)> {
        RootDatabaseImpl::all_config_paths(self)
    }

    fn designer_config_paths(&self) -> Vec<(Option<String>, std::path::PathBuf)> {
        RootDatabaseImpl::designer_config_paths(self)
    }

    fn external_root_of_path(
        &self,
        path: &std::path::Path,
    ) -> Option<(std::path::PathBuf, std::path::PathBuf, bsl_metadata::ExternalObjectKind)> {
        RootDatabaseImpl::workspace_configs_snapshot(self).external_root_of_path(path)
    }

    fn config_root_rank_and_label(&self, file_id: FileId) -> Option<(usize, Option<String>)> {
        RootDatabaseImpl::config_root_rank_and_label(self, file_id)
    }

    fn vendor_support_for_file(&self, file_id: FileId) -> Option<Arc<bsl_metadata::VendorSupport>> {
        RootDatabaseImpl::vendor_support_for_file(self, file_id)
    }

    fn visible_config_root_ranks(&self, file_id: FileId) -> Option<Vec<usize>> {
        RootDatabaseImpl::visible_config_root_ranks(self, file_id)
    }

    fn common_module_for_file_id(
        &self,
        module_file_id: FileId,
    ) -> Option<Arc<bsl_metadata::CommonModule>> {
        RootDatabaseImpl::common_module_for_file_id(self, module_file_id)
    }

    fn main_event_subscription_names_for_file(&self, file_id: FileId) -> Vec<String> {
        RootDatabaseImpl::main_event_subscription_names_for_file(self, file_id)
    }

    fn http_service_for_file_id(
        &self,
        module_file_id: FileId,
    ) -> Option<Arc<bsl_metadata::HTTPService>> {
        RootDatabaseImpl::http_service_for_file_id(self, module_file_id)
    }

    fn web_service_for_file_id(
        &self,
        module_file_id: FileId,
    ) -> Option<Arc<bsl_metadata::WebService>> {
        RootDatabaseImpl::web_service_for_file_id(self, module_file_id)
    }

    fn integration_service_for_file_id(
        &self,
        module_file_id: FileId,
    ) -> Option<Arc<bsl_metadata::IntegrationService>> {
        RootDatabaseImpl::integration_service_for_file_id(self, module_file_id)
    }

    fn resolve_common_module_files(&self, file_id: FileId, name: &str) -> hir::CommonModuleBodies {
        RootDatabaseImpl::resolve_common_module_files_for_file(self, file_id, name)
    }

    fn resolve_application_module_files_uncached(
        &self,
        file_id: FileId,
        kind: hir::ApplicationModuleKind,
    ) -> Option<hir::CommonModuleBodies> {
        self.resolve_application_module_files_uncached_impl(file_id, kind)
    }

    fn all_sdbl_in_file(
        &self,
        file_id: FileId,
    ) -> Arc<Vec<(hir::SdblExprId, syntax::SdblQueryInfo)>> {
        let file_id_input = base_db::FileIdInput::new(self, file_id);
        all_sdbl_in_file_query(self, file_id_input)
    }

    fn sdbl_hir_in_file(&self, file_id: FileId) -> SdblHirEntries {
        let file_id_input = base_db::FileIdInput::new(self, file_id);
        sdbl_hir_for_file_query(self, file_id_input)
    }

    fn reaching_definitions(
        &self,
        method_id: hir::MethodId,
    ) -> Option<Arc<hir::dataflow::reaching_defs::ReachingDefsResult>> {
        let method_id_input = hir::MethodIdInput::new(self, method_id);
        reaching_definitions_query(self, method_id_input)
    }

    fn method_path_terminates(
        &self,
        method_id: hir::MethodId,
    ) -> Option<Arc<hir::dataflow::path_terminates::PathTerminatesResult>> {
        let method_id_input = hir::MethodIdInput::new(self, method_id);
        queries::method_path_terminates_query(self, method_id_input)
    }

    fn method_security_state(
        &self,
        method_id: hir::MethodId,
    ) -> Option<Arc<hir::dataflow::DataflowResult<hir::dataflow::security_state::SecurityModeState>>>
    {
        let method_id_input = hir::MethodIdInput::new(self, method_id);
        crate::effects::method_security_state_query(self, method_id_input)
    }

    fn module_code_security_state(
        &self,
        file_id: FileId,
    ) -> Option<Arc<hir::dataflow::DataflowResult<hir::dataflow::security_state::SecurityModeState>>>
    {
        let file_id_input = base_db::FileIdInput::new(self, file_id);
        crate::effects::module_code_security_state_query(self, file_id_input)
    }

    fn module_level_cfg(&self, module_id: hir::ModuleId) -> Arc<hir::cfg::ControlFlowGraph> {
        hir::HirDatabase::module_code_cfg(self, module_id.file_id)
    }

    fn line_index(&self, file_id_input: base_db::FileIdInput) -> Arc<line_index::LineIndex> {
        line_index_query(self, file_id_input)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn visible_roots_for_file(&self, file_id: FileId) -> Option<VisibleRoots> {
        RootDatabaseImpl::visible_roots_for_file(self, file_id)
    }

    fn borrowed_objects_for_file(&self, file_id: FileId) -> Option<Arc<crate::BorrowedObjects>> {
        RootDatabaseImpl::borrowed_objects_for_file(self, file_id)
    }

    fn indexed_metadata_reference_file_id(
        &self,
        config_root: &str,
        kind: bsl_types::kind::MetadataReferenceKind,
        name: &str,
    ) -> Option<FileId> {
        crate::vfs_helpers::indexed_metadata_reference_file_id(self, config_root, kind, name)
    }

    fn metadata_snapshot_only(&self) -> bool {
        self.try_source_root_input(base_db::METADATA_SOURCE_ROOT).is_some()
            && (self.disk_file_opener().is_some()
                || self.frozen_file_content_snapshot().is_some()
                || self.prepared_metadata_inputs)
    }

    fn is_frozen_snapshot(&self) -> bool {
        self.disk_file_opener().is_some()
            || self.graph_config_cache.is_some()
            || self.frozen_file_content_snapshot().is_some_and(|snap| snap.has_frozen_entries())
    }

    fn config_root_revision_for_path(&self, path: &Path) -> u32 {
        RootDatabaseImpl::config_root_revision_for_path(self, path)
    }
}

#[salsa::db]
impl metadata::MetadataDb for RootDatabaseImpl {
    /// Override the default loader to consult the build-scoped cache when one is
    /// attached, so the whole-config metadata load runs once per config root per
    /// build instead of once per fresh batch database. This is the single chokepoint
    /// every config read funnels through (the resolver's `find_*`, `module_metadata`,
    /// `configurations`/`merged_visible_configuration`), so caching here covers them
    /// all. With no cache attached (the LSP database) it is the plain salsa query.
    fn load_configuration<'db>(
        &'db self,
        path_input: metadata::ConfigurationPathInput<'db>,
    ) -> Arc<bsl_metadata::Configuration> {
        // Boot gate: while the initial workspace load streams in, the full-config
        // XML parse must not run — it is minutes of non-cancellable work inside a
        // single query, against metadata the VFS has not finished delivering. An
        // empty configuration resolves nothing, which is the correct boot-window
        // answer; the input read records a dependency on the calling query, so
        // the finalize flip recomputes everything resolved against this stub.
        if !self.workspace_load_complete() {
            tracing::debug!("workspace load incomplete; whole-config load gated to empty");
            return Arc::new(bsl_metadata::Configuration::new("Configuration"));
        }

        if self.prepared_metadata_inputs {
            let root = path_input.path(self);
            let key = PathBuf::from(root);
            if let Some(config) = self.graph_config_cache.as_ref().and_then(|cache| cache.get(&key))
            {
                return Arc::clone(&config);
            }
            if let Some(listing) = self.metadata_listing(root) {
                let config =
                    metadata::load_configuration_from_prepared_inputs(self, path_input, listing);
                if let Some(cache) = &self.graph_config_cache {
                    cache.insert(key, Arc::clone(&config));
                }
                return config;
            }
            tracing::warn!(%root, "prepared metadata listing missing; returning empty configuration");
            return Arc::new(bsl_metadata::Configuration::new("Configuration"));
        }

        let Some(cache) = &self.graph_config_cache else {
            let config = metadata::load_configuration(self, path_input);
            let root = PathBuf::from(path_input.path(self));
            return self.reconcile_common_module_protection(&root, path_input, config);
        };
        let key = PathBuf::from(path_input.path(self));
        if let Some(config) = cache.get(&key) {
            return Arc::clone(&config);
        }
        // Miss: load (the build warms each root sequentially before its parallel
        // region, so concurrent first-loads of the same root do not occur; a rare
        // duplicate load would only repeat pure work, never corrupt the result).
        // A miss under an exclusive-pool job means the warm-up failed to cover this
        // root and the internally-parallel loader is about to run on the build pool
        // — record which root slipped through before the loader's own check fires.
        if stdx::par_guard::no_nested_parallelism() {
            tracing::error!(
                path = %key.display(),
                "graph config cache miss inside a no-nested-parallelism job; \
                 the pre-pool warm-up did not cover this config root"
            );
        }
        let config = metadata::load_configuration(self, path_input);
        cache.insert(key, Arc::clone(&config));
        config
    }
}
