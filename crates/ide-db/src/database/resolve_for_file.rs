use super::*;

impl RootDatabaseImpl {
    /// Resolve a single metadata object visible to `file_id` at per-MDO Salsa
    /// granularity, composing the main config with the file's applicable extension
    /// via [`MetadataObject::apply_extension_overlay`] (or whichever side alone
    /// exists) — exactly as `merged_visible_configuration` does per object.
    ///
    /// Replaces a `merged_visible_configuration().find_metadata_object` lookup for
    /// the migrated consumers. When the per-MDO substrate is populated (the LSP
    /// bootstrap ran), it resolves through the per-MDO queries so the caller depends
    /// on only that MDO — editing an unrelated MDO does not invalidate it. When the
    /// substrate is absent (batch analysis, the graph build's per-batch DBs, tests),
    /// it falls back to the whole-config merged lookup: identical result, no
    /// narrowing. Returns `None` when the file has no registered config root.
    pub fn resolve_metadata_object_for_file(
        &self,
        file_id: FileId,
        mdo_type: bsl_metadata::MdoType,
        name: &str,
    ) -> Option<Arc<bsl_metadata::MetadataObject>> {
        let (main_listing, chain_listings, bootstrapped) =
            self.metadata_listings_for_file(file_id)?;

        if !bootstrapped {
            use hir::ConfigsDatabase;
            return self
                .merged_visible_configuration(file_id)?
                .find_metadata_object(mdo_type, name)
                .cloned()
                .map(Arc::new);
        }

        // Forward overlay composition: the base result first, then each chain
        // root's overlay in dependency order, the file's own extension last.
        let mut merged: Option<bsl_metadata::MetadataObject> = None;
        for listing in main_listing.into_iter().chain(chain_listings.into_iter().flatten()) {
            let Some(parsed) = metadata::resolve_metadata_object_semantic(
                self,
                listing,
                mdo_type,
                name.to_string(),
            ) else {
                continue;
            };
            let mut overlay = (*parsed).clone();
            if let Some(mut common) =
                self.extension_common_attributes_for_listing(listing, main_listing, mdo_type, name)
            {
                if bsl_metadata::kind_takes_common_attributes(mdo_type)
                    && overlay.object_belonging == bsl_metadata::ObjectBelonging::Adopted
                    && !merged.as_ref().is_some_and(|base| overlay.adopts(base))
                {
                    common.open = true;
                }
                overlay.set_common_attributes(common);
            }
            match &mut merged {
                Some(base) if overlay.adopts(base) => base.apply_extension_overlay(&overlay),
                Some(base) => *base = overlay,
                None => merged = Some(overlay),
            }
        }
        merged.map(Arc::new)
    }

    /// The register counterpart of [`resolve_metadata_object_for_file`]: resolve a
    /// single register visible to `file_id`, composing main + the file's extension
    /// via [`bsl_metadata::Register::apply_extension_overlay`]. Per-MDO when the
    /// substrate is populated, falling back to
    /// `merged_visible_configuration().find_register_by_type_and_name` otherwise.
    pub fn resolve_register_for_file(
        &self,
        file_id: FileId,
        mdo_type: bsl_metadata::MdoType,
        name: &str,
    ) -> Option<Arc<bsl_metadata::Register>> {
        let (main_listing, chain_listings, bootstrapped) =
            self.metadata_listings_for_file(file_id)?;

        if !bootstrapped {
            use hir::ConfigsDatabase;
            return self
                .merged_visible_configuration(file_id)?
                .find_register_by_type_and_name(mdo_type, name)
                .cloned()
                .map(Arc::new);
        }

        let mut merged: Option<bsl_metadata::Register> = None;
        for listing in main_listing.into_iter().chain(chain_listings.into_iter().flatten()) {
            let Some(parsed) =
                metadata::resolve_register_semantic(self, listing, mdo_type, name.to_string())
            else {
                continue;
            };
            let mut overlay = (*parsed).clone();
            if let Some(mut common) =
                self.extension_common_attributes_for_listing(listing, main_listing, mdo_type, name)
            {
                if overlay.object_belonging() == bsl_metadata::ObjectBelonging::Adopted
                    && !merged.as_ref().is_some_and(|base| overlay.adopts(base))
                {
                    common.open = true;
                }
                overlay.set_common_attributes(common);
            }
            match &mut merged {
                Some(base) if overlay.adopts_by_kind_and_name(base) => {
                    base.apply_extension_overlay(&overlay)
                }
                Some(base) => *base = overlay,
                None => merged = Some(overlay),
            }
        }
        merged.map(Arc::new)
    }

