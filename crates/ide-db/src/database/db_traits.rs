use super::*;

#[salsa::db]
impl salsa::Database for RootDatabaseImpl {}

#[salsa::db]
impl SourceDatabase for RootDatabaseImpl {
    fn disk_file_opener(&self) -> Option<&Arc<dyn base_db::DiskFileOpener>> {
        self.disk_file_opener.as_ref()
    }

    fn file_text_input(&self, file_id: FileId) -> base_db::FileTextInput {
        self.files.file_text(file_id)
    }

    fn try_file_text_input(&self, file_id: FileId) -> Option<base_db::FileTextInput> {
        self.files.try_file_text(file_id)
    }

    fn file_revision_input(&self, file_id: FileId) -> base_db::FileRevisionInput {
        self.files.file_revision(file_id)
    }

    fn try_file_revision_input(&self, file_id: FileId) -> Option<base_db::FileRevisionInput> {
        self.files.try_file_revision(file_id)
    }

    fn frozen_file_content_snapshot(&self) -> Option<&base_db::FrozenFileContentSnapshot> {
        self.frozen_file_content.get().map(Arc::as_ref)
    }

    fn file_text(&self, file_id: FileId) -> std::sync::Arc<str> {
        self.file_text_ref(file_id).clone()
    }

    fn file_text_ref(&self, file_id: FileId) -> &std::sync::Arc<str> {
        let input = base_db::FileIdInput::new(self, file_id);
        base_db::file_text_query(self, input)
    }

    fn set_file_revision_from_disk(&mut self, file_id: FileId, revision: u64) {
        let files = self.files.clone();
        files.set_file_revision_from_disk(self, file_id, revision);
    }

    fn source_root_input(&self, source_root_id: SourceRootId) -> base_db::SourceRootInput {
        self.files.source_root(source_root_id)
    }

    fn try_source_root_input(
        &self,
        source_root_id: SourceRootId,
    ) -> Option<base_db::SourceRootInput> {
        self.files.try_source_root(source_root_id)
    }

    fn file_source_root_input(&self, file_id: FileId) -> base_db::FileSourceRootInput {
        self.files.file_source_root(file_id)
    }

    fn set_file_text(&mut self, file_id: FileId, text: &str) {
        let files = self.files.clone();
        files.set_file_text_smart(self, file_id, text);
    }

    fn set_file_unreadable(&mut self, file_id: FileId) {
        let files = self.files.clone();
        files.set_file_unreadable(self, file_id);
    }

    fn set_file_protected(&mut self, file_id: FileId) {
        let files = self.files.clone();
        files.set_file_protected(self, file_id);
    }

    fn file_is_unread(&self, file_id: FileId) -> bool {
        self.files.file_is_unread(self, file_id)
    }

    fn file_is_protected(&self, file_id: FileId) -> bool {
        self.files.file_is_protected(self, file_id)
    }

    fn parse_snapshot(&self, file_id: FileId) -> Option<base_db::ParseSnapshot> {
        self.files.parse_snapshot(file_id)
    }

    fn store_parse_snapshot(&self, file_id: FileId, snapshot: base_db::ParseSnapshot) {
        self.files.store_parse_snapshot(file_id, snapshot);
    }

    fn count_parse(&self, outcome: base_db::ParseOutcome) {
        self.files.count_parse(outcome);
    }

    fn parse_stats(&self) -> base_db::ParseStats {
        self.files.parse_stats()
    }

    fn note_disk_drift(&self) {
        self.files.note_disk_drift();
    }

    fn disk_drift_count(&self) -> u64 {
        self.files.disk_drift_count()
    }

    fn note_disk_missing(&self) {
        self.files.note_disk_missing();
    }

    fn disk_missing_counter(&self) -> Arc<std::sync::atomic::AtomicU64> {
        self.files.disk_missing_counter()
    }

    fn set_file_source_root(&mut self, file_id: FileId, source_root_id: SourceRootId) {
        let inserted = self.files.try_file_source_root(file_id).is_none();
        let files = self.files.clone();
        files.set_file_source_root(self, file_id, source_root_id);
        if inserted {
            self.bump_file_root_lookup_epoch_if_observed();
        }
    }

