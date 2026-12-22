use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use anyhow::{anyhow, Result};
use lsp_types::Url;
use project_model::Project;
use vfs::{loader, FileId, VfsPath};

use crate::global_state::GlobalState;

/// A file the VFS holds, by id and path.
type VfsEntry = (FileId, VfsPath);

fn compute_root_layout_signature(
    workspace_root: Option<&Path>,
    project: &Project,
) -> Vec<(PathBuf, Option<bsl_metadata::SourceFormat>, bool, Option<bool>)> {
    const DESCRIPTOR_SCAN_CAP: u64 = 8 * 1024 * 1024;
    let scoped = bsl_metadata::ScopedFs::new(project.source_exclusions());
    let mut roots = project.source_roots();
    roots.extend(project.semantic_dependency_roots());
    // Also track the raw configured root (before 1-step EDT `src/` normalization)
    // and workspace root so a newly added direct `Configuration.xml` above `src/`
    // flips the signature and triggers a live project reload.
    if let Some(raw) = project.config.configuration_root.as_deref() {
        let raw_path = project.root.join(raw);
        if !roots.iter().any(|r| r == &raw_path) {
            roots.push(raw_path);
        }
    } else if let Some(ws) = workspace_root {
        if !roots.iter().any(|r| r == ws) {
            roots.push(ws.to_path_buf());
        }
    }
    if project.configuration_path().is_none() {
        if let Some(ws) = workspace_root {
            if !roots.iter().any(|r| r == ws) {
                roots.push(ws.to_path_buf());
            }
            if let Some((resolved, _)) =
                bsl_metadata::source_layout::resolve_explicit_configuration_root(ws, &scoped)
            {
                if !roots.iter().any(|r| r == &resolved) {
                    roots.push(resolved);
                }
            }
        }
        if let Some(discovered) = project.rediscover_configuration_path() {
            if !roots.iter().any(|r| r == &discovered) {
                roots.push(discovered);
            }
        }
    }
    for ext in project.rediscover_extension_paths() {
        if !roots.iter().any(|r| r == &ext) {
            roots.push(ext);
        }
    }
    roots
        .into_iter()
        .map(|root| {
            let fmt = bsl_metadata::source_layout::configuration_descriptor_in(&root, &scoped)
                .map(|d| d.format);
            let both = bsl_metadata::source_layout::has_both_root_markers_in(&root, &scoped);
            let is_ext = bsl_metadata::source_layout::read_descriptor_settings_in(
                &root,
                &scoped,
                DESCRIPTOR_SCAN_CAP,
            )
            .map(|s| s.is_extension);
            (root, fmt, both, is_ext)
        })
        .collect()
}

/// Adapts the LSP server's `parking_lot`-locked VFS to the lock-neutral
/// [`ide_host_core::VfsWrite`] the shared metadata policy expects, keeping the lock
/// flavour out of `ide-host-core` (the MCP server locks its VFS differently).
struct LspVfs<'a>(&'a std::sync::Arc<parking_lot::RwLock<vfs::Vfs>>);

impl ide_host_core::VfsWrite for LspVfs<'_> {
    fn with_write<R>(&self, f: impl FnOnce(&mut vfs::Vfs) -> R) -> R {
        let mut guard = self.0.write();
        f(&mut guard)
    }
}

/// What a [`GlobalState::process_changes`] batch did, so the caller can decide
/// whether already-open documents need re-analysis and re-publishing.
#[derive(Debug, Default, Clone, Copy)]
pub struct ChangeOutcome {
    /// A project config file (`bsl-analyzer.toml` / `.json`) changed, triggering
    /// a full project reload.
    pub config_file_changed: bool,
    pub diagnostics_baseline_changed: bool,
    /// A change was applied that can affect the analysis of *other* documents — a
    /// metadata XML edit or any `.bsl` source content (add / modify / delete). Open
    /// documents must be re-analyzed even though their own buffers did not change
    /// (e.g. files pulled in by `git pull` while editing).
    pub affects_open_documents: bool,
}

impl GlobalState {
    pub(crate) fn adopt_shared_project(&mut self, root: PathBuf, project: Project) {
        let previous = self.project.clone();
        let previous_notices: Vec<_> = previous
            .as_ref()
            .into_iter()
            .flat_map(|old| [old.standalone_extension_notice(), old.standalone_external_notice()])
            .flatten()
            .collect();
        for notice in [project.standalone_extension_notice(), project.standalone_external_notice()]
            .into_iter()
            .flatten()
        {
            if !previous_notices.contains(&notice) {
                self.show_warning_message(notice);
            }
        }
        let previous_legacy_warning =
            previous.as_ref().and_then(Project::legacy_extension_scope_warning);
        if let Some(warning) = project.legacy_extension_scope_warning() {
            if previous_legacy_warning.as_deref() != Some(warning.as_str()) {
                self.show_warning_message(format!("bsl-analyzer: {warning}"));
            }
        }

        let baseline_config_changed = previous
            .as_ref()
            .is_none_or(|old| old.diagnostics_baseline() != project.diagnostics_baseline());
        if baseline_config_changed || self.diagnostics_baseline.moved_since_load(&project) {
            let snapshot = previous.as_ref().map_or_else(
                || ide_host_core::diagnostics_baseline::DiagnosticsBaselineSnapshot::load(&project),
                |_| {
                    ide_host_core::diagnostics_baseline::DiagnosticsBaselineSnapshot::load_reusing(
                        &project,
                        &self.diagnostics_baseline,
                    )
                },
            );
            self.install_diagnostics_baseline_confirming(snapshot, None);
        }

        let previous_diff_base =
            previous.as_ref().and_then(|old| old.config.analysis.diff_base.as_ref());
        let diff_base_changed = previous_diff_base != project.config.analysis.diff_base.as_ref();

        let roots = project.source_roots();
        let exclusions = Arc::new(project.source_exclusions().respelled_under(&roots));
        self.colliding_edt_filter = Arc::new(
            project_model::source_set::CollidingEdtFilter::new_in_scope(&roots, &exclusions),
        );
        self.source_exclusions = exclusions;
        self.workspace_root = Some(root);
        self.project = Some(project);
        self.project_rejected = false;
        if self.project_roots_paused() {
            self.root_layout_signature.clear();
        } else if let Some(project) = self.project.as_ref() {
            self.root_layout_signature =
                compute_root_layout_signature(self.workspace_root.as_deref(), project);
        }
        self.apply_view_configs_or_defer();
        if diff_base_changed {
            self.request_scope_rebuild();
            self.maybe_spawn_scope_build();
        }
        self.warn_author_filter_unsupported();
    }

    pub fn init_empty_source_root(&mut self) {
        use base_db::{SourceDatabase, SourceRoot, SourceRootId};

        let db = self.analysis_host.raw_database_mut();
        let source_root_id = SourceRootId(0);

        let file_set = vfs::file_set::FileSet::new();
        let source_root = SourceRoot::new_local(file_set);

        db.set_source_root(source_root_id, source_root);

        tracing::debug!("initialized empty SourceRoot(0) before event loop");
    }

    /// On an invalid project (unparseable config, invalid extension topology)
    /// the state is left untouched: the initial load then has no workspace at
    /// all, and a live reload keeps serving the last valid project. The caller
    /// surfaces the error to the client.
    /// Whether any root this workspace reads sources from is covered by a source pause now.
    pub(crate) fn project_roots_paused(&self) -> bool {
        if self.workspace_root.as_deref().is_some_and(stdx::read_gate::is_paused_tree) {
            return true;
        }
        if self.config_extends_paths.iter().any(|path| stdx::read_gate::is_paused_tree(path)) {
            return true;
        }
        let Some(project) = self.project.as_ref() else { return false };
        project.source_roots().iter().any(|path| stdx::read_gate::is_paused_tree(path))
            || project
                .extension_paths()
                .iter()
                .any(|(_, path)| stdx::read_gate::is_paused_tree(path))
            || project
                .external_paths()
                .iter()
                .any(|(_, path)| stdx::read_gate::is_paused_tree(path))
            || project
                .semantic_dependency_roots()
                .iter()
                .any(|path| stdx::read_gate::is_paused_tree(path))
            || project.configuration_path().is_some_and(stdx::read_gate::is_paused_tree)
    }

    /// A config reload would block on a paused root, existing parent, or a parent
    /// newly named by an edit to the workspace config.
    pub(crate) fn config_reload_paused(&self) -> bool {
        self.project_roots_paused()
            || self
                .workspace_root
                .as_deref()
                .is_some_and(project_model::workspace_config_extends_paused)
            || self.workspace_root.as_deref().is_some_and(stdx::read_gate::is_paused_tree)
    }

    /// Re-apply diagnostics/features configuration unless a source pause covers the roots;
    /// in that case defer to the event loop so the main thread never waits out the pause.
    pub(crate) fn apply_view_configs_or_defer(&mut self) {
        if self.project_roots_paused() {
            self.pending_paused_view_config = true;
        } else {
            self.update_diagnostics_config();
            self.update_features_config();
        }
    }

    pub fn set_workspace_root(&mut self, root: PathBuf) -> Result<(), project_model::ProjectError> {
        let start = Instant::now();
        tracing::info!(?root, "setting workspace root");
        // The documented pause signal lives at the workspace root, whatever nested source
        // roots the loader scans; cover it before the first project read, and wait for a
        // pause already in force before snapshotting project topology (existence checks
        // during discovery do not go through a gated file read themselves).
        stdx::read_gate::register(&root);
        stdx::read_gate::wait_until_open(&root, &|| false);

        let project = match project_model::Project::new(&root) {
            Ok(project) => project,
            Err(e) => {
                tracing::error!(error = %e, "invalid project; workspace root not set");
                if self.project.is_none() {
                    self.project_rejected = true;
                }
                // The edit that broke a live reload may name a parent that is missing
                // or broken: watch it, so that its repair brings the project back.
                if self.workspace_root.as_deref() == Some(root.as_path())
                    && project_model::workspace_config_extends_paths(&root)
                        != self.config_extends_paths
                {
                    self.configure_loader();
                }
                return Err(e);
            }
        };
        project.warn_about_external_discovery_rejections();

        for notice in [project.standalone_extension_notice(), project.standalone_external_notice()]
            .into_iter()
            .flatten()
        {
            self.show_warning_message(notice);
        }
        let legacy_scope_warning = project.legacy_extension_scope_warning();

        self.supersede_call_hierarchy_index(base_db::SourceRootId(0));

        let source_path = project.source_path().to_path_buf();
        let extensions: Vec<(String, PathBuf)> = project.extension_paths().to_vec();

        tracing::info!(
            ?source_path,
            extensions = extensions.len(),
            configuration_found = project.configuration_path().is_some(),
            "loaded project, scanning source path"
        );

        let configs_snapshot = ide_db::metadata::WorkspaceConfigsSnapshot::from_project(&project);
        let diagnostics_baseline =
            ide_host_core::diagnostics_baseline::DiagnosticsBaselineSnapshot::load(&project);
        let roots = project.source_roots();
        let exclusions = Arc::new(project.source_exclusions().respelled_under(&roots));
        self.colliding_edt_filter = Arc::new(
            project_model::source_set::CollidingEdtFilter::new_in_scope(&roots, &exclusions),
        );
        self.source_exclusions = exclusions;
        self.root_layout_signature = compute_root_layout_signature(Some(&root), &project);
        self.workspace_root = Some(root.clone());
        self.project = Some(project);
        self.install_diagnostics_baseline(diagnostics_baseline);

        {
            self.analysis_host.request_cancellation();
            let db = self.analysis_host.raw_database_mut();
            db.set_workspace_configs_snapshot(configs_snapshot);
            // Close the whole-config loader gate for the INITIAL load only: the
            // vfs_done finalize reopens it before the metadata bootstrap and
            // warm-up. A live reload (config file edit) must not degrade
            // metadata resolution for already-running analysis.
            if !self.vfs_done {
                db.set_workspace_load_complete(false);
            }
        }

        if let Some(warning) = legacy_scope_warning {
            self.show_warning_message(format!("bsl-analyzer: {warning}"));
        }

        self.update_diagnostics_config();
        self.update_features_config();
        // `[analysis].diff_base` may have (dis)appeared with the (re)loaded
        // config: rebuild the vendor-diff scope in the background.
        self.request_scope_rebuild();
        self.maybe_spawn_scope_build();
        self.warn_author_filter_unsupported();

        self.configure_loader();

        tracing::info!(
            elapsed_ms = start.elapsed().as_millis() as u64,
            "set_workspace_root complete (loader running async)",
        );
        Ok(())
    }