    /// Resolve a register visible to `file_id` by NAME alone (its kind unknown to
    /// the caller). The by-name counterpart of [`resolve_register_for_file`], with
    /// the same main + file's-extension overlay and per-MDO-or-fallback split.
    pub fn resolve_register_by_name_for_file(
        &self,
        file_id: FileId,
        name: &str,
    ) -> Option<Arc<bsl_metadata::Register>> {
        let (main_listing, chain_listings, bootstrapped) =
            self.metadata_listings_for_file(file_id)?;

        if !bootstrapped {
            use hir::ConfigsDatabase;
            return self
                .merged_visible_configuration(file_id)?
                .find_register(name)
                .cloned()
                .map(Arc::new);
        }

        // Same name along the chain: the WINNING kind is the last (most
        // dependent) hit's kind — a same-name register of a different kind is
        // not a borrow, so the later root's replaces outright, mirroring
        // `merge_extension_overlay`. All hits OF the winning kind then merge in
        // chain order, so a base register still contributes its fields when an
        // intervening dependency declared an unrelated kind under the name.
        let hits: Vec<_> = main_listing
            .into_iter()
            .chain(chain_listings.into_iter().flatten())
            .filter_map(|listing| {
                metadata::resolve_register_by_name_semantic(self, listing, name.to_string())
                    .map(|register| (listing, register))
            })
            .collect();
        let winning_kind = hits.last()?.1.mdo_type();
        let mut merged: Option<bsl_metadata::Register> = None;
        for (listing, parsed) in hits.into_iter().filter(|(_, hit)| hit.mdo_type() == winning_kind)
        {
            let mut overlay = (*parsed).clone();
            if let Some(mut common) = self.extension_common_attributes_for_listing(
                listing,
                main_listing,
                winning_kind,
                name,
            ) {
                if overlay.object_belonging() == bsl_metadata::ObjectBelonging::Adopted
                    && !merged.as_ref().is_some_and(|base| overlay.adopts(base))
                {
                    common.open = true;
                }
                overlay.set_common_attributes(common);
            }
            match &mut merged {
                Some(base) if overlay.adopts_by_kind_and_name(base) => {
                    base.apply_extension_overlay(&overlay)
                }
                Some(base) => *base = overlay,
                None => merged = Some(overlay),
            }
        }
        merged.map(Arc::new)
    }

    /// Whether the document journal `name` exists for `file_id`: in the base config or in the
    /// file's own visibility chain. `None` when that cannot be proven either way - the
    /// per-root listings are absent, one of them is incomplete, or the whole-config fallback
    /// has not scanned journals - so a caller reports a journal missing only on `Some(false)`.
    pub fn document_journal_exists_for_file(&self, file_id: FileId, name: &str) -> Option<bool> {
        let (main_listing, chain_listings, bootstrapped) =
            self.metadata_listings_for_file(file_id)?;

        if !bootstrapped {
            use hir::ConfigsDatabase;
            return self.merged_visible_configuration(file_id)?.has_document_journal(name);
        }

        let mut incomplete = false;
        for listing in main_listing.into_iter().chain(chain_listings.into_iter().flatten()) {
            match metadata::listing_document_journal_exists(self, listing, name) {
                Some(true) => return Some(true),
                Some(false) => {}
                None => incomplete = true,
            }
        }
        (!incomplete).then_some(false)
    }