    fn set_source_root(&mut self, source_root_id: SourceRootId, source_root: SourceRoot) {
        self.clear_dir_root_caches();
        let inserted = self.files.try_source_root(source_root_id).is_none();
        let files = self.files.clone();
        files.set_source_root(self, source_root_id, source_root);
        if inserted {
            self.bump_file_root_lookup_epoch_if_observed();
        }
    }

    fn resolve_vfs_path(
        &self,
        source_root_id: SourceRootId,
        vfs_path: &vfs::VfsPath,
    ) -> Option<FileId> {
        let source_root_input = self.source_root_input(source_root_id);
        let vfs_path_str = vfs_path.as_path().to_string_lossy().to_string();
        base_db::resolve_vfs_path_query(self, source_root_input, vfs_path_str)
    }
}

#[salsa::db]
impl RootQueryDb for RootDatabaseImpl {
    fn parse(&self, file_id: FileId) -> syntax::Parse<syntax::SyntaxNode> {
        self.parse_ref(file_id).clone()
    }

    fn parse_ref(&self, file_id: FileId) -> &syntax::Parse<syntax::SyntaxNode> {
        let input = base_db::FileIdInput::new(self, file_id);
        base_db::parse_query(self, input)
    }

    fn method_regions(
        &self,
        file_id: FileId,
    ) -> Arc<std::collections::HashMap<syntax::TextRange, String>> {
        let input = base_db::FileIdInput::new(self, file_id);
        base_db::method_regions_query(self, input)
    }
}

#[salsa::db]
impl DefDatabase for RootDatabaseImpl {
    fn item_tree(&self, file_id: FileId) -> Arc<ItemTree> {
        self.item_tree_ref(file_id).clone()
    }

    fn item_tree_ref(&self, file_id: FileId) -> &Arc<ItemTree> {
        let file_id_input = base_db::FileIdInput::new(self, file_id);
        hir::item_tree_query(self, file_id_input)
    }

    fn region_tree(&self, file_id: FileId) -> Arc<RegionTree> {
        let file_id_input = base_db::FileIdInput::new(self, file_id);
        hir::region_tree_query(self, file_id_input).clone()
    }

    fn conditional_tree(&self, file_id: FileId) -> Arc<ConditionalTree> {
        self.conditional_tree_ref(file_id).clone()
    }

    fn conditional_tree_ref(&self, file_id: FileId) -> &Arc<ConditionalTree> {
        let file_id_input = base_db::FileIdInput::new(self, file_id);
        hir::conditional_tree_query(self, file_id_input)
    }

    fn module_data(&self, module_id: ModuleId) -> Arc<ModuleData> {
        let file_id_input = base_db::FileIdInput::new(self, module_id.file_id);
        hir::module_data_query(self, file_id_input).clone()
    }

    fn module_interface(&self, module_id: ModuleId) -> Arc<hir::ModuleInterface> {
        self.module_interface_ref(module_id).clone()
    }

    fn module_interface_ref(&self, module_id: ModuleId) -> &Arc<hir::ModuleInterface> {
        let file_id_input = base_db::FileIdInput::new(self, module_id.file_id);
        hir::module_interface_query(self, file_id_input)
    }

    fn interface_method(&self, method_id: hir::MethodId) -> Option<Arc<hir::MethodDecl>> {
        hir::interface_method_query(self, hir::MethodIdInput::new(self, method_id))
    }

    fn interface_method_named(
        &self,
        module_id: ModuleId,
        name: &hir::Name,
    ) -> Option<Arc<hir::MethodDecl>> {
        hir::interface_method_named(self, module_id, NormName::intern(name.as_str()))
    }

    fn interface_variable_named(
        &self,
        module_id: ModuleId,
        name: &hir::Name,
    ) -> Option<Arc<hir::VariableDecl>> {
        hir::interface_variable_named(self, module_id, NormName::intern(name.as_str()))
    }

    fn symbol_tree(&self, module_id: ModuleId) -> Arc<SymbolTree> {
        self.symbol_tree_ref(module_id).clone()
    }

