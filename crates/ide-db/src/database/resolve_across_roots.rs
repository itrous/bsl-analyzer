use super::*;

impl RootDatabaseImpl {
    /// Config-root path strings in visibility precedence: the base configuration first,
    /// then each extension, then every external object. Order is load-bearing for the
    /// `*_across_roots` resolvers — the base is an object's authoritative definition,
    /// extensions overlay it, and an external root holds only its own kind.
    pub(super) fn ordered_config_roots(&self) -> Vec<String> {
        let snapshot = self.workspace_configs_snapshot();
        let paths = &snapshot.paths;
        debug_assert!(
            paths.iter().filter(|(label, _)| label.is_none()).count() <= 1,
            "all_config_paths must carry at most one None-labelled base root",
        );
        snapshot.inventory_order().map(|idx| paths[idx].1.to_string_lossy().into_owned()).collect()
    }

    /// [`Self::ordered_config_roots`] without the external objects: the designer's
    /// view, for a resolver whose language names none of them.
    pub(crate) fn designer_config_roots(&self) -> Vec<String> {
        let snapshot = self.workspace_configs_snapshot();
        snapshot
            .designer_order()
            .map(|idx| snapshot.paths[idx].1.to_string_lossy().into_owned())
            .collect()
    }

    pub(super) fn effective_metadata_members_from_roots(
        &self,
        roots: impl IntoIterator<Item = (Option<String>, std::path::PathBuf)>,
        mdo_type: bsl_metadata::MdoType,
        name: &str,
    ) -> Option<Arc<Vec<EffectiveMetadataMember>>> {
        let mut found_object = false;
        let mut members: Vec<EffectiveMetadataMember> = Vec::new();

        for (source_extension, root) in roots {
            let Some(listing) = self.metadata_listing(&root.to_string_lossy()) else { continue };
            let Some(object) = metadata::resolve_metadata_object_semantic(
                self,
                listing,
                mdo_type,
                name.to_string(),
            ) else {
                continue;
            };
            found_object = true;

            for member in EffectiveMetadataMemberValue::declared_by(&object) {
                members.retain(|existing| {
                    !stdx::case::eq_ignore_case(existing.member.name(), member.name())
                });
                members.push(EffectiveMetadataMember {
                    member,
                    source_extension: source_extension.clone(),
                });
            }
        }

        found_object.then(|| Arc::new(members))
    }

    /// Effective top-level object members in the workspace-wide view. The base
    /// is composed first, followed by every loaded extension in the workspace's
    /// stable topological order, then the external objects, which only ever
    /// answer for their own kinds. An unread or absent root contributes nothing.
    pub fn effective_metadata_members_across_roots(
        &self,
        mdo_type: bsl_metadata::MdoType,
        name: &str,
    ) -> Option<Arc<Vec<EffectiveMetadataMember>>> {
        let snapshot = self.workspace_configs_snapshot();
        let roots = snapshot.inventory_order().map(|idx| snapshot.paths[idx].clone());
        self.effective_metadata_members_from_roots(roots, mdo_type, name)
    }

    /// Effective top-level object members visible from one file: base,
    /// transitive dependencies, then the file's own extension. With no registered roots the
    /// file's own configuration answers, as it does for the object itself.
    pub fn effective_metadata_members_for_file(
        &self,
        file_id: FileId,
        mdo_type: bsl_metadata::MdoType,
        name: &str,
    ) -> Option<Arc<Vec<EffectiveMetadataMember>>> {
        let Some(roots) = self.visible_roots_for_file(file_id) else {
            let object = self.resolve_metadata_object_for_file(file_id, mdo_type, name)?;
            let members = EffectiveMetadataMemberValue::declared_by(&object)
                .map(|member| EffectiveMetadataMember { member, source_extension: None });
            return Some(Arc::new(members.collect()));
        };
        let ordered = roots
            .main
            .into_iter()
            .map(|path| (None, path))
            .chain(roots.chain.into_iter().map(|(label, path)| (Some(label), path)));
        self.effective_metadata_members_from_roots(ordered, mdo_type, name)
    }