    /// The defined-type counterpart of [`resolve_metadata_object_for_file`]:
    /// resolve a defined type's underlying type visible to `file_id`. A defined
    /// type's overlay replaces the underlying type wholesale, so the file's
    /// applicable extension wins outright over the base (no field merge). Per-
    /// defined-type when the substrate is populated, falling back to
    /// `merged_visible_configuration().resolve_defined_type` otherwise.
    pub fn resolve_defined_type_for_file(
        &self,
        file_id: FileId,
        name: &str,
    ) -> Option<bsl_metadata::AttributeType> {
        let (main_listing, chain_listings, bootstrapped) =
            self.metadata_listings_for_file(file_id)?;

        if !bootstrapped {
            use bsl_metadata::MetadataResolver;
            use hir::ConfigsDatabase;
            return self.merged_visible_configuration(file_id)?.resolve_defined_type(name);
        }

        // Overlay semantics matching `DefinedType::apply_extension_overlay`: any layer with
        // an explicit type (including an explicit empty `<Type/>` / `<type/>`) replaces the
        // base, while an adopted overlay with no declared type preserves the inherited type.
        let mut resolved: Option<bsl_metadata::AttributeType> = None;
        for listing in main_listing.into_iter().chain(chain_listings.into_iter().flatten()) {
            let Some((underlying, has_explicit_type)) =
                metadata::resolve_defined_type_entry(self, listing, name.to_string())
            else {
                continue;
            };
            if has_explicit_type || resolved.is_none() {
                resolved = Some((*underlying).clone());
            }
        }
        resolved
    }

    /// The common-module counterpart of [`resolve_metadata_object_for_file`]:
    /// resolve a common module's metadata by name visible to `file_id` — the base
    /// config overlaid by the file's visibility chain in order, the own extension
    /// last ([`bsl_metadata::CommonModule::apply_extension_overlay`]: a property
    /// absent in a borrowed module is inherited). A main-config common module is
    /// visible everywhere; an extension's common module is visible within that
    /// extension and its dependents (an unrelated extension's modules are not),
    /// the same scoping as metadata objects.
    /// Per-common-module when the substrate is populated, falling back to a
    /// per-config scan otherwise — `merge_extension_overlay` does not fold common
    /// modules into the merged configuration, so the fallback cannot go through
    /// `merged_visible_configuration`.
    pub fn resolve_common_module_for_file(
        &self,
        file_id: FileId,
        name: &str,
    ) -> Option<Arc<bsl_metadata::CommonModule>> {
        let (main_listing, chain_listings, bootstrapped) =
            self.metadata_listings_for_file(file_id)?;

        if bootstrapped {
            let resolve_in = |listing: Option<metadata::MetadataListingInput>| {
                listing.and_then(|l| metadata::resolve_common_module(self, l, name.to_string()))
            };
            return overlay_common_modules(
                std::iter::once(main_listing).chain(chain_listings).map(resolve_in),
            );
        }

        let find_in = |root: &std::path::Path| -> Option<Arc<bsl_metadata::CommonModule>> {
            let path_input = metadata::intern_configuration_path(
                self,
                &root.to_string_lossy(),
                self.config_root_revision_for_path(root),
            );
            self.load_configuration(path_input).find_common_module(name).cloned().map(Arc::new)
        };

        let Some(roots) = self.visible_roots_for_file(file_id) else {
            let file_path = vfs_helpers::get_file_path(self, file_id)?;
            let config_root = vfs_helpers::find_configuration_root(self, &file_path)?;
            return find_in(&config_root);
        };

        overlay_common_modules(
            roots
                .main
                .iter()
                .map(|p| find_in(p))
                .chain(roots.chain.iter().map(|(_, p)| find_in(p))),
        )
    }

    pub fn resolve_http_service_for_file(
        &self,
        file_id: FileId,
        name: &str,
    ) -> Option<Arc<bsl_metadata::HTTPService>> {
        let (main_listing, chain_listings, bootstrapped) =
            self.metadata_listings_for_file(file_id)?;

        if !bootstrapped {
            use hir::ConfigsDatabase;
            return self
                .merged_visible_configuration(file_id)?
                .find_http_service(name)
                .cloned()
                .map(Arc::new);
        }

        Self::substrate_listings(main_listing, &chain_listings)
            .into_iter()
            .find_map(|listing| metadata::resolve_http_service(self, listing, name.to_string()))
    }