    fn symbol_tree_ref(&self, module_id: ModuleId) -> &Arc<SymbolTree> {
        let file_id_input = base_db::FileIdInput::new(self, module_id.file_id);
        hir::symbol_tree_query(self, file_id_input)
    }

    fn module_bodies(&self, module_id: ModuleId) -> Arc<ModuleBodies> {
        self.module_bodies_ref(module_id).clone()
    }

    fn module_bodies_ref(&self, module_id: ModuleId) -> &Arc<ModuleBodies> {
        let file_id_input = base_db::FileIdInput::new(self, module_id.file_id);
        hir::module_bodies_query(self, file_id_input)
    }

    fn method_body(&self, method: hir::MethodIdInput<'_>) -> Arc<hir::Body> {
        self.method_body_ref(method).clone()
    }

    fn method_body_ref<'db>(&'db self, method: hir::MethodIdInput<'db>) -> &'db Arc<hir::Body> {
        hir::method_body_query(self, method)
    }

    fn method_lower(&self, method: hir::MethodIdInput<'_>) -> Option<Arc<hir::LowerResult>> {
        hir::method_lower_query(self, method).clone()
    }

    fn module_metadata(&self, module_id: ModuleId) -> Arc<hir::ModuleMetadata> {
        let file_id_input = base_db::FileIdInput::new(self, module_id.file_id);
        module_metadata_query(self, file_id_input)
    }

    fn module_call_summary(&self, module_id: ModuleId) -> Arc<hir::ModuleCallSummary> {
        let file_id_input = base_db::FileIdInput::new(self, module_id.file_id);
        hir::semantic_module_call_summary_query(self, file_id_input)
    }

    // Docs come off the method's own declaration, so a reader keyed by the
    // method depends on neither the position nor the rest of the file.
    fn method_docs(&self, method: hir::MethodId) -> Option<Arc<hir::MethodDocs>> {
        self.interface_method(method)?.docs.clone()
    }

    fn variable_docs(&self, variable: hir::VariableId) -> Option<Arc<hir::VariableDocs>> {
        let interface = self.module_interface_ref(variable.module);
        let variable_symbol = interface.find_variable_by_id(variable)?;
        variable_symbol.docs.clone()
    }

    fn module_members(&self, source_root_id: base_db::SourceRootId) -> Arc<hir::WorkspaceMembers> {
        let source_root_input = self.source_root_input(source_root_id);
        hir::module_members_query(self, source_root_input)
    }

    fn workspace_foreign_handler_bindings(
        &self,
        source_root_id: base_db::SourceRootId,
    ) -> Arc<hir::ForeignHandlerBindings> {
        let source_root_input = self.source_root_input(source_root_id);
        hir::workspace_foreign_handler_bindings_query(self, source_root_input)
    }

    fn workspace_index(&self, source_root_id: base_db::SourceRootId) -> Arc<hir::WorkspaceIndex> {
        let source_root_input = self.source_root_input(source_root_id);
        hir::workspace_index_query(self, source_root_input)
    }

    fn name_usage_index(
        &self,
        source_root_id: base_db::SourceRootId,
    ) -> Arc<hir::SourceRootNameUsage> {
        let source_root_input = self.source_root_input(source_root_id);
        hir::source_root_name_usage_query(self, source_root_input)
    }

    fn file_name_offsets(&self, file_id: FileId) -> Arc<hir::FileNameOffsets> {
        self.file_name_offsets_ref(file_id).clone()
    }

    fn file_name_offsets_ref(&self, file_id: FileId) -> &Arc<hir::FileNameOffsets> {
        let file_id_input = base_db::FileIdInput::new(self, file_id);
        hir::file_name_offsets_query(self, file_id_input)
    }

    fn file_external_refs(&self, module_id: ModuleId) -> Arc<Vec<hir::ExternalRef>> {
        let file_id_input = base_db::FileIdInput::new(self, module_id.file_id);
        hir::file_external_refs_query(self, file_id_input)
    }

    fn module_index(&self, source_root_id: base_db::SourceRootId) -> Arc<hir::ModuleIndex> {
        let source_root_input = self.source_root_input(source_root_id);
        hir::module_index_query(self, source_root_input)
    }