    /// Resolve a metadata object visible anywhere in the configuration — base plus every
    /// extension — composing base with each extension's overlay via
    /// [`bsl_metadata::MetadataObject::apply_extension_overlay`]. The root-scoped
    /// counterpart of [`Self::resolve_metadata_object_for_file`] for a consumer that has
    /// NO file anchor (the MCP `metadata object` tool): visibility is the whole
    /// workspace, not one file's root. Deliberately wider than a base-only read —
    /// an object defined only in an extension is found, and an external object is
    /// found under its own kind.
    pub fn resolve_metadata_object_across_roots(
        &self,
        mdo_type: bsl_metadata::MdoType,
        name: &str,
    ) -> Option<Arc<bsl_metadata::MetadataObject>> {
        self.resolve_metadata_object_over(self.ordered_config_roots(), mdo_type, name, true)
    }

    /// Resolve a metadata object in the selected root's designer visibility scope.
    pub fn resolve_metadata_object_for_inspection_root(
        &self,
        root_id: &str,
        mdo_type: bsl_metadata::MdoType,
        name: &str,
    ) -> Result<Option<Arc<bsl_metadata::MetadataObject>>, String> {
        self.resolve_metadata_object_for_inspection_root_path(root_id, None, mdo_type, name)
    }

    pub fn resolve_metadata_object_for_inspection_root_path(
        &self,
        root_id: &str,
        exact_path: Option<&std::path::Path>,
        mdo_type: bsl_metadata::MdoType,
        name: &str,
    ) -> Result<Option<Arc<bsl_metadata::MetadataObject>>, String> {
        let roots = self
            .inspection_roots_resolved(Some(root_id), exact_path)?
            .into_iter()
            .map(|(_, path)| path.to_string_lossy().into_owned())
            .collect();
        Ok(self.resolve_metadata_object_over(roots, mdo_type, name, true))
    }

    /// [`Self::resolve_metadata_object_across_roots`] over the designer's view alone —
    /// what a query resolver composes over, since SDBL names no external object.
    pub fn resolve_metadata_object_across_designer_roots(
        &self,
        mdo_type: bsl_metadata::MdoType,
        name: &str,
    ) -> Option<Arc<bsl_metadata::MetadataObject>> {
        self.resolve_metadata_object_over(self.designer_config_roots(), mdo_type, name, false)
    }

    pub(super) fn resolve_metadata_object_over(
        &self,
        roots: Vec<String>,
        mdo_type: bsl_metadata::MdoType,
        name: &str,
        include_inspection: bool,
    ) -> Option<Arc<bsl_metadata::MetadataObject>> {
        let snapshot = self.workspace_configs_snapshot();
        let main_listing =
            snapshot.paths.iter().zip(&snapshot.kinds).find_map(|((_, path), kind)| {
                (*kind == metadata::RootKind::Base)
                    .then(|| self.metadata_listing(&path.to_string_lossy()))
                    .flatten()
            });
        let mut acc: Option<bsl_metadata::MetadataObject> = None;
        for root in roots {
            let Some(listing) = self.metadata_listing(&root) else { continue };
            let found = if include_inspection {
                metadata::resolve_metadata_object(self, listing, mdo_type, name.to_string())
            } else {
                metadata::resolve_metadata_object_semantic(
                    self,
                    listing,
                    mdo_type,
                    name.to_string(),
                )
            };
            if let Some(found) = found {
                let mut overlay = (*found).clone();
                if let Some(mut common) = self.extension_common_attributes_for_listing(
                    listing,
                    main_listing,
                    mdo_type,
                    name,
                ) {
                    if bsl_metadata::kind_takes_common_attributes(mdo_type)
                        && overlay.object_belonging == bsl_metadata::ObjectBelonging::Adopted
                        && !acc.as_ref().is_some_and(|base| overlay.adopts(base))
                    {
                        common.open = true;
                    }
                    overlay.set_common_attributes(common);
                }
                match &mut acc {
                    None => acc = Some(overlay),
                    Some(base) if overlay.adopts(base) => base.apply_extension_overlay(&overlay),
                    Some(base) => *base = overlay,
                }
            }
        }
        acc.map(Arc::new)
    }