    pub fn resolve_web_service_for_file(
        &self,
        file_id: FileId,
        name: &str,
    ) -> Option<Arc<bsl_metadata::WebService>> {
        let (main_listing, chain_listings, bootstrapped) =
            self.metadata_listings_for_file(file_id)?;

        if !bootstrapped {
            use hir::ConfigsDatabase;
            return self
                .merged_visible_configuration(file_id)?
                .find_web_service(name)
                .cloned()
                .map(Arc::new);
        }

        Self::substrate_listings(main_listing, &chain_listings)
            .into_iter()
            .find_map(|listing| metadata::resolve_web_service(self, listing, name.to_string()))
    }

    pub fn http_service_names_for_file(&self, file_id: FileId) -> Vec<String> {
        let Some((main_listing, chain_listings, bootstrapped)) =
            self.metadata_listings_for_file(file_id)
        else {
            return Vec::new();
        };

        if !bootstrapped {
            use hir::ConfigsDatabase;
            return self
                .merged_visible_configuration(file_id)
                .map(|config| {
                    config
                        .http_services()
                        .iter()
                        .map(|service| service.name().to_string())
                        .collect()
                })
                .unwrap_or_default();
        }

        Self::dedup_names(
            Self::substrate_listings(main_listing, &chain_listings).into_iter().flat_map(
                |listing| {
                    listing
                        .http_services(self)
                        .iter()
                        .map(|entry| entry.name.clone())
                        .collect::<Vec<_>>()
                },
            ),
        )
    }

    pub fn web_service_names_for_file(&self, file_id: FileId) -> Vec<String> {
        let Some((main_listing, chain_listings, bootstrapped)) =
            self.metadata_listings_for_file(file_id)
        else {
            return Vec::new();
        };

        if !bootstrapped {
            use hir::ConfigsDatabase;
            return self
                .merged_visible_configuration(file_id)
                .map(|config| {
                    config.web_services().iter().map(|service| service.name().to_string()).collect()
                })
                .unwrap_or_default();
        }

        Self::dedup_names(
            Self::substrate_listings(main_listing, &chain_listings).into_iter().flat_map(
                |listing| {
                    listing
                        .web_services(self)
                        .iter()
                        .map(|entry| entry.name.clone())
                        .collect::<Vec<_>>()
                },
            ),
        )
    }

    pub fn resolve_integration_service_for_file(
        &self,
        file_id: FileId,
        name: &str,
    ) -> Option<Arc<bsl_metadata::IntegrationService>> {
        let (main_listing, chain_listings, bootstrapped) =
            self.metadata_listings_for_file(file_id)?;

        if !bootstrapped {
            use hir::ConfigsDatabase;
            return self
                .merged_visible_configuration(file_id)?
                .find_integration_service(name)
                .cloned()
                .map(Arc::new);
        }

        Self::substrate_listings(main_listing, &chain_listings).into_iter().find_map(|listing| {
            metadata::resolve_integration_service(self, listing, name.to_string())
        })
    }

    /// The event-subscription counterpart of [`resolve_common_module_for_file`]:
    /// resolve a subscription by name visible to `file_id`. Event subscriptions are
    /// flat one-file metadata. `Configuration::merge_extension_overlay` does not
    /// merge subscriptions today, so the bootstrapped path intentionally resolves
    /// from the base listing, or from the file's own visibility chain when the
    /// project has no base, to match the merged whole-config lookup.
    pub fn resolve_event_subscription_for_file(
        &self,
        file_id: FileId,
        name: &str,
    ) -> Option<Arc<bsl_metadata::EventSubscription>> {
        let (main_listing, chain_listings, bootstrapped) =
            self.metadata_listings_for_file(file_id)?;

        if !bootstrapped {
            return self
                .get_all_configurations(file_id)
                .into_iter()
                .find_map(|(_, config)| config.find_event_subscription(name).cloned())
                .map(Arc::new);
        }

        Self::visible_event_subscription_listings(main_listing, &chain_listings)
            .into_iter()
            .find_map(|listing| {
                metadata::resolve_event_subscription(self, listing, name.to_string())
            })
    }