    fn configure_loader(&mut self) {
        let (Some(root), Some(project)) = (&self.workspace_root, &self.project) else { return };
        self.vfs_progress_config_version += 1;
        // A config file inside an excluded directory is not watched either — with
        // `exclude = ["."]` that is the project's own config. It is still reloaded on a
        // delivered didSave, which does not go through the loader.
        // Parents named by `extends` are watched by exact path, typically outside the
        // workspace; one inside an excluded directory is skipped like the config itself.
        self.config_extends_paths = project_model::workspace_config_extends_paths(root);
        let mut config_files: Vec<_> = project_model::PROJECT_INPUT_FILE_NAMES
            .iter()
            .map(|name| root.join(name))
            .chain(self.config_extends_paths.iter().cloned())
            .filter(|path| !self.source_exclusions.is_excluded_resolved(path))
            .map(paths::AbsPathBuf::assert_utf8)
            .collect();
        // When an EDT layout normalized 1-step into `<raw>/src`, `<raw>` is not in
        // `project.source_roots()`; watch `<raw>/Configuration.xml` explicitly so
        // creating a direct Designer root above `src/` triggers a live project reload.
        let raw_root = project
            .config
            .configuration_root
            .as_deref()
            .map(|raw| project.root.join(raw))
            .unwrap_or_else(|| root.clone());
        let source_roots = project.source_roots();
        if !source_roots.iter().any(|r| raw_root.starts_with(r)) {
            let direct_designer =
                raw_root.join(bsl_conventions::ConventionalName::ConfigurationXml.canonical());
            if !self.source_exclusions.is_excluded_resolved(&direct_designer) {
                config_files.push(paths::AbsPathBuf::assert_utf8(direct_designer));
            }
        }
        config_files.sort();
        config_files.dedup();
        let baseline_files = self.baseline_watch_files();

        let include =
            project.source_roots().into_iter().map(paths::AbsPathBuf::assert_utf8).collect();
        for (name, path) in project.extension_paths() {
            tracing::info!(name, path = %path.display(), "adding extension to VFS scan");
        }
        let mut load = vec![loader::Entry::Directories(loader::Directories {
            extensions: project_model::SOURCE_EXTENSIONS.iter().map(|s| (*s).to_string()).collect(),
            include,
            exclude: vec![
                paths::AbsPathBuf::assert_utf8(root.join(".git")),
                paths::AbsPathBuf::assert_utf8(root.join("build")),
                paths::AbsPathBuf::assert_utf8(root.join(".vscode")),
            ],
            hard_exclude: stdx::path_exclusion::ExcludedPaths::clone(&self.source_exclusions),
            rules: vec![loader::FileRule {
                extensions: project_model::METADATA_WATCHED_EXTENSIONS
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect(),
                load_mode: loader::LoadMode::WatchOnly,
            }],
        })];
        let mut watch = vec![0];
        let dependencies = project.semantic_dependency_roots();
        if !dependencies.is_empty() {
            load.push(loader::Entry::Directories(loader::Directories {
                extensions: Vec::new(),
                include: dependencies.into_iter().map(paths::AbsPathBuf::assert_utf8).collect(),
                exclude: Vec::new(),
                hard_exclude: stdx::path_exclusion::ExcludedPaths::clone(&self.source_exclusions),
                rules: vec![loader::FileRule {
                    extensions: project_model::SOURCE_EXTENSIONS
                        .iter()
                        .chain(project_model::METADATA_WATCHED_EXTENSIONS)
                        .map(|extension| (*extension).to_string())
                        .collect(),
                    load_mode: loader::LoadMode::WatchOnly,
                }],
            }));
            watch.push(load.len() - 1);
        }
        if !config_files.is_empty() {
            load.push(loader::Entry::Files(config_files));
            watch.push(load.len() - 1);
        }
        if !baseline_files.is_empty() {
            load.push(loader::Entry::WatchOnlyFiles(baseline_files));
            watch.push(load.len() - 1);
        }
        self.loader.set_config(loader::Config {
            load,
            watch,
            version: self.vfs_progress_config_version,
        });
    }

    /// The exact baseline files the loader observes.
    ///
    /// Object names are derived from their content, so this list changes with every
    /// baseline write. A full configuration carries it as a `WatchOnlyFiles` entry; a
    /// later change goes to the loader through `set_watch_only_files`, which does not
    /// rescan the workspace. Narrowing the watch to stable paths was tried and
    /// reverted: watching the manifest alone hides a corrupted enabled object, and
    /// watching the object directories makes edits to dormant partitions visible to
    /// the editor. Both properties are asserted by tests.
    fn baseline_watch_files(&self) -> Vec<paths::AbsPathBuf> {
        let mut files: Vec<_> = self
            .diagnostics_baseline
            .observation_paths()
            .into_iter()
            .filter(|path| !self.source_exclusions.is_excluded_resolved(path))
            .map(paths::AbsPathBuf::assert_utf8)
            .collect();
        files.sort();
        files.dedup();
        files
    }

    pub fn process_changes(&mut self, suppress_metadata_bump: bool) -> ChangeOutcome {
        let start = Instant::now();
        let take_start = Instant::now();
        let changed_files = self.vfs.write().take_changes();
        let vfs_take_elapsed_ms = take_start.elapsed().as_millis() as u64;
        let touched: rustc_hash::FxHashSet<vfs::FileId> =
            changed_files.iter().map(|file| file.file_id).collect();
        self.flush_pending_closed_rekeys(&touched);
        if changed_files.is_empty() {
            tracing::debug!(vfs_take_elapsed_ms, "process_changes: no VFS changes");
            return ChangeOutcome::default();
        }

        let file_count = changed_files.len();
        tracing::info!(file_count, vfs_take_elapsed_ms, "processing VFS changes");

        self.analysis_host.request_cancellation();

        let diagnostics_baseline_paths = self.diagnostics_baseline.observation_paths();
        let colliding_edt = self.colliding_edt_filter();
        let client_named_excluded = self.client_named_excluded_paths();

        let db = self.analysis_host.raw_database_mut();
        let source_root_id = base_db::SourceRootId(0);

        let mut source_changes = Vec::with_capacity(file_count);
        let mut config_file_changed = false;
        let mut diagnostics_baseline_changed = false;
        let mut call_hierarchy_body_edits = Vec::new();
        let mut call_hierarchy_structural_file_ids = Vec::new();
        let mut call_hierarchy_structural_change = false;
        let mut changed_metadata_paths: Vec<std::path::PathBuf> = Vec::new();
        let mut configuration_xml_changed = false;
        // Substrate-listed module bodies (common modules and HTTP/Web/Integration
        // services) that were added or removed (not merely edited): their per-MDO
        // listing `module_file` entry must be rebuilt.
        let mut changed_listed_bodies: Vec<(FileId, std::path::PathBuf)> = Vec::new();

        for file in changed_files {
            // Capture the change kind before `file.change` is consumed below; only an
            // add or remove (not a content edit) can change a common module's
            // `module_file` listing entry.
            let change_is_structural =
                matches!(file.change, vfs::Change::Create(..) | vfs::Change::Delete);
            let text = match file.change {
                vfs::Change::Create(content, _) | vfs::Change::Modify(content, _) => Some(content),
                vfs::Change::Delete => None,
            };

            let is_diagnostics_baseline = {
                let vfs = self.vfs.read();
                diagnostics_baseline_paths
                    .iter()
                    .any(|path| path == vfs.file_path(file.file_id).as_path())
            };
            if is_diagnostics_baseline {
                diagnostics_baseline_changed = true;
                continue;
            }

            let (path, is_bsl_path, is_colliding_bsl) = {
                let vfs = self.vfs.read();
                let path = vfs.file_path(file.file_id);
                let path_path = path.as_path();
                let file_name = path_path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if project_model::is_project_input_file_name(file_name)
                    || self.config_extends_paths.iter().any(|parent| parent == path_path)
                {
                    tracing::info!(path = %path_path.display(), "config file changed");
                    // Whether this is structural is decided after the reload
                    // attempt below: only a successful reload changes the
                    // effective project.
                    config_file_changed = true;
                }
                if project_model::is_metadata_path(path_path) {
                    tracing::info!(path = %path_path.display(), "metadata XML file changed");
                    changed_metadata_paths.push(path_path.to_path_buf());
                    call_hierarchy_structural_change = true;
                }
                let raw_bsl = project_model::is_bsl_source_path(path_path);
                let is_colliding = raw_bsl
                    && colliding_edt.is_colliding_resolved(path_path)
                    && !client_named_excluded.contains(path_path);
                let is_bsl = raw_bsl && !is_colliding;
                if change_is_structural
                    && is_bsl
                    && project_model::is_substrate_listed_body_path(path_path)
                {
                    changed_listed_bodies.push((file.file_id, path_path.to_path_buf()));
                }
                (path.clone(), is_bsl, is_colliding)
            };

            if is_colliding_bsl {
                if text.is_none() {
                    source_changes
                        .push(ide_host_core::SourceBatchChange::Remove { file_id: file.file_id });
                }
                continue;
            }

            if is_bsl_path {
                if change_is_structural {
                    call_hierarchy_structural_file_ids.push(file.file_id);
                } else if text.is_some() {
                    call_hierarchy_body_edits.push(file.file_id);
                }
            }

            if is_bsl_path && text.is_none() {
                // `Deleted` rather than `Unreadable`: the VFS reports both as
                // absent text, and the batch removes the file from every consumer's
                // reach before publishing the updated root.
                source_changes
                    .push(ide_host_core::SourceBatchChange::Remove { file_id: file.file_id });
                continue;
            }

            if let Some(text) = text {
                let source = if is_bsl_path {
                    // Open editor buffers are the source of truth for unsaved
                    // content, so they stay a resident overlay. Closed files are
                    // recorded by content revision only and re-read from disk on
                    // demand (LRU-evictable), so a whole workspace's closed-file
                    // text is not pinned in memory. Open-ness is keyed by `FileId`
                    // (resolved at didOpen) to avoid URL-encoding misclassification.
                    let is_open = self.open_files.contains(&file.file_id);
                    tracing::debug!(
                        file_id = file.file_id.0,
                        text_len = text.len(),
                        is_open,
                        "process_changes: file text"
                    );
                    if is_open {
                        Some(ide_host_core::BatchTextSource::Overlay(text))
                    } else {
                        Some(ide_host_core::BatchTextSource::Disk(text))
                    }
                } else {
                    None
                };
                source_changes.push(ide_host_core::SourceBatchChange::Upsert {
                    file_id: file.file_id,
                    path,
                    source,
                });
            }
        }

        let source_effects = ide_host_core::apply_source_batch(db, source_root_id, source_changes);
        // LSP already captured its metadata paths; release the unused common path copies before reload.
        drop(source_effects.affected_paths);
        let changed_file_ids = &source_effects.changed_file_ids;
        let changed_file_id_set = (changed_file_ids.len() > 1)
            .then(|| changed_file_ids.iter().copied().collect::<rustc_hash::FxHashSet<_>>());
        let has_source_change = |file_id: &FileId| {
            changed_file_id_set
                .as_ref()
                .map_or_else(|| changed_file_ids.contains(file_id), |set| set.contains(file_id))
        };
        let bsl_source_changed = source_effects.bsl_source_changed;
        call_hierarchy_body_edits.retain(has_source_change);
        call_hierarchy_structural_change |=
            call_hierarchy_structural_file_ids.iter().any(has_source_change);
        changed_listed_bodies.retain(|(file_id, _)| has_source_change(file_id));

        if config_file_changed {
            if suppress_metadata_bump {
                tracing::debug!("suppressing project reload during initial sync");
            } else if self.config_reload_paused() {
                self.pending_paused_config_reload = true;
                config_file_changed = false;
            } else if self.reload_project_config() {
                call_hierarchy_structural_change = true;
            } else {
                // The edit produced an invalid config: the last-good project
                // stays in effect, so nothing downstream (call-hierarchy
                // index, batch diagnostics) may be torn down over it.
                config_file_changed = false;
            }
        }

        if diagnostics_baseline_changed && !suppress_metadata_bump {
            diagnostics_baseline_changed = self.reload_diagnostics_baseline();
        }

        if !changed_metadata_paths.is_empty() {
            if suppress_metadata_bump {
                tracing::debug!("suppressing metadata revision bump during initial sync");
            } else {
                let db = self.analysis_host.raw_database_mut();
                for path in &changed_metadata_paths {
                    tracing::info!(path = %path.display(), "bumping config revision after XML change");
                    db.bump_config_for_path(path);
                }
                // The compatibility mode, the ordinary-form setting and the default
                // run mode are read from the main configuration's `Configuration.xml`,
                // not derived from the metadata revision.
                configuration_xml_changed = changed_metadata_paths.iter().any(|path| {
                    bsl_metadata::source_layout::is_configuration_descriptor_path(path)
                        || bsl_metadata::source_layout::is_vendor_support_path(path)
                });
                if configuration_xml_changed {
                    if self.config_reload_paused() {
                        self.pending_paused_config_reload = true;
                        configuration_xml_changed = false;
                    } else if self.root_layout_signature_changed() {
                        if self.reload_project_config() {
                            config_file_changed = true;
                            call_hierarchy_structural_change = true;
                        }
                        configuration_xml_changed = false;
                    } else {
                        self.apply_configuration_xml_settings();
                        // The support map is not a watched file: it is re-read here, with
                        // the root, and on a project-config reload.
                        crate::features_state::apply_vendor_support_to_db(
                            self.analysis_host.raw_database_mut(),
                            self.project.as_ref(),
                        );
                    }
                }
            }
        }
        if configuration_xml_changed {
            self.rederive_diagnostics_ordinary_app_support();
        }

        // A listed module body `.bsl` add/remove (common module or service) changes its
        // per-MDO listing's `module_file` reverse-index entry, but the body is ordinary
        // source — it never flows through the metadata-XML refresh path. Re-discover
        // the owning roots so the reverse index reflects the new/removed body. (The
        // initial sync is suppressed; the post-sync bootstrap rebuilds the listings.)
        if !suppress_metadata_bump && !changed_listed_bodies.is_empty() {
            let paths: Vec<_> =
                changed_listed_bodies.iter().map(|(_, path)| path.clone()).collect();
            if self.project_roots_paused() {
                self.pending_paused_metadata_substrate.extend(paths);
            } else {
                self.refresh_metadata_substrate(&paths);
            }
        }

        if !suppress_metadata_bump {
            if call_hierarchy_structural_change {
                self.supersede_call_hierarchy_index(source_root_id);
            } else if !call_hierarchy_body_edits.is_empty() {
                let generation = self.call_hierarchy_index.generation(source_root_id);
                let mut body_edit_applied = false;
                if let Some(generation) = generation {
                    for file_id in call_hierarchy_body_edits {
                        body_edit_applied |=
                            self.call_hierarchy_index.record_body_edit_or_supersede_ready(
                                source_root_id,
                                generation,
                                file_id,
                            );
                    }
                }
                if body_edit_applied && !self.call_hierarchy_index.has_active_build(source_root_id)
                {
                    self.schedule_call_hierarchy_index_build(source_root_id);
                }
            }
        }

        tracing::info!(
            file_count,
            vfs_take_elapsed_ms,
            elapsed_ms = start.elapsed().as_millis() as u64,
            "process_changes complete",
        );

        // A suppressed batch (initial sync) neither reloaded the project nor bumped
        // metadata, so it must not claim those as observable changes.
        let metadata_changed = !suppress_metadata_bump && !changed_metadata_paths.is_empty();
        ChangeOutcome {
            config_file_changed: !suppress_metadata_bump && config_file_changed,
            diagnostics_baseline_changed: !suppress_metadata_bump && diagnostics_baseline_changed,
            affects_open_documents: bsl_source_changed
                || metadata_changed
                || (!suppress_metadata_bump && diagnostics_baseline_changed),
        }
    }