    /// The register counterpart of [`Self::resolve_metadata_object_across_roots`]:
    /// resolve a register by kind + name across base and every extension, folding each
    /// extension's overlay via [`bsl_metadata::Register::apply_extension_overlay`].
    pub fn resolve_register_across_roots(
        &self,
        mdo_type: bsl_metadata::MdoType,
        name: &str,
    ) -> Option<Arc<bsl_metadata::Register>> {
        let mut register =
            self.resolve_register_over(self.ordered_config_roots(), mdo_type, name, true)?;
        Arc::make_mut(&mut register).resolve_recorder_type(|| {
            self.document_recorders_across_designer_roots(mdo_type, name)
        });
        Some(register)
    }

    pub(super) fn document_recorders_across_designer_roots(
        &self,
        kind: bsl_metadata::MdoType,
        name: &str,
    ) -> Vec<String> {
        use bsl_metadata::{MdoType, MetadataObject};

        let roots = self.designer_config_roots();
        let writes_register = |document: &MetadataObject| {
            document.register_records().iter().any(|(register_kind, register_name)| {
                *register_kind == kind && stdx::case::eq_ignore_case(register_name, name)
            })
        };
        // Scan document declarations only. Effective resolution checks whether a later
        // root shadows a candidate, without loading other metadata families.
        let mut candidates = std::collections::BTreeSet::new();
        for root in &roots {
            let Some(listing) = self.metadata_listing(root) else { continue };
            for entry in
                listing.entries(self).iter().filter(|entry| entry.kind == MdoType::Document)
            {
                if metadata::resolve_metadata_object_semantic(
                    self,
                    listing,
                    MdoType::Document,
                    entry.name.clone(),
                )
                .is_some_and(|document| writes_register(&document))
                {
                    candidates.insert(entry.name.fold_lower());
                }
            }
        }
        candidates
            .into_iter()
            .filter_map(|candidate| {
                self.resolve_metadata_object_over(
                    roots.clone(),
                    MdoType::Document,
                    &candidate,
                    false,
                )
                .filter(|document| writes_register(document))
                .map(|document| document.name.clone())
            })
            .collect()
    }

    /// [`Self::resolve_register_across_roots`] over the designer's view alone.
    pub fn resolve_register_across_designer_roots(
        &self,
        mdo_type: bsl_metadata::MdoType,
        name: &str,
    ) -> Option<Arc<bsl_metadata::Register>> {
        self.resolve_register_over(self.designer_config_roots(), mdo_type, name, false)
    }

    pub(super) fn resolve_register_over(
        &self,
        roots: Vec<String>,
        mdo_type: bsl_metadata::MdoType,
        name: &str,
        include_inspection: bool,
    ) -> Option<Arc<bsl_metadata::Register>> {
        let snapshot = self.workspace_configs_snapshot();
        let main_listing =
            snapshot.paths.iter().zip(&snapshot.kinds).find_map(|((_, path), kind)| {
                (*kind == metadata::RootKind::Base)
                    .then(|| self.metadata_listing(&path.to_string_lossy()))
                    .flatten()
            });
        let mut acc: Option<bsl_metadata::Register> = None;
        for root in roots {
            let Some(listing) = self.metadata_listing(&root) else { continue };
            let found = if include_inspection {
                metadata::resolve_register(self, listing, mdo_type, name.to_string())
            } else {
                metadata::resolve_register_semantic(self, listing, mdo_type, name.to_string())
            };
            if let Some(found) = found {
                let mut overlay = (*found).clone();
                if let Some(mut common) = self.extension_common_attributes_for_listing(
                    listing,
                    main_listing,
                    mdo_type,
                    name,
                ) {
                    if overlay.object_belonging() == bsl_metadata::ObjectBelonging::Adopted
                        && !acc.as_ref().is_some_and(|base| overlay.adopts(base))
                    {
                        common.open = true;
                    }
                    overlay.set_common_attributes(common);
                }
                match &mut acc {
                    None => acc = Some(overlay),
                    Some(base) if overlay.adopts_by_kind_and_name(base) => {
                        base.apply_extension_overlay(&overlay)
                    }
                    Some(base) => *base = overlay,
                }
            }
        }
        acc.map(Arc::new)
    }