    fn file_dependencies(&self, module_id: ModuleId) -> Arc<Vec<FileId>> {
        let file_id_input = base_db::FileIdInput::new(self, module_id.file_id);
        hir::file_dependencies_query(self, file_id_input)
    }
}

#[salsa::db]
impl hir::ConfigsDatabase for RootDatabaseImpl {
    fn file_compilation_context(
        &self,
        file_id: FileId,
    ) -> Option<Arc<hir::FileCompilationContext>> {
        RootDatabaseImpl::file_compilation_context(self, file_id)
    }

    fn workspace_compatibility_mode(&self) -> Option<Arc<str>> {
        RootDatabaseImpl::compatibility_mode(self)
    }

    fn data_lock_control_mode(&self, file_id: FileId) -> Option<bsl_metadata::DataLockControlMode> {
        self.data_lock_control_mode_for_file(file_id)
    }

    fn screen_module_notify_projection(
        &self,
        module: ModuleId,
    ) -> Option<Option<hir::graph_index::NotifyProjection>> {
        Some(hir::screen_module_notify_projection(self, module.file_id))
    }

    fn configurations(&self, file_id: FileId) -> Vec<hir::VisibleConfig> {
        RootDatabase::get_all_configurations(self, file_id)
            .into_iter()
            .map(|(name, configuration)| hir::VisibleConfig { name, configuration })
            .collect()
    }

    fn global_common_module_candidates(&self, file_id: FileId) -> Vec<hir::Name> {
        use bsl_metadata::traits::MdObject;
        if !self.workspace_load_complete() {
            return Vec::new();
        }
        if self.has_metadata_listings() {
            if let Some((main, chain, true)) = self.metadata_listings_for_file(file_id) {
                return main
                    .into_iter()
                    .chain(chain.into_iter().flatten())
                    .flat_map(|listing| {
                        metadata::global_common_module_candidates(self, listing).iter().cloned()
                    })
                    .collect();
            }
        }
        self.configurations(file_id)
            .iter()
            .flat_map(|cfg| cfg.configuration.common_modules())
            .filter(|module| module.is_global())
            .map(|module| hir::Name::new(module.name()))
            .collect()
    }

    fn configurations_inventory(&self) -> Vec<hir::VisibleConfig> {
        RootDatabase::all_configurations_inventory(self)
            .into_iter()
            .map(|(name, configuration)| hir::VisibleConfig { name, configuration })
            .collect()
    }

    fn warm_config_roots(&self, modules: &[ModuleId]) {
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
        for module in modules {
            let Some(path) = vfs_helpers::get_file_path(self, module.file_id) else {
                continue;
            };
            let root = find_configuration_root_in_pass(&path, &mut walked);
            let Some(path_input) = self.configuration_input_with_walk(&path, root) else {
                continue;
            };
            if warmed.insert(path_input) {
                let _ = metadata::MetadataDb::load_configuration(self, path_input);
                // The per-file memos a batch also parks on (the extension merge
                // above all) hang off `module_metadata`, so one representative
                // still pays for them here rather than inside the pool.
                let _ = hir::DefDatabase::module_metadata(self, *module);
                // Inference resolves global names over every root the module sees, not
                // only its own; a root reached only that way would otherwise load first
                // inside a pool job, where the loader's `rayon::scope` lets the waiting
                // worker steal a sibling job that carries another database clone.
                let _ = RootDatabase::get_all_configurations(self, module.file_id);
            }
        }
    }

    fn resolve_metadata_object(
        &self,
        file_id: FileId,
        mdo_type: bsl_metadata::MdoType,
        name: &str,
    ) -> Option<Arc<bsl_metadata::MetadataObject>> {
        RootDatabaseImpl::resolve_metadata_object_for_file(self, file_id, mdo_type, name)
    }

    fn resolve_register(
        &self,
        file_id: FileId,
        mdo_type: bsl_metadata::MdoType,
        name: &str,
    ) -> Option<Arc<bsl_metadata::Register>> {
        RootDatabaseImpl::resolve_register_for_file(self, file_id, mdo_type, name)
    }