    fn install_diagnostics_baseline(
        &mut self,
        snapshot: ide_host_core::diagnostics_baseline::DiagnosticsBaselineSnapshot,
    ) {
        self.install_diagnostics_baseline_confirming(snapshot, None);
    }

    /// `confirming` names the hold whose look this install is, if it is one. Only that
    /// look may turn a held error into an announcement: any other reload of the same
    /// empty input — a second watcher event for one truncation, a look an earlier hold
    /// scheduled — holds it again, so no hold is ever shorter than
    /// [`crate::global_state::DIAGNOSTICS_BASELINE_HOLD`].
    fn install_diagnostics_baseline_confirming(
        &mut self,
        snapshot: ide_host_core::diagnostics_baseline::DiagnosticsBaselineSnapshot,
        confirming: Option<u64>,
    ) {
        if snapshot.errors().is_empty() {
            self.diagnostics_baseline_notification_ledger.clear();
        }
        // An error read off an empty input is announced only when the hold's own look
        // finds it unchanged: the first sighting may be a truncating write caught between
        // its `open` and its `write`, whose bytes are still to come. Holds that the new
        // snapshot no longer carries are dropped with it.
        let held = std::mem::take(&mut self.diagnostics_baseline_held);
        let confirming = confirming.is_some_and(|hold| hold == self.diagnostics_baseline_hold);
        for error in snapshot.errors() {
            let key = format!("{}:{}", error.partition_id.as_deref().unwrap_or("set"), error.epoch);
            if self.diagnostics_baseline_notification_ledger.contains(&key) {
                continue;
            }
            if snapshot.read_empty() && !(confirming && held.contains(&key)) {
                self.diagnostics_baseline_held.insert(key);
                continue;
            }
            self.diagnostics_baseline_notification_ledger.insert(key);
            self.show_error_message(format!(
                "bsl-analyzer: diagnostics baseline {}: {}",
                error.code, error.detail
            ));
        }
        self.diagnostics_baseline = std::sync::Arc::new(snapshot);
        // A hold that starts now — nothing was held, or something is held that was not
        // before — gets a look of its own; a hold carried over keeps the one it has.
        let starts_now = !self.diagnostics_baseline_held.is_empty()
            && (held.is_empty() || !self.diagnostics_baseline_held.is_subset(&held));
        if starts_now {
            self.schedule_diagnostics_baseline_recheck();
        }
    }

    /// Open a new hold and put its look, a [`Task::DiagnosticsBaselineRecheck`], on the
    /// loop once [`crate::global_state::DIAGNOSTICS_BASELINE_HOLD`] has run out.
    fn schedule_diagnostics_baseline_recheck(&mut self) {
        self.diagnostics_baseline_hold = self.diagnostics_baseline_hold.wrapping_add(1);
        let hold = self.diagnostics_baseline_hold;
        let sender = self.task_pool.pool.sender.clone();
        if let Err(err) =
            std::thread::Builder::new().name("bsl-baseline-recheck".to_owned()).spawn(move || {
                std::thread::sleep(crate::global_state::DIAGNOSTICS_BASELINE_HOLD);
                let _ = sender.send(crate::global_state::Task::DiagnosticsBaselineRecheck { hold });
            })
        {
            // Without the look, a held error would wait for the next change to the
            // baseline, which a file that is really empty never makes. Looking right
            // away risks the double report the hold exists to prevent, but never
            // silence, which is the worse of the two.
            tracing::warn!(?err, "could not spawn the diagnostics baseline recheck thread");
            self.recheck_diagnostics_baseline(hold);
        }
    }

    /// The look of hold `hold`: load the baseline again and announce whatever that hold
    /// still holds. A look belonging to an earlier hold is dropped — the hold it was
    /// scheduled for is over, and taken for the current one it would cut that short.
    ///
    /// Not gated on the ground having moved — an input that is really empty moves
    /// nothing, and the look exists precisely to tell it from one caught mid-write.
    pub(crate) fn recheck_diagnostics_baseline(&mut self, hold: u64) -> bool {
        if hold != self.diagnostics_baseline_hold || self.diagnostics_baseline_held.is_empty() {
            return false;
        }
        self.reload_diagnostics_baseline_confirming(Some(hold))
    }

    /// Reload the baseline when the ground moved under the snapshot in hand.
    ///
    /// The same question the resident asks before it answers, asked here for the same
    /// reason and over the same value: the watcher is armed asynchronously, after the
    /// loader has already announced the load finished, so a change landing before that
    /// raises no event at all. Without asking, the snapshot the initial load produced
    /// would answer for the life of the process — silently suppressing diagnostics
    /// against a baseline that is no longer on disk.
    pub(crate) fn refresh_diagnostics_baseline(&mut self) -> bool {
        /// How long an answer stands for.
        ///
        /// The question costs a stat per watched name and sits on the loop's hottest
        /// path, where one keystroke is one message, so it is not asked twice inside this
        /// window. What that buys is bounded and worth naming: a message arriving inside
        /// the window is answered from the previous answer, so a baseline that moved in
        /// it can be answered against once — and if no message ever follows, never
        /// noticed at all. Nothing is answered in that case either. The floor trades the
        /// last fraction of a second against a stat on every keystroke; the window it
        /// exists to cover, between the load and the watcher's arming, is orders of
        /// magnitude longer.
        const FLOOR: std::time::Duration = std::time::Duration::from_millis(250);

        let now = std::time::Instant::now();
        if self.diagnostics_baseline_checked_at.is_some_and(|last| now - last < FLOOR) {
            return false;
        }
        self.diagnostics_baseline_checked_at = Some(now);
        let Some(project) = self.project.as_ref() else { return false };
        if !self.diagnostics_baseline.moved_since_load(project) {
            return false;
        }
        self.reload_diagnostics_baseline()
    }

    pub(crate) fn reload_diagnostics_baseline(&mut self) -> bool {
        self.reload_diagnostics_baseline_confirming(None)
    }

    fn reload_diagnostics_baseline_confirming(&mut self, confirming: Option<u64>) -> bool {
        let Some(project) = self.project.as_ref() else { return false };
        let old_epoch = self.diagnostics_baseline.epoch().to_owned();
        let old_watch = self.baseline_watch_files();
        let snapshot =
            ide_host_core::diagnostics_baseline::DiagnosticsBaselineSnapshot::load_reusing(
                project,
                &self.diagnostics_baseline,
            );
        let changed = snapshot.epoch() != old_epoch;
        self.install_diagnostics_baseline_confirming(snapshot, confirming);
        let new_watch = self.baseline_watch_files();
        if new_watch != old_watch && !self.analysis_host.is_shared() {
            self.loader.set_watch_only_files(new_watch);
        }
        changed
    }

    /// Handle a removed directory subtree (delivered when a watch backend reports
    /// only the directory, not each child). Tombstones every loaded, closed file
    /// under one of `removed`, and invalidates the metadata of the owning config
    /// roots (a removed directory may have held metadata XML that, when coalesced,
    /// never arrived as its own event). Open files are left untouched — their
    /// editor buffer is authoritative. Returns whether open documents should be
    /// re-analyzed.
    pub fn remove_directories(&mut self, removed: &[paths::AbsPathBuf]) -> bool {
        use base_db::{SourceDatabase, SourceRootId};

        if removed.is_empty() {
            return false;
        }

        let open_documents_under_removed_paths: Vec<_> = self
            .mem_docs
            .uris()
            .into_iter()
            .filter(|uri| {
                uri.to_file_path().ok().is_some_and(|path| {
                    removed.iter().any(|dir| {
                        let removed_path: &std::path::Path = dir.as_path().as_ref();
                        path.starts_with(removed_path)
                    })
                })
            })
            .collect();
        for uri in &open_documents_under_removed_paths {
            self.mem_docs.invalidate_identity(uri);
        }
        if !open_documents_under_removed_paths.is_empty() {
            tracing::debug!(
                invalidated_open_documents = open_documents_under_removed_paths.len(),
                "invalidated editor request origins under removed directory subtree"
            );
        }

        let mut descendants: Vec<VfsPath> = Vec::new();
        {
            let db = self.analysis_host.raw_database();
            let source_root = db.source_root_input(SourceRootId(0)).root(db);
            let file_set = source_root.file_set();
            for file_id in file_set.iter() {
                if self.open_files.contains(&file_id) {
                    continue;
                }
                let Some(vfs_path) = file_set.path_for_file(&file_id) else { continue };
                if removed.iter().any(|dir| vfs_path.as_path().starts_with(dir)) {
                    descendants.push(vfs_path.clone());
                }
            }
        }

        if !descendants.is_empty() {
            let mut vfs = self.vfs.write();
            for vfs_path in &descendants {
                vfs.set_file_contents(vfs_path.clone(), None);
            }
        }

        self.analysis_host.request_cancellation();
        self.analysis_host
            .raw_database_mut()
            .bump_config_for_paths(removed.iter().map(|p| p.as_ref()));
        self.supersede_call_hierarchy_index(SourceRootId(0));

        // Apply the tombstones. We always invalidated a config root above, which
        // `ChangeOutcome` does not reflect, so a refresh is warranted regardless.
        self.process_changes(false);
        true
    }