    /// The defined-type counterpart of [`Self::resolve_metadata_object_across_roots`], for a
    /// consumer with no file anchor.
    ///
    /// The composition differs from its two neighbours and cannot be copied from them: a
    /// metadata object folds each extension's overlay into the base, whereas an extension
    /// **replaces** a defined type's underlying type wholesale (see
    /// [`metadata::resolve_defined_type`]). So the last root that defines the name wins
    /// outright, and the base is consulted only when no extension defines it — the same
    /// replacement semantics [`Self::resolve_defined_type_for_file`] applies along a file's
    /// visibility chain, widened here to the whole configuration.
    pub fn resolve_defined_type_across_roots(
        &self,
        name: &str,
    ) -> Option<bsl_metadata::AttributeType> {
        self.resolve_defined_type_over(self.ordered_config_roots(), name)
    }

    /// [`Self::resolve_defined_type_across_roots`] over the designer's view alone.
    pub fn resolve_defined_type_across_designer_roots(
        &self,
        name: &str,
    ) -> Option<bsl_metadata::AttributeType> {
        self.resolve_defined_type_over(self.designer_config_roots(), name)
    }

    pub(super) fn resolve_defined_type_over(
        &self,
        roots: Vec<String>,
        name: &str,
    ) -> Option<bsl_metadata::AttributeType> {
        let mut found: Option<bsl_metadata::AttributeType> = None;
        for root in roots {
            let Some(listing) = self.metadata_listing(&root) else { continue };
            if let Some((underlying, has_explicit_type)) =
                metadata::resolve_defined_type_entry(self, listing, name.to_string())
            {
                if has_explicit_type || found.is_none() {
                    found = Some((*underlying).clone());
                }
            }
        }
        found
    }

    /// The common-module counterpart of [`Self::resolve_metadata_object_across_roots`],
    /// for a consumer with no file anchor: the base module overlaid by every extension,
    /// with the composition rule of [`Self::resolve_common_module_for_file`]. The second
    /// value lists the roots that declare the name.
    pub fn resolve_common_module_across_roots(
        &self,
        name: &str,
    ) -> Option<(bsl_metadata::ComposedCommonModule, Vec<String>)> {
        use bsl_metadata::traits::MdObject;

        let mut origins = Vec::new();
        let mut by_root = Vec::new();
        let mut had_incomplete_source = false;

        for root in self.designer_config_roots() {
            let Some(listing) = self.metadata_listing(&root) else { continue };
            let mut root_matched = false;
            let mut root_candidates = 0usize;
            let mut root_modules = Vec::new();
            for entry in listing.common_modules(self).iter() {
                if !stdx::case::eq_ignore_case(&entry.name, name) {
                    continue;
                }
                root_matched = true;
                root_candidates += 1;
                let file = metadata::CommonModuleFile::new(self, entry.main);
                let Some(module) = metadata::parse_common_module_query(self, file) else {
                    had_incomplete_source = true;
                    continue;
                };
                if !stdx::case::eq_ignore_case(module.name(), name) {
                    had_incomplete_source = true;
                    continue;
                }
                root_modules.push(module);
            }
            if root_matched {
                origins.push(root);
            }
            if root_candidates > 1 {
                had_incomplete_source = true;
            }
            if !root_modules.is_empty() {
                by_root.push(root_modules);
            }
        }

        let mut composed = compose_common_modules(by_root)?;
        if had_incomplete_source {
            composed.resolution_incomplete = true;
        }
        Some((composed, origins))
    }