    fn resolve_register_by_name(
        &self,
        file_id: FileId,
        name: &str,
    ) -> Option<Arc<bsl_metadata::Register>> {
        RootDatabaseImpl::resolve_register_by_name_for_file(self, file_id, name)
    }

    fn effective_module_variables(
        &self,
        file_id: FileId,
        module_type: bsl_metadata::ModuleType,
        mdo_type: bsl_metadata::MdoType,
        object_name: &str,
    ) -> Vec<hir::Name> {
        let role = match module_type {
            bsl_metadata::ModuleType::ObjectModule => crate::EffectiveModuleRole::Object,
            bsl_metadata::ModuleType::ManagerModule => crate::EffectiveModuleRole::Manager,
            bsl_metadata::ModuleType::RecordSetModule => crate::EffectiveModuleRole::RecordSet,
            _ => return Vec::new(),
        };
        let source_root_id = self.file_source_root_input(file_id).source_root_id(self);
        crate::effective_module_exports_query(
            self,
            source_root_id,
            Some(file_id),
            role,
            Some((mdo_type, object_name.to_string())),
            None,
        )
        .variables
        .iter()
        .map(|item| item.variable.name.clone())
        .collect()
    }

    fn resolve_defined_type(
        &self,
        file_id: FileId,
        name: &str,
    ) -> Option<bsl_metadata::AttributeType> {
        RootDatabaseImpl::resolve_defined_type_for_file(self, file_id, name)
    }

    fn resolve_common_module(
        &self,
        file_id: FileId,
        name: &str,
    ) -> Option<Arc<bsl_metadata::CommonModule>> {
        RootDatabaseImpl::resolve_common_module_for_file(self, file_id, name)
    }

    fn document_journal_exists(&self, file_id: FileId, name: &str) -> Option<bool> {
        RootDatabaseImpl::document_journal_exists_for_file(self, file_id, name)
    }

    fn resolve_mdo_module_file_candidates(
        &self,
        file_id: FileId,
        role: hir::MdoModuleRole,
        mdo_type: bsl_metadata::MdoType,
        name: &str,
    ) -> Option<hir::CommonModuleBodies> {
        self.resolve_mdo_module_files_for_file(file_id, role, mdo_type, name)
    }

    fn resolve_common_module_file_candidates(
        &self,
        file_id: FileId,
        name: &str,
    ) -> Option<hir::CommonModuleBodies> {
        // The helper orders extension-first for merged-surface validation;
        // qualified resolution wants the base declaration to win, so reverse.
        let mut bodies = self.resolve_common_module_files_for_file(file_id, name);
        bodies.reverse_priority();
        Some(bodies)
    }

    fn resolve_application_module_file_candidates(
        &self,
        file_id: FileId,
        kind: hir::ApplicationModuleKind,
    ) -> Option<hir::CommonModuleBodies> {
        self.resolve_application_module_files_for_file(file_id, kind)
    }

    fn resolve_event_subscription(
        &self,
        file_id: FileId,
        name: &str,
    ) -> Option<Arc<bsl_metadata::EventSubscription>> {
        RootDatabaseImpl::resolve_event_subscription_for_file(self, file_id, name)
    }

    fn resolve_role(&self, file_id: FileId, name: &str) -> Option<Arc<bsl_metadata::Role>> {
        RootDatabaseImpl::resolve_role_for_file(self, file_id, name)
    }

    fn role_names(&self, file_id: FileId) -> Vec<String> {
        RootDatabaseImpl::role_names_for_file(self, file_id)
    }

    fn enumerate_roles(&self, file_id: FileId) -> Vec<Arc<bsl_metadata::Role>> {
        RootDatabaseImpl::enumerate_roles_for_file(self, file_id)
    }

    fn event_subscription_names(&self, file_id: FileId) -> Vec<String> {
        RootDatabaseImpl::event_subscription_names_for_file(self, file_id)
    }

    fn enumerate_event_subscriptions(
        &self,
        file_id: FileId,
    ) -> Vec<Arc<bsl_metadata::EventSubscription>> {
        RootDatabaseImpl::enumerate_event_subscriptions_for_file(self, file_id)
    }