    /// Whether `path` is a parent config the workspace config inherits through
    /// `extends`, under any spelling of its directory.
    pub(crate) fn is_config_extends_path(&self, path: &Path) -> bool {
        if self.config_extends_paths.is_empty() {
            return false;
        }
        let spelled = project_model::config_extends_spelling(path);
        self.config_extends_paths.iter().any(|parent| parent == path || *parent == spelled)
    }

    pub fn reload_project_config(&mut self) -> bool {
        let Some(root) = self.workspace_root.clone() else {
            return false;
        };
        tracing::info!("reloading project config");
        if let Err(e) = self.set_workspace_root(root) {
            // Keep serving the last valid project; the config edit that broke
            // the file must not tear down a working workspace.
            self.show_error_message(format!("bsl-analyzer: project config reload failed: {e}"));
            return false;
        }
        crate::handlers::notification::forget_lifted_client_named(self);
        // Let excluded sources flow through the VFS removal batch while their
        // FileIds are still in SourceRoot, so the batch can tombstone their text.
        self.evict_excluded_sources();
        self.prune_stale_workspace_files();
        self.readmit_open_documents();
        self.sync_detached_sources();
        true
    }

    /// Whether `path` lies in a directory the project's `[source].exclude` took out,
    /// under any spelling — a file the loader reached through a symlink alias of an
    /// excluded directory included. For one path after another: `resolved` keeps the
    /// resolution of every parent directory already asked about.
    pub fn is_source_excluded(
        &self,
        path: &Path,
        resolved: &mut stdx::path_exclusion::ResolvedDirs,
    ) -> bool {
        self.source_exclusions.is_excluded_resolving(path, resolved)
    }

    /// Whether the file behind `file_id` lies in an excluded directory. For work queued
    /// against a `FileId` before a reload narrowed the project: the id outlives the
    /// exclusion, tombstoned, and must not be analysed again. An id this VFS never
    /// allocated counts as excluded too — there is nothing to analyse behind it. One
    /// `resolved` serves a whole batch, so each parent directory resolves once.
    pub fn is_file_id_excluded(
        &self,
        file_id: FileId,
        resolved: &mut stdx::path_exclusion::ResolvedDirs,
    ) -> bool {
        is_file_id_excluded_in(&self.vfs, &self.source_exclusions, file_id, resolved)
    }

    /// The exclusion test as a value a background job can own, so work queued against a
    /// `FileId` can apply it where it runs instead of on the event loop. It shares the
    /// VFS, so paths are read as they are when it runs; the exclusions are the ones in
    /// force when it was made: a reload installs new ones rather than editing these, and
    /// the revision it bumps for the sources it takes out cancels a job still running.
    pub fn exclusion_filter(&self) -> ExclusionFilter {
        ExclusionFilter {
            vfs: Arc::clone(&self.vfs),
            source_exclusions: Arc::clone(&self.source_exclusions),
        }
    }

    /// [`Self::is_source_excluded`] that also resolves `path` through the file system:
    /// for a single decision about a path the editor names, which may reach an excluded
    /// directory through a symlink.
    pub fn is_source_excluded_resolved(&self, path: &Path) -> bool {
        self.source_exclusions.is_excluded_resolved(path)
    }

    pub(crate) fn colliding_edt_filter(
        &self,
    ) -> Arc<project_model::source_set::CollidingEdtFilter> {
        Arc::clone(&self.colliding_edt_filter)
    }

    pub(crate) fn is_colliding_edt_source(&self, path: &Path) -> bool {
        self.colliding_edt_filter.is_colliding_resolved(path)
    }

    pub(crate) fn refresh_root_layout_signature(&mut self) {
        if let Some(project) = self.project.as_ref() {
            let roots = project.source_roots();
            self.colliding_edt_filter =
                Arc::new(project_model::source_set::CollidingEdtFilter::new_in_scope(
                    &roots,
                    &self.source_exclusions,
                ));
            self.root_layout_signature =
                compute_root_layout_signature(self.workspace_root.as_deref(), project);
        }
    }

    pub(crate) fn root_layout_signature_changed(&self) -> bool {
        let Some(project) = self.project.as_ref() else {
            return false;
        };
        compute_root_layout_signature(self.workspace_root.as_deref(), project)
            != self.root_layout_signature
    }

    /// Take every BSL file the exclusions now cover out of the VFS and the source root,
    /// open ones included: the editor keeps its buffer, but the file stops being
    /// analysed, and its pending work and published diagnostics are withdrawn. Done
    /// directly rather than left to file events — nothing on disk changed, so none
    /// arrive. A watch-only registration (metadata XML) is dropped without a change
    /// event: a tombstone would route it into the BSL source root, and the metadata
    /// rebuild the reload triggers no longer discovers it.
    fn evict_excluded_sources(&mut self) {
        let colliding_edt = self.colliding_edt_filter();
        if self.source_exclusions.is_empty() && colliding_edt.is_empty() {
            return;
        }
        let mut resolved = stdx::path_exclusion::ResolvedDirs::default();
        let client_named = self.client_named_excluded_paths();
        let (excluded, watch_only): (Vec<VfsEntry>, Vec<VfsEntry>) = {
            let vfs = self.vfs.read();
            (0..vfs.num_file_ids())
                .map(FileId)
                .filter(|&file_id| vfs.exists(file_id))
                .map(|file_id| (file_id, vfs.file_path(file_id).clone()))
                .filter(|(_, path)| {
                    (self.is_source_excluded(path.as_path(), &mut resolved)
                        || colliding_edt.is_colliding_resolved(path.as_path()))
                        && !client_named.contains(path.as_path())
                })
                .partition(|(_, path)| project_model::is_bsl_source_path(path.as_path()))
        };
        if !watch_only.is_empty() {
            let mut vfs = self.vfs.write();
            for (_, path) in &watch_only {
                vfs.unregister_watch_only(path);
            }
        }
        for uri in self.mem_docs.uris() {
            if !self.client_named_excluded.contains(&uri)
                && uri.to_file_path().is_ok_and(|path| {
                    self.is_source_excluded_resolved(&path)
                        || colliding_edt.is_colliding_resolved(&path)
                })
            {
                crate::handlers::notification::withdraw_document_diagnostics(self, &uri);
            }
        }
        if excluded.is_empty() {
            return;
        }
        tracing::info!(count = excluded.len(), "evicting sources taken out by [source].exclude");
        for (file_id, _) in &excluded {
            self.open_files.remove(file_id);
            if let Some(token) = self.preload_tokens.remove(file_id) {
                token.cancel();
            }
            if let Some(token) = self.preload_external_tokens.remove(file_id) {
                token.cancel();
            }
        }
        {
            let mut vfs = self.vfs.write();
            for (_, path) in excluded {
                vfs.set_file_contents(path, None);
            }
        }
        self.process_changes(!self.vfs_done);
    }

    /// Put open documents the exclusions no longer cover back into analysis, with
    /// the editor's buffer as their text: an unsaved buffer stays more authoritative
    /// than the disk it was kept out of while excluded.
    fn readmit_open_documents(&mut self) {
        let colliding_edt = self.colliding_edt_filter();
        let mut readmitted = false;
        for uri in self.mem_docs.uris() {
            let Ok(path) = uri.to_file_path() else { continue };
            if !project_model::is_bsl_source_path(&path)
                || self.is_source_excluded_resolved(&path)
                || colliding_edt.is_colliding_resolved(&path)
            {
                continue;
            }
            if self
                .open_file_uri_ids
                .get(&uri)
                .is_some_and(|file_id| self.open_files.contains(file_id))
            {
                continue;
            }
            let vfs_path = VfsPath::new(path);
            let already_open =
                self.vfs.read().file_id(&vfs_path).is_some_and(|id| self.open_files.contains(&id));
            if already_open {
                continue;
            }
            let Some(text) = self.mem_docs.get(&uri) else { continue };
            let Ok(file_id) = self.vfs_file_for_url(&uri) else { continue };
            self.open_files.insert(file_id);
            if self.analysis_host.owner().is_some() {
                self.open_file_uri_ids.insert(uri, file_id);
            }
            let vfs_path = self.vfs.read().file_path(file_id).clone();
            self.vfs.write().set_file_contents(vfs_path, Some(Arc::from(text.as_str())));
            readmitted = true;
        }
        if readmitted {
            self.process_changes(!self.vfs_done);
        }
    }

    fn prune_stale_workspace_files(&mut self) {
        use base_db::{SourceDatabase, SourceRootId};

        let Some(allowed_roots) = self.workspace_allowed_roots() else { return };
        let open_paths = self.open_doc_paths();
        let client_named = self.client_named_excluded_paths();

        let source_root_id = SourceRootId(0);
        let mut dropped_paths = Vec::new();
        let mut resolved = stdx::path_exclusion::ResolvedDirs::default();
        {
            let db = self.analysis_host.raw_database();
            let source_root_input = db.source_root_input(source_root_id);
            let source_root = source_root_input.root(db);
            let file_set = source_root.file_set();

            for file_id in file_set.iter() {
                let Some(vfs_path) = file_set.path_for_file(&file_id) else { continue };
                if !path_in_workspace(
                    vfs_path.as_path(),
                    Some(&allowed_roots),
                    &open_paths,
                    &client_named,
                    &self.source_exclusions,
                    &mut resolved,
                ) {
                    dropped_paths.push((file_id, vfs_path.clone()));
                }
            }
        }

        if dropped_paths.is_empty() {
            return;
        }

        let dropped = dropped_paths.len();
        tracing::info!(dropped, "pruning stale files from SourceRoot after workspace reconfig");

        self.analysis_host.request_cancellation();
        let (stale_bsl, stale_non_bsl): (Vec<_>, Vec<_>) = dropped_paths
            .into_iter()
            .partition(|(_, path)| project_model::is_bsl_source_path(path.as_path()));

        // The project inputs are VFS-backed so the loader can watch and reload
        // them, but they are not workspace sources. Remove only their stale
        // SourceRoot registrations; deleting their VFS contents would report
        // another project-input change and recursively start the same reload.
        if !stale_non_bsl.is_empty() {
            ide_host_core::apply_source_batch(
                self.analysis_host.raw_database_mut(),
                SourceRootId(0),
                stale_non_bsl
                    .into_iter()
                    .map(|(file_id, _)| ide_host_core::SourceBatchChange::Remove { file_id }),
            );
        }

        if !stale_bsl.is_empty() {
            let mut vfs = self.vfs.write();
            for (_, path) in stale_bsl {
                vfs.set_file_contents(path, None);
            }
            drop(vfs);
            self.process_changes(!self.vfs_done);
        }
    }

    /// The project's source roots, or `None` without a project. Empty when the user
    /// excluded every root — which admits nothing, unlike having no project at all.
    fn workspace_allowed_roots(&self) -> Option<Vec<PathBuf>> {
        self.project.as_ref().map(|project| project.source_roots())
    }

    fn open_doc_paths(&self) -> HashSet<PathBuf> {
        self.mem_docs.uris().into_iter().filter_map(|u| u.to_file_path().ok()).collect()
    }