    pub fn event_subscription_names_for_file(&self, file_id: FileId) -> Vec<String> {
        let Some((main_listing, chain_listings, bootstrapped)) =
            self.metadata_listings_for_file(file_id)
        else {
            return Vec::new();
        };

        if !bootstrapped {
            return Self::dedup_names(self.get_all_configurations(file_id).into_iter().flat_map(
                |(_, config)| {
                    config
                        .event_subscriptions()
                        .iter()
                        .map(|subscription| subscription.name().to_string())
                        .collect::<Vec<_>>()
                },
            ));
        }

        Self::dedup_names(
            Self::visible_event_subscription_listings(main_listing, &chain_listings)
                .into_iter()
                .flat_map(|listing| {
                    listing
                        .event_subscriptions(self)
                        .iter()
                        .map(|entry| entry.name.clone())
                        .collect::<Vec<_>>()
                }),
        )
    }

    /// EventSubscription names declared by the main configuration only. Kept
    /// separate from the visible enumeration because older diagnostics explicitly
    /// inspect main-owned declarations while UnusedParameters needs the full chain.
    ///
    /// A project whose only configuration is an extension has no main to inspect:
    /// there the file's own visibility chain stands in for the main scope, or the
    /// subscription diagnostics of that project would see nothing at all
    /// (github#172). A registered main root whose substrate is absent (batch/CLI)
    /// is not that case: its whole-config lookup below stays main-only.
    pub fn main_event_subscription_names_for_file(&self, file_id: FileId) -> Vec<String> {
        let Some((main_listing, _, bootstrapped)) = self.metadata_listings_for_file(file_id) else {
            return Vec::new();
        };

        // `main_listing` is None both when the project has no main root at all
        // (the extension-only case) and when a main root is registered but the
        // substrate was not bootstrapped. Only the former stands the chain in
        // for the missing main; the latter keeps the main-only lookup below.
        if main_listing.is_none()
            && self.visible_roots_for_file(file_id).is_some_and(|roots| roots.main.is_none())
        {
            return self.event_subscription_names_for_file(file_id);
        }

        if bootstrapped {
            return main_listing
                .map(|listing| {
                    listing
                        .event_subscriptions(self)
                        .iter()
                        .map(|entry| entry.name.clone())
                        .collect()
                })
                .unwrap_or_default();
        }

        self.get_all_configurations(file_id)
            .into_iter()
            .find(|(name, _)| name.is_none())
            .map(|(_, config)| {
                config.event_subscriptions().iter().map(|entry| entry.name().to_string()).collect()
            })
            .unwrap_or_default()
    }

    /// Resolve the scheduled job `name` visible to `file_id` at per-scheduled-job
    /// granularity. Scheduled jobs are flat one-file metadata. The scheduled-job
    /// counterpart of [`resolve_event_subscription_for_file`]; the bootstrapped
    /// path reads the base listing, or the file's own visibility chain when the
    /// project has no base, to match the merged whole-config lookup.
    pub fn resolve_scheduled_job_for_file(
        &self,
        file_id: FileId,
        name: &str,
    ) -> Option<Arc<bsl_metadata::ScheduledJob>> {
        let (main_listing, chain_listings, bootstrapped) =
            self.metadata_listings_for_file(file_id)?;

        if !bootstrapped {
            use hir::ConfigsDatabase;
            return self
                .merged_visible_configuration(file_id)?
                .find_scheduled_job(name)
                .cloned()
                .map(Arc::new);
        }

        Self::substrate_listings(main_listing, &chain_listings)
            .into_iter()
            .find_map(|listing| metadata::resolve_scheduled_job(self, listing, name.to_string()))
    }

    pub fn scheduled_job_names_for_file(&self, file_id: FileId) -> Vec<String> {
        let Some((main_listing, chain_listings, bootstrapped)) =
            self.metadata_listings_for_file(file_id)
        else {
            return Vec::new();
        };

        if !bootstrapped {
            use hir::ConfigsDatabase;
            return self
                .merged_visible_configuration(file_id)
                .map(|config| {
                    config.scheduled_jobs().iter().map(|job| job.name().to_string()).collect()
                })
                .unwrap_or_default();
        }

        Self::dedup_names(
            Self::substrate_listings(main_listing, &chain_listings).into_iter().flat_map(
                |listing| {
                    listing
                        .scheduled_jobs(self)
                        .iter()
                        .map(|entry| entry.name.clone())
                        .collect::<Vec<_>>()
                },
            ),
        )
    }