    /// Resolve an event subscription by name across base + every extension. Event
    /// subscriptions carry no extension-overlay merge (mirroring
    /// [`Self::resolve_event_subscription_for_file`], which reads a single side),
    /// so this returns the first match in precedence order — base wins, an
    /// extension-only subscription is still surfaced.
    pub fn resolve_event_subscription_across_roots(
        &self,
        name: &str,
    ) -> Option<Arc<bsl_metadata::EventSubscription>> {
        self.ordered_config_roots().iter().find_map(|root| {
            let listing = self.metadata_listing(root)?;
            metadata::resolve_event_subscription(self, listing, name.to_string())
        })
    }

    /// Resolve a scheduled job at per-file granularity across designer roots.
    pub fn resolve_scheduled_job_across_roots(
        &self,
        name: &str,
    ) -> Option<Arc<bsl_metadata::ScheduledJob>> {
        self.designer_config_roots().into_iter().find_map(|root| {
            metadata::resolve_scheduled_job(self, self.metadata_listing(&root)?, name.to_string())
        })
    }

    /// Compose a subsystem's known content across designer roots.
    pub fn resolve_subsystem_across_roots(
        &self,
        name: &str,
    ) -> Option<Arc<bsl_metadata::Subsystem>> {
        let mut merged: Option<bsl_metadata::Subsystem> = None;
        let mut origins = Vec::new();
        for root in self.designer_config_roots() {
            if let Some(value) = metadata::resolve_subsystem_in_root(self, &root, name) {
                match &mut merged {
                    Some(base) if value.adopts(base) => base.merge_from(&value),
                    Some(base) => {
                        *base = (*value).clone();
                        base.resolution_incomplete = true;
                    }
                    None => {
                        let mut value = (*value).clone();
                        value.resolution_incomplete |=
                            value.object_belonging == bsl_metadata::ObjectBelonging::Adopted;
                        merged = Some(value);
                    }
                }
                origins.push(root);
            }
        }
        merged.map(|mut subsystem| {
            subsystem.source_roots = origins;
            Arc::new(subsystem)
        })
    }

    /// Resolve declarations without manager types, preserving each actual source root.
    pub fn resolve_read_object_across_roots(
        &self,
        kind: bsl_metadata::read_object::ReadObjectKind,
        name: &str,
    ) -> Option<(Arc<bsl_metadata::read_object::ReadObject>, Vec<String>)> {
        let mut merged: Option<bsl_metadata::read_object::ReadObject> = None;
        let mut origins = Vec::new();
        for root in self.designer_config_roots() {
            if let Some(object) = metadata::resolve_read_object_in_root(self, &root, kind, name) {
                match &mut merged {
                    Some(base) if object.adopts(base) => base.apply_overlay(&object),
                    Some(base) => {
                        *base = (*object).clone();
                        base.resolution_incomplete = true;
                    }
                    None => {
                        let mut object = (*object).clone();
                        object.resolution_incomplete |=
                            object.object_belonging == bsl_metadata::ObjectBelonging::Adopted;
                        merged = Some(object);
                    }
                }
                origins.push(root);
            }
        }
        merged.map(|value| (Arc::new(value), origins))
    }

    /// Resolve an HTTP service by name across base + every extension (first match in
    /// precedence order; services carry no overlay merge, matching
    /// [`Self::resolve_http_service_for_file`]).
    pub fn resolve_http_service_across_roots(
        &self,
        name: &str,
    ) -> Option<Arc<bsl_metadata::HTTPService>> {
        self.ordered_config_roots().iter().find_map(|root| {
            let listing = self.metadata_listing(root)?;
            metadata::resolve_http_service(self, listing, name.to_string())
        })
    }