    /// Paths of the open documents the client named while `[source].exclude` covered
    /// them: the exclusion does not apply to these, and to nothing else. Each path is
    /// given in the client's spelling and in the canonical one a shared session keys
    /// the VFS by, so a symlink or case alias still matches the admitted file.
    fn client_named_excluded_paths(&self) -> HashSet<PathBuf> {
        let owner = self.analysis_host.owner().cloned();
        self.client_named_excluded
            .iter()
            .filter_map(|u| u.to_file_path().ok())
            .flat_map(|path| {
                let canonical = canonicalize_shared_path(&path);
                // A worktree alias outside the view must stay detached by its own
                // spelling; its canonical target may be an admitted project module.
                if owner.as_ref().is_some_and(|owner| {
                    owner.is_worktree()
                        && owner.permits_worktree_document(&canonical).unwrap_or(false)
                }) {
                    vec![path]
                } else {
                    vec![path, canonical]
                }
            })
            .collect()
    }

    /// The `FileId`s of the client-named excluded documents currently in the VFS.
    fn client_named_excluded_file_ids(&self) -> Vec<FileId> {
        let paths = self.client_named_excluded_paths();
        let vfs = self.vfs.read();
        let mut ids: Vec<FileId> = paths
            .into_iter()
            .filter_map(|path| vfs.file_id(&VfsPath::new(path)))
            .chain(
                self.client_named_excluded
                    .iter()
                    .filter_map(|uri| self.open_file_uri_ids.get(uri).copied()),
            )
            .collect();
        ids.sort_unstable_by_key(|id| id.0);
        ids.dedup();
        ids
    }

    /// Make the client-named excluded documents the detached members of root(0): they
    /// are analysed, but the project-wide indexes other files resolve through (the
    /// module index and a module's sibling bodies) do not see them, so opening a copy
    /// of a module under an excluded directory changes no other file's analysis.
    pub(crate) fn sync_detached_sources(&mut self) {
        use base_db::{SourceDatabase, BSL_SOURCE_ROOT};
        let ids = self.client_named_excluded_file_ids();
        if self.analysis_host.is_shared() {
            if let Some(view) = self.analysis_host.view_mut() {
                view.set_detached_files(ids);
            }
            return;
        }
        let db = self.analysis_host.raw_database_mut();
        let Some(input) = db.try_source_root_input(BSL_SOURCE_ROOT) else { return };
        let root = input.root(db).clone();
        let wanted = root.clone().with_detached(ids);
        if wanted != root {
            self.analysis_host.request_cancellation();
            self.analysis_host.raw_database_mut().set_source_root(BSL_SOURCE_ROOT, wanted);
        }
    }

    /// Whether the editor currently has this path open as a document. Checks the
    /// `FileId` open-set (the authority `process_changes` uses to choose overlay
    /// vs disk) as well as the URL-keyed buffer set, because the file-watcher's
    /// URL encoding can differ from the client's didOpen URL — a mismatch would
    /// otherwise let a disk-sourced change overwrite an open file's unsaved
    /// overlay.
    pub fn is_open_document_path(&self, std_path: &Path, vfs_path: &VfsPath) -> bool {
        let by_url =
            Url::from_file_path(std_path).map(|url| self.mem_docs.contains(&url)).unwrap_or(false);
        let by_id = self
            .vfs
            .read()
            .file_id(vfs_path)
            .is_some_and(|file_id| self.open_files.contains(&file_id));
        by_url || by_id
    }

    pub fn opened_document_uris(&self) -> Vec<Url> {
        self.mem_docs.uris()
    }

    pub fn init_source_root(&mut self) {
        use base_db::{SourceDatabase, SourceRoot, BSL_SOURCE_ROOT};

        let start = Instant::now();

        let allowed_roots = self.workspace_allowed_roots();
        let open_paths = self.open_doc_paths();
        let client_named = self.client_named_excluded_paths();
        let colliding_edt = self.colliding_edt_filter();

        let vfs = self.vfs.read();

        // Rebuild root(0) FRESH from the current VFS, `.bsl` sources only. A fresh
        // rebuild (no merge with the previous set) means a renamed/removed file's
        // stale entry cannot linger across a reload, and excluding metadata XML
        // keeps it out of the BSL iterators that scan root(0). Metadata composing
        // files live in the dedicated metadata root(1), owned by
        // [`bootstrap_metadata_substrate`].
        let mut bsl_file_set = vfs::file_set::FileSet::new();

        let mut vfs_files_skipped = 0;
        let mut resolved = stdx::path_exclusion::ResolvedDirs::default();

        for file_id_raw in 0..vfs.num_file_ids() {
            let file_id = vfs::FileId(file_id_raw);
            if !vfs.exists(file_id) {
                continue;
            }
            let path = vfs.file_path(file_id);
            if !path_in_workspace(
                path.as_path(),
                allowed_roots.as_deref(),
                &open_paths,
                &client_named,
                &self.source_exclusions,
                &mut resolved,
            ) || (colliding_edt.is_colliding_resolved(path.as_path())
                && !client_named.contains(path.as_path()))
            {
                vfs_files_skipped += 1;
                continue;
            }

            if project_model::is_bsl_source_path(path.as_path()) {
                bsl_file_set.insert(file_id, path.clone());
            } else {
                vfs_files_skipped += 1;
            }
        }

        let bsl_files = bsl_file_set.len();
        drop(vfs);
        let detached = self.client_named_excluded_file_ids();

        if bsl_files == 0 {
            tracing::warn!(
                elapsed_ms = start.elapsed().as_millis() as u64,
                "no .bsl files in VFS during init_source_root (root(0) rebuilt empty)",
            );
        }

        {
            let db = self.analysis_host.raw_database_mut();

            // Publish the fresh set unconditionally — even empty — so a reload that
            // removed the last `.bsl` file clears the previous root(0) instead of
            // leaving stale entries alive.
            db.set_source_root(
                BSL_SOURCE_ROOT,
                SourceRoot::new_local(bsl_file_set).with_detached(detached),
            );

            let bsl_ids: Vec<_> =
                db.source_root_input(BSL_SOURCE_ROOT).root(db).file_set().iter().collect();
            for file_id in bsl_ids {
                db.set_file_source_root(file_id, BSL_SOURCE_ROOT);
            }
        }
        self.supersede_call_hierarchy_index(BSL_SOURCE_ROOT);

        tracing::info!(
            bsl_files,
            vfs_files_skipped,
            elapsed_ms = start.elapsed().as_millis() as u64,
            "rebuilt root(0) from VFS (.bsl only, fresh)",
        );
    }

    /// Build the metadata Salsa substrate from the filesystem for every config root.
    /// Thin delegation to the shared [`ide_host_core::AnalysisHost`] policy; this
    /// frontend only supplies its VFS. Runs after `init_source_root` and re-runs on
    /// reload.
    pub fn bootstrap_metadata_substrate(&mut self) {
        let vfs = LspVfs(&self.vfs);
        self.analysis_host.bootstrap_metadata_substrate(&vfs);
        // A `Configuration.xml` edit made during the initial load arrives in a batch
        // that skips the reread; the complete workspace is read here.
        self.apply_configuration_xml_settings();
        self.rederive_diagnostics_ordinary_app_support();
    }

    /// A `<DefaultRunMode>` edit can change the derived `ordinaryAppSupport` of the
    /// diagnostics as well as the execution model; rebuild the diagnostics config
    /// only when it did.
    pub(crate) fn rederive_diagnostics_ordinary_app_support(&mut self) {
        let derived =
            self.project.as_ref().is_some_and(ide_host_core::effective_ordinary_app_support);
        if derived != self.diagnostics_config.ordinary_app_support {
            tracing::info!(
                ordinary_app_support = derived,
                "Configuration.xml changed the derived ordinaryAppSupport"
            );
            self.update_diagnostics_config();
        }
    }

    /// Incrementally refresh the metadata substrate for the config roots owning any
    /// of `changed_paths`. Thin delegation to the shared
    /// [`ide_host_core::AnalysisHost`] policy; returns whether any substrate input
    /// actually changed, so callers can gate a diagnostics refresh.
    pub fn refresh_metadata_substrate(&mut self, changed_paths: &[PathBuf]) -> bool {
        let vfs = LspVfs(&self.vfs);
        self.analysis_host.refresh_metadata_substrate(&vfs, changed_paths)
    }

    /// Re-key closed documents whose disk re-read was deferred by a source pause. Runs after
    /// the pause covering their path ends, so an overlay equal to the disk bytes still drops
    /// even when the reloaded copy deduplicates in the VFS.
    fn flush_pending_closed_rekeys(&mut self, touched: &rustc_hash::FxHashSet<vfs::FileId>) {
        if self.pending_closed_rekeys.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending_closed_rekeys);
        let mut retry = Vec::new();
        let mut rekeyed = 0usize;
        for (file_id, path, preserve_on_missing) in pending {
            if touched.contains(&file_id) || self.open_files.contains(&file_id) {
                continue;
            }
            if stdx::read_gate::is_paused(&path) {
                retry.push((file_id, path, preserve_on_missing));
                continue;
            }
            match stdx::read_gate::read_unless_paused(&path) {
                Ok(Some(bytes)) => {
                    if let Some(text) = base_db::decode_disk_bytes(&bytes) {
                        // Keep the VFS content hash in step with the disk text, like the
                        // ordinary didClose path does, so a later disk change equal to the
                        // old buffer does not dedup into nothing.
                        self.vfs.write().set_file_contents(
                            vfs::VfsPath::new(path.clone()),
                            Some(Arc::from(text.as_str())),
                        );
                        self.analysis_host.request_cancellation();
                        let db = self.analysis_host.raw_database_mut();
                        ide_host_core::set_file_text_source(
                            db,
                            file_id,
                            ide_host_core::FileTextSource::Disk(&text),
                        );
                        rekeyed += 1;
                    } else {
                        retry.push((file_id, path, preserve_on_missing));
                    }
                }
                Ok(None) => retry.push((file_id, path, preserve_on_missing)),
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound && !preserve_on_missing => {}
                Err(_) => retry.push((file_id, path, preserve_on_missing)),
            }
        }
        if !retry.is_empty() {
            retry.extend(std::mem::take(&mut self.pending_closed_rekeys));
            self.pending_closed_rekeys = retry;
        }
        if rekeyed > 0 {
            self.mark_workspace_batch_dirty();
        }
    }

    pub fn warm_metadata_cache(&mut self) {
        let Some(ref project) = self.project else {
            tracing::debug!("no project, skipping metadata warmup");
            return;
        };

        // A base is optional: an extension-only project has none. Only the base's own
        // warm-up is conditional on it — skipping the whole pass would leave every
        // root of such a project cold, which is the shape the shared-configuration
        // work exists to serve.
        let config_path = project.configuration_path().map(Path::to_path_buf);
        let _span = tracing::info_span!("warm_metadata_cache", ?config_path).entered();
        let start = Instant::now();

        let db = self.analysis_host.raw_database();
        // Metadata owners are parsed in full by their per-object queries when
        // requested. Only the global export surface is needed by every module.

        // Eager-warm the global context: a global common module extends the global context,
        // so its exported methods are callable unqualified. Building their symbol trees here —
        // through the SAME visibility-correct resolver path completion, hover and inference
        // take — means the first unqualified-call completion hits a warm cache instead of
        // parsing those modules on the keystroke. Cost is tiny (tens of ms, ~1 MB): global
        // modules are deliberately thin.
        {
            use base_db::{SourceDatabase, SourceRootId};
            use hir::{ConfigsDatabase, ModuleId, Resolver};

            // Any config-covered workspace file anchors the resolver's configuration
            // visibility; the global module set is configuration-wide, not file-specific.
            let anchor = db
                .source_root_input(SourceRootId(0))
                .root(db)
                .iter()
                .find(|&file_id| db.file_has_visible_config(file_id));

            if let Some(anchor) = anchor {
                let warm_start = Instant::now();
                let rss_before = crate::smoke::read_rss_bytes().unwrap_or(0);

                // The helper builds each global module's symbol tree to collect its exports —
                // calling it is the warm-up; the returned list only feeds the metrics below.
                let exports = Resolver::with_workspace_scope(ModuleId::new(anchor))
                    .global_common_module_exports(db);
                let modules: std::collections::HashSet<String> = exports
                    .entries
                    .iter()
                    .map(|entry| entry.module.as_str().to_lowercase())
                    .collect();

                let exported_methods = exports
                    .entries
                    .iter()
                    .filter(|entry| {
                        matches!(entry.definition, hir::GlobalExportDefinition::Method(_))
                    })
                    .count();
                let rss_after = crate::smoke::read_rss_bytes().unwrap_or(0);
                tracing::info!(
                    global_modules = modules.len(),
                    exported_methods,
                    elapsed_ms = warm_start.elapsed().as_millis() as u64,
                    rss_delta_mb = rss_after.saturating_sub(rss_before) / 1_048_576,
                    "global common modules warmed",
                );
            }
        }

        tracing::info!(
            elapsed_ms = start.elapsed().as_millis() as u64,
            "warm_metadata_cache complete",
        );
    }

    pub fn vfs_file_for_url(&mut self, url: &Url) -> Result<FileId> {
        let path = url.to_file_path().map_err(|_| anyhow!("Invalid file URL: {}", url))?;
        if !project_model::is_bsl_source_path(&path) {
            return Err(anyhow!("File is not BSL, LSP unsupported: {}", url));
        }
        if (self.is_source_excluded_resolved(&path) || self.is_colliding_edt_source(&path))
            && !self.client_named_excluded.contains(url)
        {
            return Err(crate::excluded_document::excluded_from_project(url));
        }

        if self.analysis_host.owner().is_some() && self.mem_docs.contains(url) {
            if let Some(&file_id) = self.open_file_uri_ids.get(url) {
                return Ok(file_id);
            }
        }

        if let Some(owner) = self.analysis_host.owner().cloned() {
            let catalog = owner.catalog();
            let path = if owner.permits_worktree_document(&path).unwrap_or(false) {
                canonicalize_shared_path(&path)
            } else if self.mem_docs.contains(url) && self.client_named_excluded.contains(url) {
                // A detached tab holds only supplied text. Resolving its disk alias
                // could overlay an admitted module with the same physical spelling.
                path
            } else {
                return Err(anyhow!("Document is outside the saved worktree: {}", url));
            };
            let canonical_id = catalog.intern_path(path.clone());
            let mut vfs = self.vfs.write();
            let first = if owner.is_worktree() { vfs.num_file_ids() } else { 0 };
            for (id, path) in catalog.allocated_paths_from(first) {
                let local = vfs.alloc_file_id(path);
                anyhow::ensure!(
                    local == id,
                    "Shared VFS allocation order mismatch: local {}, owner {}",
                    local.0,
                    id.0
                );
            }
            anyhow::ensure!(
                vfs.file_id(&VfsPath::new(path)) == Some(canonical_id),
                "Shared VFS document ID changed"
            );
            return Ok(canonical_id);
        }

        let vfs_path = VfsPath::new(path);

        let mut vfs = self.vfs.write();

        if let Some(file_id) = vfs.file_id(&vfs_path) {
            Ok(file_id)
        } else {
            Ok(vfs.alloc_file_id(vfs_path))
        }
    }

    pub fn url_for_file_id(&self, file_id: FileId) -> Result<Url> {
        let vfs = self.vfs.read();
        let path = vfs.file_path(file_id);

        let std_path = path.as_path();

        Url::from_file_path(std_path)
            .map_err(|_| anyhow!("Failed to convert path to URL: {:?}", std_path))
    }
}

