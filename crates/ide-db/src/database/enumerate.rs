use std::path::PathBuf;
use std::sync::Arc;

use base_db::{SourceDatabase, SourceRootId};
use vfs::FileId;

use super::{metadata, vfs_helpers, RootDatabase, RootDatabaseImpl};
use crate::metadata::MetadataDb;
use crate::VisibleRoots;

impl RootDatabaseImpl {
    fn enumerate_across_roots<T>(
        &self,
        file_id: FileId,
        from_listing: impl Fn(metadata::MetadataListingInput) -> Vec<Arc<T>>,
        from_config: impl Fn(&bsl_metadata::Configuration) -> Vec<Arc<T>>,
    ) -> Vec<(Option<usize>, Arc<T>)> {
        let snapshot = RootDatabaseImpl::workspace_configs_snapshot(self);
        if !snapshot.paths.is_empty() {
            let mut listings = Vec::with_capacity(snapshot.paths.len());
            for (idx, (_, path)) in snapshot.paths.iter().enumerate() {
                let Some(listing) = self.metadata_listing(&path.to_string_lossy()) else {
                    listings.clear();
                    break;
                };
                listings.push((idx, listing));
            }
            if !listings.is_empty() {
                return listings
                    .into_iter()
                    .flat_map(|(idx, listing)| {
                        from_listing(listing).into_iter().map(move |v| (Some(idx), v))
                    })
                    .collect();
            }
            return snapshot
                .inventory_order()
                .flat_map(|idx| {
                    let (_, path) = &snapshot.paths[idx];
                    let path_input = metadata::intern_configuration_path(
                        self,
                        &path.to_string_lossy(),
                        self.config_root_revision_for_path(path),
                    );
                    let config = self.load_configuration(path_input);
                    from_config(&config).into_iter().map(move |v| (Some(idx), v))
                })
                .collect();
        }
        self.get_configuration(file_id)
            .into_iter()
            .flat_map(|c| from_config(&c).into_iter().map(|v| (None, v)))
            .collect()
    }

    pub fn enumerate_event_subscriptions_for_file(
        &self,
        file_id: FileId,
    ) -> Vec<Arc<bsl_metadata::EventSubscription>> {
        self.enumerate_event_subscriptions_with_root_for_file(file_id)
            .into_iter()
            .map(|(_, s)| s)
            .collect()
    }

    pub fn enumerate_event_subscriptions_with_root_for_file(
        &self,
        file_id: FileId,
    ) -> Vec<(Option<usize>, Arc<bsl_metadata::EventSubscription>)> {
        self.enumerate_across_roots(
            file_id,
            |listing| {
                let names: Vec<String> =
                    listing.event_subscriptions(self).iter().map(|e| e.name.clone()).collect();
                names
                    .into_iter()
                    .filter_map(|name| metadata::resolve_event_subscription(self, listing, name))
                    .collect()
            },
            |config| config.event_subscriptions().iter().cloned().map(Arc::new).collect(),
        )
    }

    pub fn enumerate_scheduled_jobs_for_file(
        &self,
        file_id: FileId,
    ) -> Vec<Arc<bsl_metadata::ScheduledJob>> {
        self.enumerate_scheduled_jobs_with_root_for_file(file_id)
            .into_iter()
            .map(|(_, j)| j)
            .collect()
    }

    pub fn enumerate_scheduled_jobs_with_root_for_file(
        &self,
        file_id: FileId,
    ) -> Vec<(Option<usize>, Arc<bsl_metadata::ScheduledJob>)> {
        self.enumerate_across_roots(
            file_id,
            |listing| {
                let names: Vec<String> =
                    listing.scheduled_jobs(self).iter().map(|e| e.name.clone()).collect();
                names
                    .into_iter()
                    .filter_map(|name| metadata::resolve_scheduled_job(self, listing, name))
                    .collect()
            },
            |config| config.scheduled_jobs().iter().cloned().map(Arc::new).collect(),
        )
    }

    /// Compute the exact visible root chain (`main` + `dependsOn` closure + own extension)
    /// for a registered root identified by its index in `workspace_configs_snapshot().paths`,
    /// distinguishing legacy extensions that share the same directory basename.
    fn visible_roots_for_root_index(&self, root_index: Option<usize>) -> Option<VisibleRoots> {
        let snapshot = RootDatabaseImpl::workspace_configs_snapshot(self);
        let idx = root_index?;
        let (label, _) = snapshot.paths.get(idx)?;
        let own = label.is_some().then_some(idx);
        let main = own.and_then(|i| snapshot.external_owner(i)).map_or_else(
            || snapshot.paths.iter().find_map(|(l, p)| l.is_none().then(|| p.clone())),
            |owner| owner.compilation_root().map(|r| r.path.clone()),
        );
        let chain = own
            .map(|own_idx| {
                let entry = |i: usize| {
                    let (l, p) = &snapshot.paths[i];
                    (l.clone().unwrap_or_default(), p.clone())
                };
                let mut chain: Vec<(String, PathBuf)> =
                    snapshot.closures[own_idx].iter().map(|&dep| entry(dep)).collect();
                chain.push(entry(own_idx));
                chain
            })
            .unwrap_or_default();
        Some(VisibleRoots { main, chain })
    }

    /// Resolve common-module body files visible from `root_index`, ordered base-first.
    pub fn resolve_common_module_files_for_root(
        &self,
        representative: FileId,
        root_index: Option<usize>,
        name: &str,
    ) -> hir::CommonModuleBodies {
        let mut out = hir::CommonModuleBodies::default();
        let Some(roots) = self.visible_roots_for_root_index(root_index) else {
            if let Some(file_path) = vfs_helpers::get_file_path(self, representative) {
                if let Some(root) = vfs_helpers::find_configuration_root(self, &file_path) {
                    self.collect_common_module_body_in_root(&root, name, &mut out);
                }
            }
            return out;
        };

        let ordered_roots: Vec<&std::path::Path> = roots
            .main
            .as_deref()
            .into_iter()
            .chain(roots.chain.iter().map(|(_, p)| p.as_path()))
            .collect();
        let listings: Vec<Option<metadata::MetadataListingInput>> =
            ordered_roots.iter().map(|p| self.metadata_listing(&p.to_string_lossy())).collect();
        if !listings.is_empty() && listings.iter().all(Option::is_some) {
            for listing in listings.into_iter().flatten() {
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

        for root in ordered_roots {
            self.collect_common_module_body_in_root(root, name, &mut out);
        }
        out
    }

    fn collect_common_module_body_in_root(
        &self,
        root: &std::path::Path,
        name: &str,
        out: &mut hir::CommonModuleBodies,
    ) {
        use bsl_metadata::traits::Module;
        let path_input = metadata::intern_configuration_path(
            self,
            &root.to_string_lossy(),
            self.config_root_revision_for_path(root),
        );
        let config = self.load_configuration(path_input);
        let Some(module) = config.find_common_module(name) else { return };
        let body = module.uri().and_then(|uri| {
            let vfs_path = vfs::VfsPath::new(root.join(uri).to_string_lossy().into_owned());
            self.resolve_vfs_path(SourceRootId(0), &vfs_path)
        });
        if let Some(fid) = body {
            out.push(fid, self.file_is_unread(fid));
        } else {
            out.mark_missing_expected_body();
        }
    }
}