    /// Resolve a Web service by name across base + every extension (first match; no
    /// overlay merge, matching [`Self::resolve_web_service_for_file`]).
    pub fn resolve_web_service_across_roots(
        &self,
        name: &str,
    ) -> Option<Arc<bsl_metadata::WebService>> {
        self.ordered_config_roots().iter().find_map(|root| {
            let listing = self.metadata_listing(root)?;
            metadata::resolve_web_service(self, listing, name.to_string())
        })
    }

    /// Resolve an integration service by name across base + every extension (first
    /// match; no overlay merge, matching [`Self::resolve_integration_service_for_file`]).
    pub fn resolve_integration_service_across_roots(
        &self,
        name: &str,
    ) -> Option<Arc<bsl_metadata::IntegrationService>> {
        self.ordered_config_roots().iter().find_map(|root| {
            let listing = self.metadata_listing(root)?;
            metadata::resolve_integration_service(self, listing, name.to_string())
        })
    }

    /// The whole [`bsl_metadata::Configuration`] for one config root, via the cached
    /// `load_configuration` Salsa query (Channel-2). This IS a full `load_from_directory`
    /// when it recomputes, so it is for the rare configuration-header reads
    /// (`name`/`uuid`, extension names/counts) the per-MDO listing does not carry — never
    /// the hot `object` point-lookup. Invalidated by `bump_config_for_paths`, so a
    /// metadata drift re-parses it lazily on the next header read.
    pub fn configuration_for_root(&self, root: &Path) -> Arc<bsl_metadata::Configuration> {
        let path_input = metadata::intern_configuration_path(
            self,
            &root.to_string_lossy(),
            self.config_root_revision_for_path(root),
        );
        if !self.workspace_load_complete() {
            tracing::debug!("workspace load incomplete; whole-config load gated to empty");
            return Arc::new(bsl_metadata::Configuration::new("Configuration"));
        }
        if self.prepared_metadata_inputs
            && (self.graph_config_cache.is_none() || self.disk_file_opener.is_some())
        {
            let root = path_input.path(self);
            if let Some(listing) = self.metadata_listing(root) {
                return metadata::load_configuration_from_prepared_inputs(
                    self, path_input, listing,
                );
            }
            tracing::warn!(%root, "prepared metadata listing missing; returning empty configuration");
            return Arc::new(bsl_metadata::Configuration::new("Configuration"));
        }
        let config = metadata::load_configuration_for_inspection(self, path_input);
        self.reconcile_common_module_protection(root, path_input, config)
    }