pub(crate) fn canonicalize_shared_path(path: &Path) -> PathBuf {
    if let Ok(path) = path.canonicalize() {
        return path;
    }
    let mut cursor = path.to_path_buf();
    let mut suffix = Vec::new();
    while !cursor.exists() {
        let Some(name) = cursor.file_name() else { break };
        suffix.push(name.to_os_string());
        if !cursor.pop() {
            break;
        }
    }
    let mut result = cursor.canonicalize().unwrap_or(cursor);
    for name in suffix.into_iter().rev() {
        result.push(name);
    }
    result
}

/// Whether `path` belongs in the BSL source root: never inside an exclusion, open or
/// not; otherwise under a source root, or open in the editor. Without a project
/// (`allowed_roots` is `None`) everything outside an exclusion belongs.
fn path_in_workspace(
    path: &Path,
    allowed_roots: Option<&[PathBuf]>,
    open_paths: &HashSet<PathBuf>,
    client_named_excluded: &HashSet<PathBuf>,
    exclusions: &stdx::path_exclusion::ExcludedPaths,
    resolved: &mut stdx::path_exclusion::ResolvedDirs,
) -> bool {
    if exclusions.is_excluded_resolving(path, resolved) && !client_named_excluded.contains(path) {
        return false;
    }
    let Some(allowed_roots) = allowed_roots else { return true };
    if allowed_roots.iter().any(|root| path.starts_with(root)) {
        return true;
    }
    open_paths.contains(path)
}

/// The one body that decides whether a `FileId` is excluded, shared by [`GlobalState`]
/// and by [`ExclusionFilter`] so the two can never drift apart.
fn is_file_id_excluded_in(
    vfs: &parking_lot::RwLock<vfs::Vfs>,
    source_exclusions: &stdx::path_exclusion::ExcludedPaths,
    file_id: FileId,
    resolved: &mut stdx::path_exclusion::ResolvedDirs,
) -> bool {
    let path = {
        let vfs = vfs.read();
        if file_id.0 >= vfs.num_file_ids() {
            return true;
        }
        vfs.file_path(file_id).clone()
    };
    source_exclusions.is_excluded_resolving(path.as_path(), resolved)
}

/// [`GlobalState`]'s exclusion test, detached from the state so a pooled job can carry
/// it. Cheap to make: both fields are handles, not copies.
#[derive(Clone)]
pub struct ExclusionFilter {
    vfs: Arc<parking_lot::RwLock<vfs::Vfs>>,
    source_exclusions: Arc<stdx::path_exclusion::ExcludedPaths>,
}

impl ExclusionFilter {
    /// Those of `file_ids` the project still covers, in the order given. One
    /// `ResolvedDirs` serves the whole batch, so each parent directory resolves once.
    pub fn retain_included(&self, file_ids: Vec<FileId>) -> Vec<FileId> {
        let mut resolved = stdx::path_exclusion::ResolvedDirs::default();
        file_ids
            .into_iter()
            .filter(|&file_id| {
                !is_file_id_excluded_in(&self.vfs, &self.source_exclusions, file_id, &mut resolved)
            })
            .collect()
    }
}

#[cfg(test)]
mod metadata_warmup_tests {
    use super::*;

    /// Runs `f` with an INFO-level subscriber writing into a buffer, and returns
    /// what it logged. `with_default` is thread-local, so parallel tests do not
    /// see each other's records.
    fn logged_during<T>(f: impl FnOnce() -> T) -> (T, String) {
        use std::sync::{Arc, Mutex};
        #[derive(Clone, Default)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buf {
            type Writer = Buf;
            fn make_writer(&'a self) -> Buf {
                self.clone()
            }
        }
        let buf = Buf::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_writer(buf.clone())
            .without_time()
            .finish();
        let out = tracing::subscriber::with_default(subscriber, f);
        let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        (out, text)
    }

    fn extension_at(root: &Path, rel: &str) {
        let dir = root.join(rel);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("Configuration.xml"),
            "<Properties><ConfigurationExtensionPurpose>Customization\
             </ConfigurationExtensionPurpose></Properties>",
        )
        .unwrap();
    }

    fn warmup_log(build: impl FnOnce(&Path)) -> String {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        build(root);
        let (sender, _receiver) = crossbeam_channel::unbounded();
        let mut state = GlobalState::new(sender);
        state.init_empty_source_root();
        state.set_workspace_root(root.to_path_buf()).expect("valid project");
        let (_, log) = logged_during(|| state.warm_metadata_cache());
        log
    }

    /// Roots are discovered without eagerly materialising their full object graphs.
    #[test]
    fn editor_warm_does_not_materialise_base_or_extension_inventory() {
        let with_base = warmup_log(|root| {
            let cf = root.join("src/cf");
            std::fs::create_dir_all(&cf).unwrap();
            std::fs::write(cf.join("Configuration.xml"), "<Configuration/>").unwrap();
            extension_at(root, "src/cfe/Feature");
            std::fs::write(
                root.join("bsl-analyzer.toml"),
                "[source]\nroot = \"src/cf\"\nextensions = [{ name = \"Feature\", path = \"src/cfe/Feature\", scope = \"InfoBase\" }]\n",
            )
            .unwrap();
        });
        assert!(with_base.contains("warm_metadata_cache complete"), "{with_base}");
        assert!(!with_base.contains("METADATA LOAD"), "{with_base}");

        let without_base = warmup_log(|root| {
            extension_at(root, "Расширения/Feature");
            std::fs::write(
                root.join("bsl-analyzer.toml"),
                "[source]\nextensions = [{ name = \"Feature\", path = \"Расширения/Feature\", scope = \"InfoBase\" }]\n",
            )
            .unwrap();
        });
        assert!(without_base.contains("warm_metadata_cache complete"), "{without_base}");
        assert!(!without_base.contains("METADATA LOAD"), "{without_base}");
    }

    /// External owners are full per-object values, not an eager inventory load.
    #[test]
    fn editor_warm_does_not_materialise_external_inventory() {
        let log = warmup_log(|root| {
            let cf = root.join("src/cf");
            std::fs::create_dir_all(&cf).unwrap();
            std::fs::write(cf.join("Configuration.xml"), "<Configuration/>").unwrap();
            let epf = root.join("src/epf/АРМ");
            std::fs::create_dir_all(epf.join("АРМ/Ext")).unwrap();
            std::fs::write(
                epf.join("АРМ.xml"),
                "<MetaDataObject xmlns=\"http://v8.1c.ru/8.3/MDClasses\" version=\"2.20\">\n\
                 <ExternalDataProcessor uuid=\"3696c164-ad14-4a0d-b659-10e3bf6d6ad2\">\n\
                 <Properties><Name>АРМ</Name></Properties>\n\
                 </ExternalDataProcessor>\n</MetaDataObject>\n",
            )
            .unwrap();
            std::fs::write(
                root.join("bsl-analyzer.toml"),
                "[source]\nroot = \"src/cf\"\n\
                 externals = [{ name = \"АРМ\", path = \"src/epf/АРМ\" }]\n",
            )
            .unwrap();
        });
        assert!(log.contains("warm_metadata_cache complete"), "{log}");
        assert!(!log.contains("METADATA LOAD"), "{log}");
    }
}

#[cfg(test)]
mod diagnostics_baseline_tests {
    use super::*;
    use crate::global_state::Task;
    use ide::diagnostics_baseline::{
        diagnostics_baseline_json, DiagnosticsBaseline, DiagnosticsBaselineScope,
        DIAGNOSTICS_BASELINE_SCHEMA_VERSION,
    };
    use std::io::Write;
    use std::sync::Arc;