    fn enumerate_event_subscriptions_with_root(
        &self,
        file_id: FileId,
    ) -> Vec<(Option<usize>, Arc<bsl_metadata::EventSubscription>)> {
        RootDatabaseImpl::enumerate_event_subscriptions_with_root_for_file(self, file_id)
    }

    fn resolve_scheduled_job(
        &self,
        file_id: FileId,
        name: &str,
    ) -> Option<Arc<bsl_metadata::ScheduledJob>> {
        RootDatabaseImpl::resolve_scheduled_job_for_file(self, file_id, name)
    }

    fn scheduled_job_names(&self, file_id: FileId) -> Vec<String> {
        RootDatabaseImpl::scheduled_job_names_for_file(self, file_id)
    }

    fn enumerate_scheduled_jobs(&self, file_id: FileId) -> Vec<Arc<bsl_metadata::ScheduledJob>> {
        RootDatabaseImpl::enumerate_scheduled_jobs_for_file(self, file_id)
    }

    fn enumerate_scheduled_jobs_with_root(
        &self,
        file_id: FileId,
    ) -> Vec<(Option<usize>, Arc<bsl_metadata::ScheduledJob>)> {
        RootDatabaseImpl::enumerate_scheduled_jobs_with_root_for_file(self, file_id)
    }

    fn resolve_common_module_file_candidates_for_root(
        &self,
        representative: FileId,
        root_index: Option<usize>,
        name: &str,
    ) -> Option<hir::CommonModuleBodies> {
        Some(RootDatabaseImpl::resolve_common_module_files_for_root(
            self,
            representative,
            root_index,
            name,
        ))
    }

    fn resolve_http_service(
        &self,
        file_id: FileId,
        name: &str,
    ) -> Option<Arc<bsl_metadata::HTTPService>> {
        RootDatabaseImpl::resolve_http_service_for_file(self, file_id, name)
    }

    fn http_service_names(&self, file_id: FileId) -> Vec<String> {
        RootDatabaseImpl::http_service_names_for_file(self, file_id)
    }

    fn resolve_web_service(
        &self,
        file_id: FileId,
        name: &str,
    ) -> Option<Arc<bsl_metadata::WebService>> {
        RootDatabaseImpl::resolve_web_service_for_file(self, file_id, name)
    }

    fn web_service_names(&self, file_id: FileId) -> Vec<String> {
        RootDatabaseImpl::web_service_names_for_file(self, file_id)
    }

    fn resolve_subsystem(
        &self,
        file_id: FileId,
        name: &str,
    ) -> Option<Arc<bsl_metadata::Subsystem>> {
        RootDatabaseImpl::resolve_subsystem_for_file(self, file_id, name)
    }

    fn subsystem_names(&self, file_id: FileId) -> Vec<String> {
        RootDatabaseImpl::subsystem_names_for_file(self, file_id)
    }

    fn enumerate_subsystems(&self, file_id: FileId) -> Vec<Arc<bsl_metadata::Subsystem>> {
        RootDatabaseImpl::enumerate_subsystems_for_file(self, file_id)
    }

    fn has_config_root(&self, file_id: FileId) -> bool {
        !RootDatabaseImpl::all_config_paths(self).is_empty()
            || RootDatabase::get_configuration(self, file_id).is_some()
    }

    fn file_extension_name(&self, file_id: FileId) -> Option<String> {
        let file_path = vfs_helpers::get_file_path(self, file_id)?;
        self.extension_name_for_path(&file_path)
    }

    fn file_has_visible_config(&self, file_id: FileId) -> bool {
        if self
            .file_compilation_context(file_id)
            .is_some_and(|context| context.origin == hir::CompilationContextOrigin::Unknown)
        {
            return false;
        }
        let Some(file_path) = vfs_helpers::get_file_path(self, file_id) else {
            return false;
        };

        match self.visible_roots_for_file(file_id) {
            Some(roots) => roots.main.is_some() || !roots.chain.is_empty(),
            None => vfs_helpers::find_configuration_root(self, &file_path).is_some(),
        }
    }