    pub(super) fn reconcile_common_module_protection(
        &self,
        root: &Path,
        path_input: metadata::ConfigurationPathInput<'_>,
        config: Arc<bsl_metadata::Configuration>,
    ) -> Arc<bsl_metadata::Configuration> {
        let root_str = path_input.path(self);
        let Some(listing) = self.metadata_listing(root_str) else {
            return config;
        };
        // Reconcile CommonModule protection and URI indexes with Salsa's live
        // BSL_SOURCE_ROOT state (O(1) per module via cached `common_module_index`).
        // Modules without any `.bsl` body FileId (e.g. Designer `Ext/Module.bin`)
        // return `None` so the disk loader's protection status is preserved.
        let index = metadata::common_module_index(self, listing);
        let live_body_state = |name: &str| -> Option<(FileId, bool)> {
            let body_id =
                index.lookup_module_file(name).or_else(|| index.lookup_unread_module_file(name))?;
            Some((body_id, self.file_is_protected(body_id)))
        };
        let needs_patch = config.common_modules().iter().any(|cm| {
            use bsl_metadata::traits::{MdObject, Module};
            live_body_state(cm.name()).is_some_and(|(_, live)| cm.is_protected() != live)
        });
        if !needs_patch {
            return config;
        }
        let root_canonical = std::fs::canonicalize(root).ok();
        let rel_to_root = |path: &Path| -> Option<String> {
            let rel = path
                .strip_prefix(root)
                .ok()
                .or_else(|| root_canonical.as_deref().and_then(|c| path.strip_prefix(c).ok()))?;
            Some(rel.to_string_lossy().replace('\\', "/"))
        };
        let logical_body_uri = |name: &str, body_id: FileId| -> Option<String> {
            // Prefer the logical path derived from the enrolled CommonModule metadata
            // descriptor (matching the disk loader's URI even when the body file is a
            // symlink registered by its canonical target), falling back to `body_id`.
            let from_descriptor = index.lookup(name).and_then(|main_id| {
                let meta_root = self.try_source_root_input(base_db::METADATA_SOURCE_ROOT)?;
                let main_path = meta_root.root(self).file_set().path_for_file(&main_id)?.as_path();
                let logical_body =
                    if bsl_conventions::has_extension(main_path, bsl_conventions::MDO_EXTENSION) {
                        main_path
                            .parent()?
                            .join(bsl_conventions::ConventionalName::Module.canonical())
                    } else {
                        main_path
                            .with_extension("")
                            .join(bsl_conventions::ConventionalName::Ext.canonical())
                            .join(bsl_conventions::ConventionalName::Module.canonical())
                    };
                rel_to_root(&logical_body)
            });
            from_descriptor.or_else(|| {
                let path = vfs_helpers::get_file_path(self, body_id)?;
                rel_to_root(&path)
            })
        };
        let mut patched = (*config).clone();
        let count = patched.common_modules().len();
        for idx in 0..count {
            use bsl_metadata::traits::{MdObject, Module};
            let (name, was_protected) = {
                let cm = &patched.common_modules()[idx];
                (cm.name().to_owned(), cm.is_protected())
            };
            if let Some((body_id, live)) = live_body_state(&name) {
                if was_protected != live {
                    let next_uri = if live { None } else { logical_body_uri(&name, body_id) };
                    patched.set_common_module_protection(idx, live, next_uri);
                }
            }
        }
        Arc::new(patched)
    }

    /// Resolve the common module that owns the `Ext/Module.bsl` whose id is
    /// `module_file_id` (typically the file currently being analysed). Answers "is
    /// this `.bsl` a common module's source, and if so which?" via the per-root
    /// reverse index when the substrate is populated, falling back to a
    /// root-relative URI scan over the visible roots' common modules otherwise;
    /// the owner's metadata is then composed by name over the roots visible to the
    /// file, as [`Self::resolve_common_module_for_file`] does.
    pub fn common_module_for_file_id(
        &self,
        module_file_id: FileId,
    ) -> Option<Arc<bsl_metadata::CommonModule>> {
        use bsl_metadata::traits::MdObject;
        let owner = self.common_module_owner_of_file(module_file_id)?;
        self.resolve_common_module_for_file(module_file_id, owner.name()).or(Some(owner))
    }