    fn partitioned_baseline_reload_reuses_arcs_and_preserves_salsa(selective: bool) {
        use ide::diagnostics_baseline::{
            diagnostic_fingerprint, DiagnosticsBaselineEntry, DiagnosticsBaselineRange,
        };
        use ide::partitioned_diagnostics_baseline::{
            diagnostics_manifest, diagnostics_manifest_json, diagnostics_partition_json,
            partition_object_path, DiagnosticsBaselineManifestEntry,
        };

        let dir = stdx::test_temp::tempdir().unwrap();
        let root = &dir.path().canonicalize().unwrap();
        for source in ["src/cf", "src/cfe/Ext", "src/cfe/Dormant"] {
            std::fs::create_dir_all(root.join(source)).unwrap();
            std::fs::write(root.join(source).join("Configuration.xml"), "<Configuration/>")
                .unwrap();
        }
        let include = if selective { "include = [\"main\", \"extension:Ext\"]\n" } else { "" };
        std::fs::write(
            root.join("bsl-analyzer.toml"),
            format!(
                r#"[source]
root = "src/cf"
extensions = [{{ name = "Ext", path = "src/cfe/Ext", scope = "InfoBase" }}, {{ name = "Dormant", path = "src/cfe/Dormant", scope = "InfoBase" }}]
[diagnostics.baseline]
directory = "baselines"
{include}
"#,
            ),
        )
        .unwrap();
        let project = project_model::Project::new(root).unwrap();
        let plan = project.diagnostics_baseline_partition_plan().unwrap().unwrap();
        if selective {
            assert_eq!(plan.enabled_partition_ids, ["main", "extension:Ext"]);
            assert_eq!(plan.partitions.len(), 3);
        }
        let directory =
            project_model::ManagedBaselineDirectory::open(root, "baselines", true).unwrap();
        let publish = |main: Vec<DiagnosticsBaselineEntry>| {
            let mut entries = Vec::new();
            for partition in &plan.partitions {
                let diagnostics = if partition.id == "main" { main.clone() } else { vec![] };
                let bytes =
                    diagnostics_partition_json(partition.identity.clone(), diagnostics).unwrap();
                let hash = blake3::hash(&bytes).to_hex().to_string();
                let path = partition_object_path(&partition.id, &partition.key, &hash).unwrap();
                if directory.open_file(&path).is_err() {
                    directory.create_file_new(&path).unwrap().write_all(&bytes).unwrap();
                }
                entries.push(DiagnosticsBaselineManifestEntry {
                    partition_id: partition.id.clone(),
                    file: path,
                    blake3: hash,
                });
            }
            let manifest = diagnostics_manifest(plan.project_scope_fingerprint.clone(), entries);
            let bytes = diagnostics_manifest_json(&manifest).unwrap();
            let temp = "manifest.next.json";
            if directory.open_file(temp).is_ok() {
                directory.remove_file(temp).unwrap();
            }
            directory.create_file_new(temp).unwrap().write_all(&bytes).unwrap();
            directory.replace_file(temp, "manifest.json").unwrap();
            (manifest, bytes)
        };
        publish(vec![]);

        let (sender, _receiver) = crossbeam_channel::unbounded();
        let mut state = GlobalState::new(sender);
        state.init_empty_source_root();
        state.set_workspace_root(root.to_path_buf()).unwrap();
        let database = std::ptr::from_ref(state.analysis_host.raw_database());
        let (first, _, _) = state.diagnostics_baseline.ready_set().unwrap();
        let old_extension = first.partitions["extension:Ext"].clone();
        assert_eq!(
            state.diagnostics_baseline.observation_paths().len(),
            if selective { 3 } else { 4 }
        );

        let path = "src/cf/Main.bsl";
        let snippet = "Message(1);";
        let entry = DiagnosticsBaselineEntry {
            fingerprint: diagnostic_fingerprint(path, "LineLength", snippet, 0),
            path: path.to_owned(),
            code: "LineLength".to_owned(),
            snippet: snippet.to_owned(),
            occurrence: 0,
            message: "message".to_owned(),
            severity: "Warning".to_owned(),
            range: DiagnosticsBaselineRange {
                start_line: 0,
                start_column: 0,
                end_line: 0,
                end_column: 1,
            },
        };
        let (second, second_manifest) = publish(vec![entry]);
        let manifest_path = root.join("baselines/manifest.json");
        state.vfs.write().set_file_contents(
            VfsPath::new(manifest_path),
            Some(Arc::from(String::from_utf8(second_manifest).unwrap())),
        );
        let outcome = state.process_changes(false);
        assert!(outcome.diagnostics_baseline_changed);
        let (set, _, _) = state.diagnostics_baseline.ready_set().unwrap();
        assert!(Arc::ptr_eq(&old_extension, &set.partitions["extension:Ext"]));
        assert_eq!(std::ptr::from_ref(state.analysis_host.raw_database()), database);

        let extension =
            second.partitions.iter().find(|entry| entry.partition_id == "extension:Ext").unwrap();
        let extension_path = root.join("baselines").join(&extension.file);
        let valid = std::fs::read_to_string(&extension_path).unwrap();
        std::fs::write(&extension_path, "{broken").unwrap();
        state
            .vfs
            .write()
            .set_file_contents(VfsPath::new(extension_path.clone()), Some(Arc::from("{broken")));
        assert!(state.process_changes(false).diagnostics_baseline_changed);
        assert!(matches!(
            &*state.diagnostics_baseline,
            ide_host_core::diagnostics_baseline::DiagnosticsBaselineSnapshot::Error { .. }
        ));
        std::fs::write(&extension_path, &valid).unwrap();
        state.vfs.write().set_file_contents(VfsPath::new(extension_path), Some(Arc::from(valid)));
        assert!(state.process_changes(false).diagnostics_baseline_changed);
        assert!(state.diagnostics_baseline.ready_set().is_some());
        assert_eq!(std::ptr::from_ref(state.analysis_host.raw_database()), database);
    }

    #[test]
    fn lsp_partitioned_baseline_reload_reuses_arcs_and_preserves_salsa() {
        partitioned_baseline_reload_reuses_arcs_and_preserves_salsa(false);
    }

    #[test]
    fn selective_lsp_enabled_object_reload_reuses_salsa_and_arcs() {
        partitioned_baseline_reload_reuses_arcs_and_preserves_salsa(true);
    }

    #[test]
    fn lsp_diagnostics_baseline_reload_handles_write_replace_and_delete_without_replacing_salsa() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = &dir.path().canonicalize().unwrap();
        let baseline_path = root.join("baseline.json");
        std::fs::write(
            root.join("bsl-analyzer.toml"),
            "[diagnostics.baseline]\npath = \"baseline.json\"\n",
        )
        .unwrap();
        let baseline = DiagnosticsBaseline {
            schema_version: DIAGNOSTICS_BASELINE_SCHEMA_VERSION,
            scope: DiagnosticsBaselineScope { source_root: None, extensions: vec![] },
            diagnostics: vec![],
        };
        let bytes = diagnostics_baseline_json(&baseline).unwrap();
        std::fs::write(&baseline_path, &bytes).unwrap();

        let (sender, _receiver) = crossbeam_channel::unbounded();
        let mut state = GlobalState::new(sender);
        state.init_empty_source_root();
        state.set_workspace_root(root.to_path_buf()).unwrap();
        let database = std::ptr::from_ref(state.analysis_host.raw_database());
        let first_epoch = state.diagnostics_baseline.epoch().to_owned();

        let mut changed = bytes.clone();
        changed.push(b'\n');
        std::fs::write(&baseline_path, &changed).unwrap();
        state.vfs.write().set_file_contents(
            VfsPath::new(baseline_path.clone()),
            Some(Arc::from(String::from_utf8(changed).unwrap())),
        );
        assert!(state.process_changes(false).affects_open_documents);
        assert_ne!(state.diagnostics_baseline.epoch(), first_epoch);
        assert_eq!(std::ptr::from_ref(state.analysis_host.raw_database()), database);

        let previous_epoch = state.diagnostics_baseline.epoch().to_owned();
        let mut replacement = tempfile::NamedTempFile::new_in(root).unwrap();
        replacement.write_all(b" \n").unwrap();
        replacement.write_all(&bytes).unwrap();
        replacement.persist(&baseline_path).unwrap();
        let replacement_text = std::fs::read_to_string(&baseline_path).unwrap();
        state.vfs.write().set_file_contents(
            VfsPath::new(baseline_path.clone()),
            Some(Arc::from(replacement_text)),
        );
        state.process_changes(false);
        assert_ne!(state.diagnostics_baseline.epoch(), previous_epoch);
        assert_eq!(std::ptr::from_ref(state.analysis_host.raw_database()), database);

        std::fs::remove_file(&baseline_path).unwrap();
        state.vfs.write().set_file_contents(VfsPath::new(baseline_path), None);
        state.process_changes(false);
        assert!(matches!(
            &*state.diagnostics_baseline,
            ide_host_core::diagnostics_baseline::DiagnosticsBaselineSnapshot::Error {
                code,
                ..
            } if code == "missing"
        ));
        assert_eq!(std::ptr::from_ref(state.analysis_host.raw_database()), database);
    }

    #[test]
    fn lsp_diagnostics_baseline_error_notifies_once_per_fingerprint_and_recovers() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let baseline_path = root.join("baseline.json");
        std::fs::write(
            root.join("bsl-analyzer.toml"),
            "[diagnostics.baseline]\npath = \"baseline.json\"\n",
        )
        .unwrap();
        std::fs::write(&baseline_path, "{broken").unwrap();

        let (sender, receiver) = crossbeam_channel::unbounded();
        let mut state = GlobalState::new(sender);
        state.init_empty_source_root();
        state.set_workspace_root(root.to_path_buf()).unwrap();
        assert!(matches!(
            receiver
                .recv_timeout(test_utils::wait::hang_guard(std::time::Duration::from_secs(30)))
                .unwrap(),
            lsp_server::Message::Notification(_)
        ));

        state.reload_diagnostics_baseline();
        assert!(receiver.try_recv().is_err(), "same fingerprint must not notify twice");

        std::fs::write(&baseline_path, "{different").unwrap();
        state.reload_diagnostics_baseline();
        assert!(matches!(
            receiver
                .recv_timeout(test_utils::wait::hang_guard(std::time::Duration::from_secs(30)))
                .unwrap(),
            lsp_server::Message::Notification(_)
        ));

        let valid = diagnostics_baseline_json(&DiagnosticsBaseline {
            schema_version: DIAGNOSTICS_BASELINE_SCHEMA_VERSION,
            scope: DiagnosticsBaselineScope { source_root: None, extensions: vec![] },
            diagnostics: vec![],
        })
        .unwrap();
        std::fs::write(&baseline_path, valid).unwrap();
        state.reload_diagnostics_baseline();
        assert!(matches!(
            &*state.diagnostics_baseline,
            ide_host_core::diagnostics_baseline::DiagnosticsBaselineSnapshot::Ready { .. }
        ));
        assert!(receiver.try_recv().is_err(), "recovery is silent");
    }

    /// A stand with a healthy legacy baseline, so the first error the test writes is
    /// the first the ledger sees.
    fn healthy_baseline_stand(
    ) -> (tempfile::TempDir, PathBuf, GlobalState, crossbeam_channel::Receiver<lsp_server::Message>)
    {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let baseline_path = root.join("baseline.json");
        std::fs::write(
            root.join("bsl-analyzer.toml"),
            "[diagnostics.baseline]\npath = \"baseline.json\"\n",
        )
        .unwrap();
        let valid = diagnostics_baseline_json(&DiagnosticsBaseline {
            schema_version: DIAGNOSTICS_BASELINE_SCHEMA_VERSION,
            scope: DiagnosticsBaselineScope { source_root: None, extensions: vec![] },
            diagnostics: vec![],
        })
        .unwrap();
        std::fs::write(&baseline_path, valid).unwrap();

        let (sender, receiver) = crossbeam_channel::unbounded();
        let mut state = GlobalState::new(sender);
        state.init_empty_source_root();
        state.set_workspace_root(root).unwrap();
        assert!(matches!(
            &*state.diagnostics_baseline,
            ide_host_core::diagnostics_baseline::DiagnosticsBaselineSnapshot::Ready { .. }
        ));
        assert!(receiver.try_recv().is_err(), "a healthy baseline announces nothing");
        (dir, baseline_path, state, receiver)
    }

    fn shown_message(receiver: &crossbeam_channel::Receiver<lsp_server::Message>) -> String {
        let lsp_server::Message::Notification(notification) = receiver
            .recv_timeout(test_utils::wait::hang_guard(std::time::Duration::from_secs(30)))
            .unwrap()
        else {
            panic!("a window/showMessage notification");
        };
        assert_eq!(notification.method, "window/showMessage");
        notification.params["message"].as_str().unwrap().to_owned()
    }

    /// The look the hold put on the loop, by the hold it belongs to.
    fn the_recheck_is_scheduled(state: &GlobalState) -> u64 {
        let task = state
            .task_pool
            .receiver
            .recv_timeout(test_utils::wait::hang_guard(std::time::Duration::from_secs(30)))
            .expect("the hold puts a recheck on the loop");
        let Task::DiagnosticsBaselineRecheck { hold } = task else { panic!("got {task:?}") };
        hold
    }

    fn no_recheck_is_scheduled(state: &GlobalState) {
        assert!(
            state.task_pool.receiver.try_recv().is_err(),
            "a hold carried over keeps the look it has; nothing new goes on the loop",
        );
    }

    /// `std::fs::write` is `open(O_TRUNC)` then `write`, and a load between the two
    /// reads an empty file. The bytes that follow are the same save, and the user is
    /// told about that save once — for the bytes, not for the empty reading.
    #[test]
    fn an_empty_reading_inside_a_write_is_not_announced_before_the_bytes_that_follow() {
        let (_dir, baseline_path, mut state, receiver) = healthy_baseline_stand();

        // The load lands between `open` and `write`.
        std::fs::write(&baseline_path, b"").unwrap();
        state.reload_diagnostics_baseline();
        assert!(
            receiver.try_recv().is_err(),
            "an error read off an empty file is held, not announced"
        );
        let hold = the_recheck_is_scheduled(&state);

        // The bytes land before the hold runs out, and the watcher reports them.
        std::fs::write(&baseline_path, b"{broken").unwrap();
        state.reload_diagnostics_baseline();
        let message = shown_message(&receiver);
        assert!(message.contains("invalid_file"), "{message}");
        assert!(receiver.try_recv().is_err(), "one save, one announcement");

        // The look finds nothing held and says nothing.
        assert!(!state.recheck_diagnostics_baseline(hold));
        assert!(receiver.try_recv().is_err(), "the empty reading is never announced");
    }

    /// The other side of the hold: a file that is really empty is still reported, once,
    /// when the second look finds it unchanged — never left silent for the life of the
    /// process because its content never moves again.
    #[test]
    fn a_baseline_that_stays_empty_is_announced_once_after_the_hold() {
        let (_dir, baseline_path, mut state, receiver) = healthy_baseline_stand();

        std::fs::write(&baseline_path, b"").unwrap();
        state.reload_diagnostics_baseline();
        assert!(receiver.try_recv().is_err(), "held");
        let hold = the_recheck_is_scheduled(&state);

        state.recheck_diagnostics_baseline(hold);
        let message = shown_message(&receiver);
        assert!(message.contains("invalid_file"), "{message}");

        state.reload_diagnostics_baseline();
        assert!(!state.recheck_diagnostics_baseline(hold));
        assert!(receiver.try_recv().is_err(), "an announced error is not announced again");
    }

    /// Only the hold's own look confirms it. A second reading of the same empty input
    /// before the hold has run out — a watcher that reports one truncation twice — is
    /// not evidence that the file stays empty, only that it still is.
    #[test]
    fn a_second_reading_of_the_same_empty_input_does_not_confirm_it() {
        let (_dir, baseline_path, mut state, receiver) = healthy_baseline_stand();

        std::fs::write(&baseline_path, b"").unwrap();
        state.reload_diagnostics_baseline();
        let hold = the_recheck_is_scheduled(&state);
        state.reload_diagnostics_baseline();
        assert!(receiver.try_recv().is_err(), "a reading inside the hold confirms nothing");
        no_recheck_is_scheduled(&state);

        state.recheck_diagnostics_baseline(hold);
        let message = shown_message(&receiver);
        assert!(message.contains("invalid_file"), "{message}");
        assert!(receiver.try_recv().is_err());
    }

    /// A look belongs to the hold that scheduled it. A hold that ended and a new one
    /// that started before that look arrived must not be confirmed by it: the new hold
    /// is owed the whole wait, not the remainder of the old one.
    #[test]
    fn a_new_hold_is_not_cut_short_by_the_look_an_earlier_one_scheduled() {
        let (_dir, baseline_path, mut state, receiver) = healthy_baseline_stand();
        let valid = std::fs::read(&baseline_path).unwrap();

        std::fs::write(&baseline_path, b"").unwrap();
        state.reload_diagnostics_baseline();
        let earlier = the_recheck_is_scheduled(&state);

        // The baseline is repaired, and the hold is over — its look is still on its way.
        std::fs::write(&baseline_path, &valid).unwrap();
        state.reload_diagnostics_baseline();
        assert!(receiver.try_recv().is_err(), "a repaired baseline announces nothing");

        // A new truncation, a new hold, a look of its own.
        std::fs::write(&baseline_path, b"").unwrap();
        state.reload_diagnostics_baseline();
        let later = the_recheck_is_scheduled(&state);
        assert_ne!(earlier, later, "a hold that starts now is not the one that ended");

        assert!(!state.recheck_diagnostics_baseline(earlier), "the earlier look is dropped");
        assert!(receiver.try_recv().is_err(), "the new hold is not cut short");

        state.recheck_diagnostics_baseline(later);
        let message = shown_message(&receiver);
        assert!(message.contains("invalid_file"), "{message}");
        assert!(receiver.try_recv().is_err());
    }
}