    fn file_in_main_configuration(&self, file_id: FileId) -> bool {
        let snapshot = RootDatabaseImpl::workspace_configs_snapshot(self);
        let Some(main) =
            snapshot.paths.iter().find_map(|(label, path)| label.is_none().then_some(path))
        else {
            return false;
        };
        // A project that is only a directory of sources registers that directory as
        // an anonymous main root; it describes no configuration.
        let described = if let Some(hit) = self.main_config_described.get(main) {
            *hit.value()
        } else {
            let scoped = bsl_metadata::ScopedFs::new(&snapshot.source_exclusions);
            let value =
                bsl_metadata::source_layout::configuration_descriptor_in(main, &scoped).is_some();
            self.main_config_described.insert(main.clone(), value);
            value
        };
        described
            && RootDatabaseImpl::config_root_rank_and_label(self, file_id)
                .and_then(|(rank, _)| snapshot.topological_order.get(rank).copied())
                .is_some_and(|idx| !snapshot.is_external(idx))
    }

    fn extended_module_file(&self, file_id: FileId) -> Option<FileId> {
        crate::queries::weaving_target(self, file_id).map(|pair| pair.base_file(self))
    }

    fn recorders_for_register(
        &self,
        file_id: FileId,
        parent: bsl_metadata::MdoType,
        register_name: &str,
    ) -> Vec<String> {
        // A reverse relation (all documents writing to the register) cannot narrow
        // to one MDO, so it reads the whole merged visible configuration for now; a
        // per-document reverse index is a follow-up.
        self.merged_visible_configuration(file_id)
            .map(|config| {
                config
                    .recorders_for_register(parent, register_name)
                    .iter()
                    .map(|n| n.as_str().to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn merged_visible_configuration(
        &self,
        file_id: FileId,
    ) -> Option<Arc<bsl_metadata::Configuration>> {
        let input_for = |path: &std::path::Path| -> metadata::ConfigurationPathInput<'_> {
            metadata::intern_configuration_path(
                self,
                &path.to_string_lossy(),
                self.config_root_revision_for_path(path),
            )
        };

        let Some(roots) = self.visible_roots_for_file(file_id) else {
            let file_path = vfs_helpers::get_file_path(self, file_id)?;
            let config_root = vfs_helpers::find_configuration_root(self, &file_path)?;
            return Some(self.load_configuration(input_for(&config_root)));
        };

        // Forward composition through the memoised chain query: the base, then
        // each dependency's overlay in order, the file's own extension last. The
        // deep clone of the accumulated configuration runs once per unique chain
        // prefix, not on every metadata lookup.
        let chain_inputs: Vec<metadata::ConfigurationPathInput<'_>> = roots
            .main
            .iter()
            .map(|p| input_for(p))
            .chain(roots.chain.iter().map(|(_, p)| input_for(p)))
            .collect();
        match chain_inputs.as_slice() {
            [] => None,
            _ => {
                // Warm every prefix bottom-up so the recursive step inside
                // `chain_configuration` always finds its sub-chain memoised:
                // the recursion depth stays 1 regardless of chain length.
                for prefix_len in 2..chain_inputs.len() {
                    let prefix =
                        metadata::ConfigChainInput::new(self, chain_inputs[..prefix_len].to_vec());
                    let _ = metadata::chain_configuration(self, prefix);
                }
                let chain = metadata::ConfigChainInput::new(self, chain_inputs);
                Some(metadata::chain_configuration(self, chain))
            }
        }
    }

    fn resolved_module_summary(
        &self,
        module_id: ModuleId,
    ) -> Arc<hir::call_graph::ResolvedModuleSummary> {
        let file_id_input = base_db::FileIdInput::new(self, module_id.file_id);
        hir::resolved_module_summary_query(self, file_id_input)
    }

    fn workspace_call_graph(
        &self,
        source_root_id: base_db::SourceRootId,
    ) -> Arc<hir::call_graph::WorkspaceCallGraph> {
        let source_root_input = self.source_root_input(source_root_id);
        hir::workspace_call_graph_query(self, source_root_input)
    }
}