    pub fn resolve_role_for_file(
        &self,
        file_id: FileId,
        name: &str,
    ) -> Option<Arc<bsl_metadata::Role>> {
        let (main_listing, chain_listings, bootstrapped) =
            self.metadata_listings_for_file(file_id)?;

        if !bootstrapped {
            use hir::ConfigsDatabase;
            return self
                .merged_visible_configuration(file_id)?
                .find_role(name)
                .cloned()
                .map(Arc::new);
        }

        Self::substrate_listings(main_listing, &chain_listings)
            .into_iter()
            .find_map(|listing| metadata::resolve_role(self, listing, name.to_string()))
    }

    pub fn role_names_for_file(&self, file_id: FileId) -> Vec<String> {
        let Some((main_listing, chain_listings, bootstrapped)) =
            self.metadata_listings_for_file(file_id)
        else {
            return Vec::new();
        };

        if !bootstrapped {
            use hir::ConfigsDatabase;
            return self
                .merged_visible_configuration(file_id)
                .map(|config| config.roles().iter().map(|role| role.name().to_string()).collect())
                .unwrap_or_default();
        }

        Self::dedup_names(
            Self::substrate_listings(main_listing, &chain_listings).into_iter().flat_map(
                |listing| {
                    listing.roles(self).iter().map(|entry| entry.name.clone()).collect::<Vec<_>>()
                },
            ),
        )
    }

    pub fn enumerate_roles_for_file(&self, file_id: FileId) -> Vec<Arc<bsl_metadata::Role>> {
        let paths = RootDatabaseImpl::all_config_paths(self);
        if !paths.is_empty() {
            let mut listings = Vec::with_capacity(paths.len());
            for (_, path) in &paths {
                let Some(listing) = self.metadata_listing(&path.to_string_lossy()) else {
                    listings.clear();
                    break;
                };
                listings.push(listing);
            }
            if !listings.is_empty() {
                let mut out = Vec::new();
                for listing in listings {
                    let names: Vec<String> =
                        listing.roles(self).iter().map(|entry| entry.name.clone()).collect();
                    for name in names {
                        if let Some(role) = metadata::resolve_role(self, listing, name) {
                            out.push(role);
                        }
                    }
                }
                return out;
            }
        }

        // With no configured roots (single-file mode) the inventory is empty;
        // fall back to the file's own discovered configuration like the per-file
        // resolvers do.
        let inventory = RootDatabase::all_configurations_inventory(self);
        let configs: Vec<Arc<bsl_metadata::Configuration>> = if inventory.is_empty() {
            self.get_configuration(file_id).into_iter().collect()
        } else {
            inventory.into_iter().map(|(_, config)| config).collect()
        };
        configs
            .into_iter()
            .flat_map(|config| config.roles().iter().cloned().map(Arc::new).collect::<Vec<_>>())
            .collect()
    }

    /// Resolve the subsystem `name` visible to `file_id` at per-subsystem Salsa
    /// granularity. The subsystem counterpart of
    /// [`resolve_scheduled_job_for_file`]; the bootstrapped path composes the main
    /// listing with the file's own extension listing, merging a same-name
    /// extension into the base via [`bsl_metadata::Subsystem::merge_from`] and
    /// resolving an extension-only subsystem from the extension listing. When the
    /// substrate is not bootstrapped, falls back to the merged whole-config
    /// subsystem lookup.
    pub fn resolve_subsystem_for_file(
        &self,
        file_id: FileId,
        name: &str,
    ) -> Option<Arc<bsl_metadata::Subsystem>> {
        let (main_listing, chain_listings, bootstrapped) =
            self.metadata_listings_for_file(file_id)?;

        if !bootstrapped {
            use hir::ConfigsDatabase;
            return self
                .merged_visible_configuration(file_id)?
                .subsystems()
                .iter()
                .find(|s| s.name().fold_lower() == name.fold_lower())
                .cloned()
                .map(Arc::new);
        }

        let resolve_in = |listing: Option<metadata::MetadataListingInput>| {
            listing.and_then(|l| metadata::resolve_subsystem(self, l, name.to_string()))
        };
        let mut hits = std::iter::once(resolve_in(main_listing))
            .chain(chain_listings.into_iter().map(resolve_in))
            .flatten();
        let first = hits.next()?;
        let mut merged: Option<bsl_metadata::Subsystem> = None;
        for overlay in hits {
            merged.get_or_insert_with(|| (*first).clone()).merge_from(&overlay);
        }
        Some(merged.map(Arc::new).unwrap_or(first))
    }