#[cfg(test)]
mod compatibility_mode_tests {
    use super::*;
    use std::sync::Arc;

    /// The mode lives in `Configuration.xml`, which a live session edits like any
    /// metadata file; an input set only at project load would judge the code by the
    /// mode the session started with until the next reload.
    #[test]
    fn a_configuration_xml_edit_rereads_the_compatibility_mode() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = &dir.path().canonicalize().unwrap();
        let cf = root.join("src/cf");
        std::fs::create_dir_all(&cf).unwrap();
        let xml = |mode: &str| {
            format!(
                "<MetaDataObject><Configuration><Properties>\
                 <CompatibilityMode>{mode}</CompatibilityMode>\
                 </Properties></Configuration></MetaDataObject>"
            )
        };
        let xml_path = cf.join("Configuration.xml");
        std::fs::write(&xml_path, xml("Version8_2_13")).unwrap();

        let (sender, _receiver) = crossbeam_channel::unbounded();
        let mut state = GlobalState::new(sender);
        state.init_empty_source_root();
        state.set_workspace_root(root.to_path_buf()).unwrap();
        assert_eq!(
            state.analysis_host.raw_database().compatibility_mode().as_deref(),
            Some("Version8_2_13")
        );

        let changed = xml("Version8_3_17");
        std::fs::write(&xml_path, &changed).unwrap();
        state.vfs.write().set_file_contents(VfsPath::new(xml_path), Some(Arc::from(changed)));
        state.process_changes(false);
        assert_eq!(
            state.analysis_host.raw_database().compatibility_mode().as_deref(),
            Some("Version8_3_17")
        );
    }

    /// `UseOrdinaryFormInManagedApplication` lives there too and is reread the same way.
    #[test]
    fn a_configuration_xml_edit_rereads_the_ordinary_form_setting() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = &dir.path().canonicalize().unwrap();
        let cf = root.join("src/cf");
        std::fs::create_dir_all(&cf).unwrap();
        let xml = |value: &str| {
            format!(
                "<MetaDataObject><Configuration><Properties>\
                 <UseOrdinaryFormInManagedApplication>{value}</UseOrdinaryFormInManagedApplication>\
                 </Properties></Configuration></MetaDataObject>"
            )
        };
        let xml_path = cf.join("Configuration.xml");
        std::fs::write(&xml_path, xml("false")).unwrap();

        let (sender, _receiver) = crossbeam_channel::unbounded();
        let mut state = GlobalState::new(sender);
        state.init_empty_source_root();
        state.set_workspace_root(root.to_path_buf()).unwrap();
        let setting = |state: &GlobalState| {
            state.analysis_host.raw_database().env_options().ordinary_forms_in_managed_app
        };
        assert_eq!(setting(&state), Some(false));

        let changed = xml("true");
        std::fs::write(&xml_path, &changed).unwrap();
        state.vfs.write().set_file_contents(VfsPath::new(xml_path), Some(Arc::from(changed)));
        state.process_changes(false);
        assert_eq!(setting(&state), Some(true));
    }

    /// An edit made while the workspace still loads lands in a batch that skips the
    /// reread; the end-of-load metadata bootstrap reads the file the load ended with.
    #[test]
    fn a_configuration_xml_edit_during_the_initial_load_is_read_when_it_ends() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = &dir.path().canonicalize().unwrap();
        let cf = root.join("src/cf");
        std::fs::create_dir_all(&cf).unwrap();
        let xml = |mode: &str, ordinary: &str| {
            format!(
                "<MetaDataObject><Configuration><Properties>\
                 <CompatibilityMode>{mode}</CompatibilityMode>\
                 <UseOrdinaryFormInManagedApplication>{ordinary}</UseOrdinaryFormInManagedApplication>\
                 </Properties></Configuration></MetaDataObject>"
            )
        };
        let xml_path = cf.join("Configuration.xml");
        std::fs::write(&xml_path, xml("Version8_2_13", "false")).unwrap();

        let (sender, _receiver) = crossbeam_channel::unbounded();
        let mut state = GlobalState::new(sender);
        state.init_empty_source_root();
        state.set_workspace_root(root.to_path_buf()).unwrap();
        let settings = |state: &GlobalState| {
            let db = state.analysis_host.raw_database();
            (
                db.compatibility_mode().as_deref().map(str::to_owned),
                db.env_options().ordinary_forms_in_managed_app,
            )
        };
        assert_eq!(settings(&state), (Some("Version8_2_13".to_owned()), Some(false)));

        let changed = xml("Version8_3_17", "true");
        std::fs::write(&xml_path, &changed).unwrap();
        state.vfs.write().set_file_contents(VfsPath::new(xml_path), Some(Arc::from(changed)));
        state.process_changes(true);
        assert_eq!(settings(&state), (Some("Version8_2_13".to_owned()), Some(false)));

        state.init_source_root();
        state.bootstrap_metadata_substrate();
        assert_eq!(settings(&state), (Some("Version8_3_17".to_owned()), Some(true)));
    }

    /// `<DefaultRunMode>` decides `ordinaryAppSupport` when the project leaves it out;
    /// an edit flips both the diagnostics config and the execution model.
    #[test]
    fn a_configuration_xml_edit_rederives_ordinary_app_support() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = &dir.path().canonicalize().unwrap();
        let cf = root.join("src/cf");
        std::fs::create_dir_all(&cf).unwrap();
        let xml = |mode: &str| {
            format!(
                "<MetaDataObject><Configuration><Properties>\
                 <DefaultRunMode>{mode}</DefaultRunMode>\
                 </Properties></Configuration></MetaDataObject>"
            )
        };
        let xml_path = cf.join("Configuration.xml");
        std::fs::write(&xml_path, xml("OrdinaryApplication")).unwrap();

        let (sender, _receiver) = crossbeam_channel::unbounded();
        let mut state = GlobalState::new(sender);
        state.init_empty_source_root();
        state.set_workspace_root(root.to_path_buf()).unwrap();
        let support = |state: &GlobalState| {
            (
                state.diagnostics_config.ordinary_app_support,
                state.analysis_host.raw_database().env_options().ordinary_app_support,
            )
        };
        assert_eq!(support(&state), (true, true));

        let changed = xml("ManagedApplication");
        std::fs::write(&xml_path, &changed).unwrap();
        state.vfs.write().set_file_contents(VfsPath::new(xml_path), Some(Arc::from(changed)));
        state.process_changes(false);
        assert_eq!(support(&state), (false, false));
    }

    /// An edit made during the initial load is picked up by the end-of-load bootstrap
    /// for the diagnostics config as well as for the execution model.
    #[test]
    fn a_default_run_mode_edit_during_the_initial_load_reaches_both_when_it_ends() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = &dir.path().canonicalize().unwrap();
        let cf = root.join("src/cf");
        std::fs::create_dir_all(&cf).unwrap();
        let xml = |mode: &str| {
            format!(
                "<MetaDataObject><Configuration><Properties>\
                 <DefaultRunMode>{mode}</DefaultRunMode>\
                 </Properties></Configuration></MetaDataObject>"
            )
        };
        let xml_path = cf.join("Configuration.xml");
        std::fs::write(&xml_path, xml("ManagedApplication")).unwrap();

        let (sender, _receiver) = crossbeam_channel::unbounded();
        let mut state = GlobalState::new(sender);
        state.init_empty_source_root();
        state.set_workspace_root(root.to_path_buf()).unwrap();
        let support = |state: &GlobalState| {
            (
                state.diagnostics_config.ordinary_app_support,
                state.analysis_host.raw_database().env_options().ordinary_app_support,
            )
        };
        assert_eq!(support(&state), (false, false));

        let changed = xml("OrdinaryApplication");
        std::fs::write(&xml_path, &changed).unwrap();
        state.vfs.write().set_file_contents(VfsPath::new(xml_path), Some(Arc::from(changed)));
        state.process_changes(true);
        assert_eq!(support(&state), (false, false));

        state.init_source_root();
        state.bootstrap_metadata_substrate();
        assert_eq!(support(&state), (true, true));
    }
}