    pub(super) fn common_module_owner_of_file(
        &self,
        module_file_id: FileId,
    ) -> Option<Arc<bsl_metadata::CommonModule>> {
        let (main_listing, chain_listings, bootstrapped) =
            self.metadata_listings_for_file(module_file_id)?;

        if bootstrapped {
            let resolve_in = |listing: Option<metadata::MetadataListingInput>| {
                listing
                    .and_then(|l| metadata::resolve_common_module_by_file(self, l, module_file_id))
            };
            return chain_listings
                .into_iter()
                .rev()
                .find_map(resolve_in)
                .or_else(|| resolve_in(main_listing));
        }

        let file_path = vfs_helpers::get_file_path(self, module_file_id)?;
        let file_path_lower = file_path.to_string_lossy().fold_lower();
        let paths = RootDatabaseImpl::all_config_paths(self);

        let load_at = |path: &std::path::Path| -> Arc<bsl_metadata::Configuration> {
            let path_input = metadata::intern_configuration_path(
                self,
                &path.to_string_lossy(),
                self.config_root_revision_for_path(path),
            );
            self.load_configuration(path_input)
        };

        let find_in = |root: &std::path::Path| -> Option<Arc<bsl_metadata::CommonModule>> {
            let config = load_at(root);
            // `root.join(uri).fold_lower() == file_path_lower` reduces to a relative
            // lookup: strip the (lowercased) root prefix and match the module's folded
            // root-relative URI, so the O(all-modules) per-call Cyrillic re-fold is gone.
            // The separator between root and remainder is mandatory so a sibling whose
            // name merely starts with the root (`/cfg` vs `/cfgX`) is not a false match.
            let root_lower = root.to_string_lossy().fold_lower();
            let root_lower = root_lower.strip_suffix(['/', '\\']).unwrap_or(&root_lower);
            let rel = file_path_lower.strip_prefix(root_lower)?.strip_prefix(['/', '\\'])?;
            config.find_common_module_by_uri_lower(rel).cloned().map(Arc::new)
        };

        if paths.is_empty() {
            let config_root = vfs_helpers::find_configuration_root(self, &file_path)?;
            return find_in(&config_root);
        }

        let roots = self.visible_roots_for_file(module_file_id)?;
        roots
            .main
            .as_ref()
            .and_then(|p| find_in(p))
            .or_else(|| roots.chain.iter().rev().find_map(|(_, p)| find_in(p)))
    }

    pub fn http_service_for_file_id(
        &self,
        module_file_id: FileId,
    ) -> Option<Arc<bsl_metadata::HTTPService>> {
        let (main_listing, chain_listings, bootstrapped) =
            self.metadata_listings_for_file(module_file_id)?;

        if bootstrapped {
            let resolve_in = |listing: Option<metadata::MetadataListingInput>| {
                listing
                    .and_then(|l| metadata::resolve_http_service_by_file(self, l, module_file_id))
            };
            return chain_listings
                .into_iter()
                .rev()
                .find_map(resolve_in)
                .or_else(|| resolve_in(main_listing));
        }

        use hir::ConfigsDatabase;
        let file_path = vfs_helpers::get_file_path(self, module_file_id)?;
        self.merged_visible_configuration(module_file_id)
            .and_then(|config| metadata::find_http_service_by_path(&config, &file_path))
    }

    pub fn web_service_for_file_id(
        &self,
        module_file_id: FileId,
    ) -> Option<Arc<bsl_metadata::WebService>> {
        let (main_listing, chain_listings, bootstrapped) =
            self.metadata_listings_for_file(module_file_id)?;

        if bootstrapped {
            let resolve_in = |listing: Option<metadata::MetadataListingInput>| {
                listing.and_then(|l| metadata::resolve_web_service_by_file(self, l, module_file_id))
            };
            return chain_listings
                .into_iter()
                .rev()
                .find_map(resolve_in)
                .or_else(|| resolve_in(main_listing));
        }

        use hir::ConfigsDatabase;
        let file_path = vfs_helpers::get_file_path(self, module_file_id)?;
        self.merged_visible_configuration(module_file_id)
            .and_then(|config| metadata::find_web_service_by_path(&config, &file_path))
    }

    pub fn integration_service_for_file_id(
        &self,
        module_file_id: FileId,
    ) -> Option<Arc<bsl_metadata::IntegrationService>> {
        let (main_listing, chain_listings, bootstrapped) =
            self.metadata_listings_for_file(module_file_id)?;

        if bootstrapped {
            let resolve_in = |listing: Option<metadata::MetadataListingInput>| {
                listing.and_then(|l| {
                    metadata::resolve_integration_service_by_file(self, l, module_file_id)
                })
            };
            return chain_listings
                .into_iter()
                .rev()
                .find_map(resolve_in)
                .or_else(|| resolve_in(main_listing));
        }

        use hir::ConfigsDatabase;
        let file_path = vfs_helpers::get_file_path(self, module_file_id)?;
        self.merged_visible_configuration(module_file_id)
            .and_then(|config| metadata::find_integration_service_by_path(&config, &file_path))
    }
}