    pub fn subsystem_names_for_file(&self, file_id: FileId) -> Vec<String> {
        let Some((main_listing, chain_listings, bootstrapped)) =
            self.metadata_listings_for_file(file_id)
        else {
            return Vec::new();
        };

        if !bootstrapped {
            use hir::ConfigsDatabase;
            return self
                .merged_visible_configuration(file_id)
                .map(|config| {
                    config.subsystems().iter().map(|sub| sub.name().to_string()).collect()
                })
                .unwrap_or_default();
        }

        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for listing in std::iter::once(main_listing).chain(chain_listings).flatten() {
            for entry in listing.subsystems(self).iter() {
                let name = entry.name.clone();
                if seen.insert(name.fold_lower()) {
                    out.push(name);
                }
            }
        }
        out
    }

    /// Explicit project/config enumeration for graph-style consumers that need
    /// every listed subsystem, not just a single hot lookup. The subsystem
    /// counterpart of [`enumerate_roles_for_file`]: prefers all configured
    /// listings when all are bootstrapped, merging same-name subsystems
    /// deterministically (base first, then extension order); falls back to
    /// [`RootDatabase::all_configurations_inventory`] only behind this enumeration API.
    pub fn enumerate_subsystems_for_file(
        &self,
        file_id: FileId,
    ) -> Vec<Arc<bsl_metadata::Subsystem>> {
        let paths = RootDatabaseImpl::all_config_paths(self);
        if !paths.is_empty() {
            let mut listings = Vec::with_capacity(paths.len());
            for (_, path) in &paths {
                let Some(listing) = self.metadata_listing(&path.to_string_lossy()) else {
                    listings.clear();
                    break;
                };
                listings.push(listing);
            }
            if !listings.is_empty() {
                let mut acc: std::collections::HashMap<String, Arc<bsl_metadata::Subsystem>> =
                    std::collections::HashMap::new();
                let mut order: Vec<String> = Vec::new();
                for listing in listings {
                    let entries: Vec<vfs::FileId> =
                        listing.subsystems(self).iter().map(|entry| entry.main).collect();
                    for main in entries {
                        let file = metadata::SubsystemFile::new(self, main);
                        if let Some(sub) = metadata::parse_subsystem_query(self, file) {
                            let key = sub.address().fold_lower();
                            match acc.get_mut(&key) {
                                Some(existing) => {
                                    let mut merged = (**existing).clone();
                                    merged.merge_from(&sub);
                                    *existing = Arc::new(merged);
                                }
                                None => {
                                    order.push(key.clone());
                                    acc.insert(key, sub);
                                }
                            }
                        }
                    }
                }
                return order.into_iter().filter_map(|key| acc.remove(&key)).collect();
            }
        }

        // With no configured roots (single-file mode) the inventory is empty;
        // fall back to the file's own discovered configuration like the per-file
        // resolvers do.
        let inventory = RootDatabase::all_configurations_inventory(self);
        let configs: Vec<Arc<bsl_metadata::Configuration>> = if inventory.is_empty() {
            self.get_configuration(file_id).into_iter().collect()
        } else {
            inventory.into_iter().map(|(_, config)| config).collect()
        };
        configs
            .into_iter()
            .flat_map(|config| {
                config.subsystems().iter().cloned().map(Arc::new).collect::<Vec<_>>()
            })
            .collect()
    }
}
