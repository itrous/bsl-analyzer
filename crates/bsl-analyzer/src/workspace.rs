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

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct RootLayoutSignature {
    roots: Vec<(PathBuf, Option<bsl_metadata::SourceFormat>, bool, Option<bool>)>,
    rediscovered_config: Option<PathBuf>,
    rediscovered_extensions: Vec<PathBuf>,
    rediscovered_externals: Vec<(PathBuf, bsl_metadata::ExternalObjectKind)>,
    priority_ext_dirs: [bool; 3],
    priority_external_dirs: [bool; 4],
    sibling_search_parent: Option<PathBuf>,
    sibling_descriptors: Vec<PathBuf>,
}

fn try_abs_utf8(path: PathBuf) -> Option<paths::AbsPathBuf> {
    paths::Utf8PathBuf::from_path_buf(path).ok().and_then(|p| paths::AbsPathBuf::try_from(p).ok())
}

fn raw_explicit_extension_roots(project: &Project) -> Vec<PathBuf> {
    let Some(extensions) = project.config.extensions.as_deref() else {
        return Vec::new();
    };
    extensions
        .iter()
        .filter_map(|decl| {
            let raw_str = match decl {
                project_model::ExtensionDecl::Path(p) => p.as_str(),
                project_model::ExtensionDecl::Structured(s) => s.path.as_str(),
            };
            (!raw_str.contains('*')).then(|| project.root.join(raw_str))
        })
        .collect()
}

fn raw_explicit_external_roots(project: &Project) -> Vec<PathBuf> {
    let Some(externals) = project.config.externals.as_deref() else {
        return Vec::new();
    };
    externals.iter().map(|decl| project.root.join(&decl.path)).collect()
}

fn compute_root_layout_signature(
    workspace_root: Option<&Path>,
    project: &Project,
) -> RootLayoutSignature {
    const DESCRIPTOR_SCAN_CAP: u64 = 8 * 1024 * 1024;
    let scoped = bsl_metadata::ScopedFs::new(project.source_exclusions());
    let mut roots = project.source_roots();
    roots.extend(project.semantic_dependency_roots());
    // Also track the raw configured root and raw explicit extension roots (before
    // 1-step EDT `src/` normalization) plus workspace root so a newly added direct
    // `Configuration.xml` above `src/` flips the signature and triggers a live reload.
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
    for raw_path in raw_explicit_extension_roots(project)
        .into_iter()
        .chain(raw_explicit_external_roots(project))
    {
        if !roots.iter().any(|r| r == &raw_path) {
            roots.push(raw_path);
        }
    }
    let (rediscovered_config, rediscovered_extensions, rediscovered_externals) =
        match project.rediscover_topology() {
            Some((cfg, exts, externals)) => (cfg, exts, externals),
            None => {
                let mut exts: Vec<PathBuf> =
                    project.extension_paths().iter().map(|(_, p)| p.clone()).collect();
                exts.sort();
                exts.dedup();
                let externals = project.external_roots_with_kind();
                (project.configuration_path().map(Path::to_path_buf), exts, externals)
            }
        };
    if let Some(ref discovered) = rediscovered_config {
        if !roots.iter().any(|r| r == discovered) {
            roots.push(discovered.clone());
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
    }
    for ext in &rediscovered_extensions {
        if !roots.iter().any(|r| r == ext) {
            roots.push(ext.clone());
        }
    }
    let roots = roots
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
        .collect();
    let priority_ext_dirs = [
        project.root.join("src/cfe").is_dir(),
        project.root.join("cfe").is_dir(),
        project.root.join("Расширения").is_dir(),
    ];
    let priority_external_dirs = [
        project.root.join("src/epf").is_dir(),
        project.root.join("epf").is_dir(),
        project.root.join("src/erf").is_dir(),
        project.root.join("erf").is_dir(),
    ];
    let sibling_search_parent = project.rediscover_edt_sibling_search_parent();
    let sibling_descriptors = project.edt_sibling_descriptor_watch_paths();
    RootLayoutSignature {
        roots,
        rediscovered_config,
        rediscovered_extensions,
        rediscovered_externals,
        priority_ext_dirs,
        priority_external_dirs,
        sibling_search_parent,
        sibling_descriptors,
    }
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
            self.root_layout_signature = RootLayoutSignature::default();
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
        self.set_workspace_root_inner(root, false)?;
        Ok(())
    }

    /// Like [`Self::set_workspace_root`], but refuses to wait out a source pause on the
    /// calling thread. Returns `Ok(false)` when a pause is active or begins while reading
    /// the project, leaving `self` untouched so the event loop can retry once unpaused.
    pub(crate) fn try_set_workspace_root_unless_paused(
        &mut self,
        root: PathBuf,
    ) -> Result<bool, project_model::ProjectError> {
        self.set_workspace_root_inner(root, true)
    }

    fn set_workspace_root_inner(
        &mut self,
        root: PathBuf,
        refuse_pause: bool,
    ) -> Result<bool, project_model::ProjectError> {
        let start = Instant::now();
        tracing::info!(?root, "setting workspace root");
        // The documented pause signal lives at the workspace root, whatever nested source
        // roots the loader scans; cover it before the first project read, and wait for a
        // pause already in force before snapshotting project topology (existence checks
        // during discovery do not go through a gated file read themselves).
        stdx::read_gate::register(&root);
        let _refuse = refuse_pause.then(stdx::read_gate::refuse_pause_on_this_thread);
        if refuse_pause {
            if stdx::read_gate::is_paused_fresh(&root)
                || stdx::read_gate::is_paused_tree(&root)
                || project_model::workspace_config_extends_paused(&root)
                || stdx::read_gate::take_pause_refusal()
            {
                return Ok(false);
            }
        } else {
            stdx::read_gate::wait_until_open(&root, &|| false);
        }

        let project = match project_model::Project::new(&root) {
            Ok(project) => project,
            Err(e) => {
                if refuse_pause && stdx::read_gate::take_pause_refusal() {
                    return Ok(false);
                }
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
        if refuse_pause
            && (stdx::read_gate::take_pause_refusal() || stdx::read_gate::is_paused_fresh(&root))
        {
            return Ok(false);
        }

        let notices: Vec<String> =
            [project.standalone_extension_notice(), project.standalone_external_notice()]
                .into_iter()
                .flatten()
                .collect();
        let legacy_scope_warning = project.legacy_extension_scope_warning();
        let configs_snapshot = ide_db::metadata::WorkspaceConfigsSnapshot::from_project(&project);
        let diagnostics_baseline =
            ide_host_core::diagnostics_baseline::DiagnosticsBaselineSnapshot::load(&project);
        let roots = project.source_roots();
        let exclusions = Arc::new(project.source_exclusions().respelled_under(&roots));
        let colliding_edt_filter = Arc::new(
            project_model::source_set::CollidingEdtFilter::new_in_scope(&roots, &exclusions),
        );
        let root_layout_signature = compute_root_layout_signature(Some(&root), &project);
        if refuse_pause
            && (stdx::read_gate::take_pause_refusal()
                || stdx::read_gate::is_paused_fresh(&root)
                || roots.iter().any(|path| stdx::read_gate::is_paused_fresh(path)))
        {
            return Ok(false);
        }

        project.warn_about_external_discovery_rejections();
        for notice in notices {
            self.show_warning_message(notice);
        }

        self.supersede_call_hierarchy_index(base_db::SourceRootId(0));

        let source_path = project.source_path().to_path_buf();
        let extensions: Vec<(String, PathBuf)> = project.extension_paths().to_vec();

        tracing::info!(
            ?source_path,
            extensions = extensions.len(),
            configuration_found = project.configuration_path().is_some(),
            "loaded project, scanning source path"
        );

        self.colliding_edt_filter = colliding_edt_filter;
        self.source_exclusions = exclusions;
        self.root_layout_signature = root_layout_signature;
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

        if refuse_pause {
            self.apply_view_configs_or_defer();
        } else {
            self.update_diagnostics_config();
            self.update_features_config();
        }
        // `[analysis].diff_base` may have (dis)appeared with the (re)loaded
        // config: rebuild the vendor-diff scope in the background.
        self.request_scope_rebuild();
        self.maybe_spawn_scope_build();
        self.warn_author_filter_unsupported();

        self.configure_loader();
        if refuse_pause && stdx::read_gate::take_pause_refusal() {
            self.pending_paused_config_reload = true;
        }

        tracing::info!(
            elapsed_ms = start.elapsed().as_millis() as u64,
            "set_workspace_root complete (loader running async)",
        );
        Ok(true)
    }

    pub(crate) fn configure_loader(&mut self) {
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
            .filter_map(try_abs_utf8)
            .collect();
        config_files.sort();
        config_files.dedup();
        let watch_only_files = self.watch_only_files();

        let include = project.source_roots().into_iter().filter_map(try_abs_utf8).collect();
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
        let dependencies: Vec<_> =
            project.semantic_dependency_roots().into_iter().filter_map(try_abs_utf8).collect();
        if !dependencies.is_empty() {
            load.push(loader::Entry::Directories(loader::Directories {
                extensions: Vec::new(),
                include: dependencies,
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
        if !watch_only_files.is_empty() {
            load.push(loader::Entry::WatchOnlyFiles(watch_only_files));
            watch.push(load.len() - 1);
        }
        let source_roots = project.source_roots();
        let resolved_source_roots = project_model::resolve_root_paths(&source_roots);
        let mut sibling_parent_dirs: Vec<paths::AbsPathBuf> = Vec::new();
        let mut resolved_watch_dirs: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
        let mut push_watch_dir = |dir: PathBuf| {
            if project_model::is_path_covered_by_roots(&dir, &source_roots, &resolved_source_roots)
                || self.source_exclusions.is_excluded_resolved(&dir)
            {
                return;
            }
            let resolved = stdx::path_exclusion::resolve_as_far_as_it_goes(&dir);
            // Deduplicate only case-variant spellings of the same logical path (e.g. `src`
            // vs `SRC` on case-insensitive volumes) so distinct symlink paths like
            // `src -> cfe` or `epf/P -> ../erf/P` keep their own container roles.
            let same_case_variant = resolved.as_ref().is_some_and(|res| {
                resolved_watch_dirs.iter().any(|(existing, existing_res)| {
                    existing_res.as_ref() == Some(res)
                        && project_model::is_same_path_case_variant(existing, &dir)
                })
            });
            if same_case_variant {
                return;
            }
            if let Some(abs) = try_abs_utf8(dir.clone()) {
                if !sibling_parent_dirs.contains(&abs) {
                    sibling_parent_dirs.push(abs);
                    resolved_watch_dirs.push((dir, resolved));
                }
            }
        };
        // When zero-config extension discovery is active, also watch `workspace_root`,
        // existing `workspace_root/src`, and existing priority extension containers
        // (`src/cfe`, `cfe`, `Расширения`) non-recursively when not already covered by
        // `source_roots`, so creating/removing priority dirs AND adding new extensions
        // inside an empty or existing priority dir both deliver live events.
        if project.config.extensions.is_none() || project.config.externals.is_none() {
            if let Some(ws) = self.workspace_root.as_deref() {
                let scoped = bsl_metadata::ScopedFs::new(&self.source_exclusions);
                let mut watch_dirs = vec![ws.to_path_buf()];
                if bsl_conventions::DirTree::kind_of(&scoped, &ws.join("src"))
                    == Some(bsl_conventions::EntryKind::Dir)
                {
                    if let Some(ws_src) =
                        bsl_conventions::find_stored_child_ci_in(&scoped, ws, "src")
                    {
                        watch_dirs.push(ws_src);
                    }
                }
                if project.config.extensions.is_none() {
                    watch_dirs.extend([ws.join("src/cfe"), ws.join("cfe"), ws.join("Расширения")]);
                }
                if project.config.externals.is_none() {
                    watch_dirs.extend([
                        ws.join("src/epf"),
                        ws.join("epf"),
                        ws.join("src/erf"),
                        ws.join("erf"),
                    ]);
                }
                for dir in watch_dirs {
                    if dir.is_dir() {
                        push_watch_dir(dir);
                    }
                }
            }
        }
        for dir in project.edt_external_watch_dirs() {
            push_watch_dir(dir);
        }
        if let Some(dir) = project.edt_sibling_search_parent() {
            push_watch_dir(dir.to_path_buf());
        }
        if !sibling_parent_dirs.is_empty() {
            load.push(loader::Entry::WatchOnlyDirs(sibling_parent_dirs));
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

    /// Out-of-`src/` topology marker files to observe without loading their bytes:
    /// both direct markers (`Configuration.xml` and `Configuration/Configuration.mdo`)
    /// above raw roots normalized into `src/`, sibling EDT `DT-INF/PROJECT.PMF`
    /// manifests, and descriptors of matching sibling EDT projects.
    fn topology_watch_only_paths(&self) -> Vec<PathBuf> {
        let (Some(root), Some(project)) = (&self.workspace_root, &self.project) else {
            return Vec::new();
        };
        let scoped = bsl_metadata::ScopedFs::new(&self.source_exclusions);
        let source_roots = project.source_roots();
        let resolved_source_roots = project_model::resolve_root_paths(&source_roots);
        let mut paths_out = Vec::new();
        let raw_root = project
            .config
            .configuration_root
            .as_deref()
            .map(|raw| project.root.join(raw))
            .unwrap_or_else(|| root.clone());
        // Also watch parent directories of any loaded extension normalized into `src/`
        // (including `src/cfe`, `cfe`, `Расширения`, and glob-expanded roots) so adding a
        // direct `Configuration.xml` or `Configuration/Configuration.mdo` above `src/`
        // delivers a live WatchOnly event.
        let src_normalized_parents: Vec<PathBuf> = project
            .extension_paths()
            .iter()
            .chain(project.external_paths().iter())
            .filter_map(|(_, ext_path)| {
                let is_src = ext_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case("src"));
                is_src.then(|| ext_path.parent().map(Path::to_path_buf)).flatten()
            })
            .collect();
        // Also watch existing descriptorless child directories inside priority extension
        // containers (`src/cfe`, `cfe`, `Расширения`) when zero-config discovery is active
        // so writing `cfe/New/Configuration.xml` into an already-present `cfe/New/` emits WatchOnly.
        let mut priority_container_children = Vec::new();
        if project.config.extensions.is_none() {
            for rel in ["src/cfe", "cfe", "Расширения"] {
                let container = root.join(rel);
                if container.is_dir()
                    && !project_model::is_path_covered_by_roots(
                        &container,
                        &source_roots,
                        &resolved_source_roots,
                    )
                    && !self.source_exclusions.is_excluded_resolved(&container)
                {
                    if let Ok(entries) = std::fs::read_dir(&container) {
                        for entry in entries.flatten() {
                            let child = entry.path();
                            if child.is_dir()
                                && !project_model::is_path_covered_by_roots(
                                    &child,
                                    &source_roots,
                                    &resolved_source_roots,
                                )
                                && !self.source_exclusions.is_excluded_resolved(&child)
                            {
                                priority_container_children.push(child);
                            }
                        }
                    }
                }
            }
        }
        for candidate_raw in std::iter::once(raw_root)
            .chain(raw_explicit_extension_roots(project))
            .chain(raw_explicit_external_roots(project))
            .chain(src_normalized_parents)
            .chain(priority_container_children)
        {
            if !project_model::is_path_covered_by_roots(
                &candidate_raw,
                &source_roots,
                &resolved_source_roots,
            ) {
                let src_dir =
                    bsl_conventions::find_stored_child_ci_in(&scoped, &candidate_raw, "src")
                        .unwrap_or_else(|| candidate_raw.join("src"));
                for probe_root in [candidate_raw, src_dir] {
                    if project_model::is_path_covered_by_roots(
                        &probe_root,
                        &source_roots,
                        &resolved_source_roots,
                    ) {
                        continue;
                    }
                    let direct_xml = bsl_conventions::find_stored_child_ci_in(
                        &scoped,
                        &probe_root,
                        bsl_conventions::ConventionalName::ConfigurationXml.canonical(),
                    )
                    .unwrap_or_else(|| {
                        probe_root
                            .join(bsl_conventions::ConventionalName::ConfigurationXml.canonical())
                    });
                    paths_out.push(direct_xml);
                    let cfg_dir = bsl_conventions::find_stored_child_ci_in(
                        &scoped,
                        &probe_root,
                        bsl_conventions::ConventionalName::Configuration.canonical(),
                    )
                    .unwrap_or_else(|| {
                        probe_root
                            .join(bsl_conventions::ConventionalName::Configuration.canonical())
                    });
                    let direct_mdo = bsl_conventions::find_stored_child_ci_in(
                        &scoped,
                        &cfg_dir,
                        bsl_conventions::ConventionalName::ConfigurationMdo.canonical(),
                    )
                    .unwrap_or_else(|| {
                        cfg_dir
                            .join(bsl_conventions::ConventionalName::ConfigurationMdo.canonical())
                    });
                    paths_out.push(direct_mdo);
                }
            }
        }
        paths_out.extend(project.edt_sibling_manifest_watch_paths());
        paths_out.extend(project.edt_sibling_descriptor_watch_paths());
        paths_out.extend(project.external_container_descriptor_watch_paths());
        // Check the containing directory rather than resolving a final-component file
        // symlink: replacing a symlink whose target lies inside `source_roots` still
        // mutates its outside parent directory and requires a WatchOnly watch.
        paths_out.retain(|path| {
            !path.parent().is_some_and(|parent| {
                project_model::is_path_covered_by_roots(
                    parent,
                    &source_roots,
                    &resolved_source_roots,
                )
            }) && !self.source_exclusions.is_excluded_resolved(path)
        });
        paths_out.sort();
        paths_out.dedup();
        paths_out
    }

    fn watch_only_files(&self) -> Vec<paths::AbsPathBuf> {
        let mut files = self.baseline_watch_files();
        for path in self.topology_watch_only_paths() {
            if let Some(abs) = try_abs_utf8(path) {
                files.push(abs);
            }
        }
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

            if !is_bsl_path {
                continue;
            }

            if change_is_structural {
                call_hierarchy_structural_file_ids.push(file.file_id);
            } else if text.is_some() {
                call_hierarchy_body_edits.push(file.file_id);
            }

            let Some(text) = text else {
                // `Deleted` rather than `Unreadable`: the VFS reports both as
                // absent text, and the batch removes the file from every consumer's
                // reach before publishing the updated root.
                source_changes
                    .push(ide_host_core::SourceBatchChange::Remove { file_id: file.file_id });
                continue;
            };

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
            let source = if is_open {
                Some(ide_host_core::BatchTextSource::Overlay(text))
            } else {
                Some(ide_host_core::BatchTextSource::Disk(text))
            };
            source_changes.push(ide_host_core::SourceBatchChange::Upsert {
                file_id: file.file_id,
                path,
                source,
            });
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
                        || bsl_metadata::source_layout::is_edt_project_manifest_path(path)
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
            // A CommonModule body appearing/disappearing can flip its EDT binary
            // `is_protected()` state in the disk-loaded configuration cache.
            self.analysis_host
                .raw_database_mut()
                .bump_config_for_paths(paths.iter().map(PathBuf::as_path));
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
        let old_watch = self.watch_only_files();
        let snapshot =
            ide_host_core::diagnostics_baseline::DiagnosticsBaselineSnapshot::load_reusing(
                project,
                &self.diagnostics_baseline,
            );
        let changed = snapshot.epoch() != old_epoch;
        self.install_diagnostics_baseline_confirming(snapshot, confirming);
        let new_watch = self.watch_only_files();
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

        let mut descendants: Vec<(FileId, VfsPath)> = Vec::new();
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
                    descendants.push((file_id, vfs_path.clone()));
                }
            }
        }

        let mut direct_removals: Vec<ide_host_core::SourceBatchChange> = Vec::new();
        if !descendants.is_empty() {
            let mut vfs = self.vfs.write();
            for (file_id, vfs_path) in &descendants {
                if vfs.exists(*file_id) {
                    vfs.set_file_contents(vfs_path.clone(), None);
                } else {
                    // Files registered directly in Salsa without VFS text (e.g.
                    // `ProtectedBinary` or `Unreadable` bodies) never emit a VFS
                    // `Change::Delete` on `set_file_contents(None)`: remove them directly.
                    direct_removals
                        .push(ide_host_core::SourceBatchChange::Remove { file_id: *file_id });
                }
            }
        }

        self.analysis_host.request_cancellation();
        if !direct_removals.is_empty() {
            ide_host_core::apply_source_batch(
                self.analysis_host.raw_database_mut(),
                SourceRootId(0),
                direct_removals,
            );
        }
        self.analysis_host
            .raw_database_mut()
            .bump_config_for_paths(removed.iter().map(|p| p.as_ref()));
        self.supersede_call_hierarchy_index(SourceRootId(0));

        // Apply the tombstones. We always invalidated a config root above, which
        // `ChangeOutcome` does not reflect, so a refresh is warranted regardless.
        self.process_changes(false);
        true
    }

    /// Whether any directory that [`Project`] read or listed to discover the active
    /// source roots is temporarily unreadable with a non-`NotFound` error (e.g.
    /// `EACCES` on `000` or `0111`). Used to avoid rebuilding `Project` and pruning
    /// roots while discovery cannot read their containers, without inspecting unrelated
    /// directories or unused declarations.
    pub(crate) fn has_unreadable_source_root(&self) -> bool {
        let Some(project) = &self.project else { return false };
        let is_transient_dir_error = |err: &std::io::Error| {
            !matches!(err.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory)
        };
        let unreadable_dir = |dir: &Path| match std::fs::metadata(dir) {
            Ok(meta) => {
                meta.is_dir()
                    && std::fs::read_dir(dir).is_err_and(|err| is_transient_dir_error(&err))
            }
            Err(err) => is_transient_dir_error(&err),
        };
        project.discovery_dirs().iter().any(|dir| unreadable_dir(dir))
    }

    /// Reconcile deletions that happened during an unobserved loader window: tombstone
    /// every closed file in `SourceRoot` that is provably absent (`ErrorKind::NotFound`,
    /// ignoring transient errors such as `PermissionDenied`), and invalidate stale request
    /// origins for any open document whose backing file disappeared while preserving its
    /// authoritative editor buffer.
    pub(crate) fn prune_missing_closed_files(&mut self) -> bool {
        use base_db::{SourceDatabase, SourceRootId};

        let open_missing: Vec<_> = self
            .mem_docs
            .uris()
            .into_iter()
            .filter(|uri| {
                uri.to_file_path().ok().is_some_and(|path| {
                    std::fs::metadata(&path)
                        .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
                })
            })
            .collect();
        for uri in &open_missing {
            self.mem_docs.invalidate_identity(uri);
        }

        let preserve_missing = |file_id: FileId, path: &Path| {
            self.pending_closed_rekeys
                .iter()
                .any(|(id, pending, preserve)| *preserve && (*id == file_id || pending == path))
        };

        let mut missing: Vec<(FileId, VfsPath)> = Vec::new();
        let mut seen: HashSet<FileId> = HashSet::new();
        {
            let db = self.analysis_host.raw_database();
            let source_root = db.source_root_input(SourceRootId(0)).root(db);
            let file_set = source_root.file_set();
            for file_id in file_set.iter() {
                if self.open_files.contains(&file_id) || !seen.insert(file_id) {
                    continue;
                }
                let Some(vfs_path) = file_set.path_for_file(&file_id) else { continue };
                if self.is_open_document_path(vfs_path.as_path(), vfs_path)
                    || preserve_missing(file_id, vfs_path.as_path())
                {
                    continue;
                }
                if std::fs::metadata(vfs_path.as_path())
                    .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
                {
                    missing.push((file_id, vfs_path.clone()));
                }
            }
        }
        {
            let vfs = self.vfs.read();
            for raw_id in 0..vfs.num_file_ids() {
                let file_id = FileId(raw_id);
                if self.open_files.contains(&file_id)
                    || !vfs.exists(file_id)
                    || !seen.insert(file_id)
                {
                    continue;
                }
                let vfs_path = vfs.file_path(file_id);
                if self.is_open_document_path(vfs_path.as_path(), vfs_path)
                    || preserve_missing(file_id, vfs_path.as_path())
                {
                    continue;
                }
                if std::fs::metadata(vfs_path.as_path())
                    .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
                {
                    missing.push((file_id, vfs_path.clone()));
                }
            }
        }

        if missing.is_empty() {
            return !open_missing.is_empty();
        }

        let mut direct_removals: Vec<ide_host_core::SourceBatchChange> = Vec::new();
        {
            let mut vfs = self.vfs.write();
            for (file_id, vfs_path) in &missing {
                if vfs.exists(*file_id) {
                    vfs.set_file_contents(vfs_path.clone(), None);
                } else {
                    direct_removals
                        .push(ide_host_core::SourceBatchChange::Remove { file_id: *file_id });
                }
            }
        }

        self.analysis_host.request_cancellation();
        if !direct_removals.is_empty() {
            ide_host_core::apply_source_batch(
                self.analysis_host.raw_database_mut(),
                SourceRootId(0),
                direct_removals,
            );
        }
        self.analysis_host
            .raw_database_mut()
            .bump_config_for_paths(missing.iter().map(|(_, p)| p.as_path()));
        self.supersede_call_hierarchy_index(SourceRootId(0));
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
        if self.has_unreadable_source_root() {
            // Keep the pending reload so a config edit (such as `extensions = []`) that
            // arrived while a container was transiently unreadable still takes effect once
            // access returns.
            self.pending_paused_config_reload = true;
            return false;
        }
        self.pending_paused_config_reload = false;
        self.config_reload_attempts += 1;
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
        if self.has_unreadable_source_root() {
            return false;
        }
        let live = compute_root_layout_signature(self.workspace_root.as_deref(), project);
        if live != self.root_layout_signature {
            return true;
        }
        // Also compare rediscovered configuration & extensions against what `project`
        // actually loaded, catching disk drift between `Project::new` and signature capture
        // (e.g. `adopt_shared_project` installing a snapshot whose `Base-Project` changed)
        // or a configured root's `src/` descriptor appearing when a fallback base was active.
        if live.rediscovered_config.as_deref() != project.configuration_path() {
            return true;
        }
        let mut loaded: Vec<PathBuf> =
            project.extension_paths().iter().map(|(_, p)| p.clone()).collect();
        loaded.sort();
        loaded.dedup();
        let loaded_externals = project.external_roots_with_kind();
        live.rediscovered_extensions != loaded || live.rediscovered_externals != loaded_externals
    }

    /// Take every BSL file the exclusions now cover out of the VFS and the source root,
    /// open ones included: the editor keeps its buffer, but the file stops being
    /// analysed, and its pending work and published diagnostics are withdrawn. Done
    /// directly rather than left to file events — nothing on disk changed, so none
    /// arrive. A watch-only registration (metadata XML) is dropped without a change
    /// event: a tombstone would route it into the BSL source root, and the metadata
    /// rebuild the reload triggers no longer discovers it.
    pub(crate) fn evict_excluded_sources(&mut self) {
        let colliding_edt = self.colliding_edt_filter();
        if self.source_exclusions.is_empty() && colliding_edt.is_empty() {
            return;
        }
        let mut resolved = stdx::path_exclusion::ResolvedDirs::default();
        let client_named = self.client_named_excluded_paths();
        let (excluded, watch_only): (Vec<VfsEntry>, Vec<VfsEntry>) = {
            use base_db::SourceDatabase as _;
            let vfs = self.vfs.read();
            let db = self.analysis_host.raw_database();
            (0..vfs.num_file_ids())
                .map(FileId)
                .filter(|&file_id| vfs.exists(file_id) || db.file_is_unread(file_id))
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
        let mut direct_removals: Vec<ide_host_core::SourceBatchChange> = Vec::new();
        let mut vfs_changed = false;
        {
            let mut vfs = self.vfs.write();
            for (file_id, path) in excluded {
                if vfs.exists(file_id) {
                    vfs.set_file_contents(path, None);
                    vfs_changed = true;
                } else {
                    direct_removals.push(ide_host_core::SourceBatchChange::Remove { file_id });
                }
            }
        }
        if !direct_removals.is_empty() {
            self.analysis_host.request_cancellation();
            ide_host_core::apply_source_batch(
                self.analysis_host.raw_database_mut(),
                base_db::BSL_SOURCE_ROOT,
                direct_removals,
            );
        }
        if vfs_changed {
            self.process_changes(!self.vfs_done);
        }
    }

    /// Put open documents the exclusions no longer cover back into analysis, with
    /// the editor's buffer as their text: an unsaved buffer stays more authoritative
    /// than the disk it was kept out of while excluded.
    pub(crate) fn readmit_open_documents(&mut self) {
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
            let mut direct_removals: Vec<ide_host_core::SourceBatchChange> = Vec::new();
            let mut vfs_changed = false;
            {
                let mut vfs = self.vfs.write();
                for (file_id, path) in stale_bsl {
                    if vfs.exists(file_id) {
                        vfs.set_file_contents(path, None);
                        vfs_changed = true;
                    } else {
                        direct_removals.push(ide_host_core::SourceBatchChange::Remove { file_id });
                    }
                }
            }
            if !direct_removals.is_empty() {
                ide_host_core::apply_source_batch(
                    self.analysis_host.raw_database_mut(),
                    SourceRootId(0),
                    direct_removals,
                );
            }
            if vfs_changed {
                self.process_changes(!self.vfs_done);
            }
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
            if !vfs.exists(file_id) && !self.analysis_host.raw_database().file_is_unread(file_id) {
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

    #[test]
    fn root_layout_signature_tracks_raw_explicit_edt_extension_before_src_normalization() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("cf/src/Configuration")).unwrap();
        std::fs::write(
            root.join("cf/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Base</name></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::create_dir_all(root.join("ext_a/src/Configuration")).unwrap();
        std::fs::write(
            root.join("ext_a/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>ExtA</name><configurationExtensionPurpose>AddOn</configurationExtensionPurpose></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::write(
            root.join("bsl-analyzer.toml"),
            "[source]\nroot = \"cf\"\nextensions = [\"ext_a\"]\n",
        )
        .unwrap();
        let project = Project::new(root).unwrap();
        assert_eq!(project.extension_paths(), &[("ext_a".into(), root.join("ext_a/src"))]);
        let sig_before = compute_root_layout_signature(Some(root), &project);
        // Live LSP reload: GlobalState watches ext_a/Configuration.xml and switches ext_a to Designer.
        let (sender, _receiver) = crossbeam_channel::unbounded();
        let mut state = GlobalState::new(sender);
        state.init_empty_source_root();
        state.set_workspace_root(root.to_path_buf()).unwrap();
        assert_eq!(
            state.project.as_ref().unwrap().extension_paths(),
            &[("ext_a".into(), root.join("ext_a/src"))]
        );
        // Deleting and restoring ext_a/src/Configuration/Configuration.mdo must flip the
        // layout signature so live LSP recovers the explicit extension after temporary deletion.
        let ext_src_mdo = root.join("ext_a/src/Configuration/Configuration.mdo");
        let ext_src_mdo_xml = std::fs::read_to_string(&ext_src_mdo).unwrap();
        std::fs::remove_file(&ext_src_mdo).unwrap();
        assert!(state.reload_project_config());
        assert!(state.project.as_ref().unwrap().extension_paths().is_empty());
        std::fs::write(&ext_src_mdo, &ext_src_mdo_xml).unwrap();
        assert_eq!(Project::new(root).unwrap().extension_paths().len(), 1);
        assert!(
            state.root_layout_signature_changed(),
            "restoring deleted explicit EDT extension descriptor must flip layout signature"
        );
        assert!(state.reload_project_config());
        assert_eq!(
            state.project.as_ref().unwrap().extension_paths(),
            &[("ext_a".into(), root.join("ext_a/src"))]
        );
        // Adding a direct Configuration.xml above ext_a/src flips the layout signature and reloads.
        let ext_xml_path = root.join("ext_a/Configuration.xml");
        let ext_xml = "<MetaDataObject><Configuration><Properties><Name>ExtA</Name><ConfigurationExtensionPurpose>AddOn</ConfigurationExtensionPurpose></Properties></Configuration></MetaDataObject>";
        std::fs::write(&ext_xml_path, ext_xml).unwrap();
        let sig_after = compute_root_layout_signature(Some(root), &project);
        assert_ne!(sig_before, sig_after);
        state.vfs.write().set_file_contents(VfsPath::new(ext_xml_path), Some(Arc::from(ext_xml)));
        state.process_changes(false);
        assert_eq!(
            state.project.as_ref().unwrap().extension_paths(),
            &[("ext_a".into(), root.join("ext_a"))]
        );

        // Changing Base-Project in sibling DT-INF/PROJECT.PMF flips signature and detaches extension live.
        let pmf_dir = stdx::test_temp::tempdir().unwrap();
        let pmf_root = pmf_dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(pmf_root.join("erp_cf/src/Configuration")).unwrap();
        std::fs::write(
            pmf_root.join("erp_cf/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>ERP</name></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::create_dir_all(pmf_root.join("erp_cfe_patch/DT-INF")).unwrap();
        std::fs::create_dir_all(pmf_root.join("erp_cfe_patch/src/Configuration")).unwrap();
        let pmf_path = pmf_root.join("erp_cfe_patch/DT-INF/PROJECT.PMF");
        std::fs::write(&pmf_path, "Base-Project: erp_cf\n").unwrap();
        std::fs::write(
            pmf_root.join("erp_cfe_patch/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Fix</name><objectBelonging>Adopted</objectBelonging></mdclass:Configuration>"#,
        )
        .unwrap();
        let pmf_proj = Project::new(&pmf_root).unwrap();
        assert_eq!(pmf_proj.extension_paths().len(), 1);
        let pmf_sig_before = compute_root_layout_signature(Some(&pmf_root), &pmf_proj);
        let (sender2, _receiver2) = crossbeam_channel::unbounded();
        let mut pmf_state = GlobalState::new(sender2);
        pmf_state.init_empty_source_root();
        pmf_state.set_workspace_root(pmf_root.clone()).unwrap();
        assert_eq!(pmf_state.project.as_ref().unwrap().extension_paths().len(), 1);
        assert!(pmf_proj.edt_sibling_manifest_watch_paths().contains(&pmf_path));
        std::fs::write(&pmf_path, "Base-Project: other_cf\n").unwrap();
        // Adopting an already-built Project after Base-Project drifted on disk must still
        // report root_layout_signature_changed() == true instead of masking the drift.
        pmf_state.adopt_shared_project(pmf_root.clone(), pmf_proj.clone());
        assert_eq!(pmf_state.project.as_ref().unwrap().extension_paths().len(), 1);
        assert!(Project::new(&pmf_root).unwrap().extension_paths().is_empty());
        assert!(
            pmf_state.root_layout_signature_changed(),
            "adopting a project after Base-Project drifted on disk must detect the stale extension list"
        );
        assert_ne!(pmf_sig_before, compute_root_layout_signature(Some(&pmf_root), &pmf_proj));
        pmf_state
            .vfs
            .write()
            .set_file_contents(VfsPath::new(pmf_path), Some(Arc::from("Base-Project: other_cf\n")));
        pmf_state.process_changes(false);
        assert!(pmf_state.project.as_ref().unwrap().extension_paths().is_empty());

        // Disabled sibling extension descriptor stays watched via watch_only_files so restoring
        // Configuration.mdo without touching PROJECT.PMF delivers a real WatchOnly event and
        // re-attaches the extension.
        let pmf_restore_path = pmf_root.join("erp_cfe_patch/DT-INF/PROJECT.PMF");
        let ext_mdo_path = pmf_root.join("erp_cfe_patch/src/Configuration/Configuration.mdo");
        let ext_mdo_text = std::fs::read_to_string(&ext_mdo_path).unwrap();
        std::fs::write(&pmf_restore_path, "Base-Project: erp_cf\n").unwrap();
        pmf_state.set_workspace_root(pmf_root.clone()).unwrap();
        assert_eq!(pmf_state.project.as_ref().unwrap().extension_paths().len(), 1);
        let drain_until_finished = |state: &GlobalState| {
            let target_version = state.vfs_progress_config_version;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let mut saw_finished = false;
            while std::time::Instant::now() < deadline {
                let msg =
                    match state.loader_receiver.recv_timeout(std::time::Duration::from_millis(200))
                    {
                        Ok(msg) => msg,
                        Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
                        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                    };
                if matches!(
                    msg,
                    vfs::loader::Message::Progress {
                        n_done: vfs::loader::LoadingProgress::Finished,
                        config_version,
                        ..
                    } if config_version == target_version
                ) {
                    saw_finished = true;
                    break;
                }
            }
            assert!(saw_finished, "expected Finished for config_version {target_version}");
            while state.loader_receiver.try_recv().is_ok() {}
        };
        drain_until_finished(&pmf_state);
        pmf_state.vfs.write().set_file_contents(
            VfsPath::new(ext_mdo_path.clone()),
            Some(Arc::from(ext_mdo_text.clone())),
        );
        pmf_state.process_changes(false);
        std::fs::remove_file(&ext_mdo_path).unwrap();
        pmf_state.vfs.write().set_file_contents(VfsPath::new(ext_mdo_path.clone()), None);
        pmf_state.process_changes(false);
        assert!(pmf_state.project.as_ref().unwrap().extension_paths().is_empty());
        assert!(
            pmf_state
                .watch_only_files()
                .iter()
                .any(|p| AsRef::<std::path::Path>::as_ref(p) == ext_mdo_path.as_path()),
            "disabled sibling descriptor must remain watched in watch_only_files"
        );
        drain_until_finished(&pmf_state);
        // Restore Configuration.mdo without touching PROJECT.PMF: real NotifyHandle emits WatchOnly.
        std::fs::write(&ext_mdo_path, &ext_mdo_text).unwrap();
        let mut saw_restored_watch_only = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            let Ok(msg) =
                pmf_state.loader_receiver.recv_timeout(std::time::Duration::from_millis(200))
            else {
                continue;
            };
            if let vfs::loader::Message::WatchOnly { files } = msg {
                if files
                    .iter()
                    .any(|p| AsRef::<std::path::Path>::as_ref(p) == ext_mdo_path.as_path())
                {
                    saw_restored_watch_only = true;
                    break;
                }
            }
        }
        assert!(
            saw_restored_watch_only,
            "restoring disabled sibling Configuration.mdo must emit WatchOnly without touching PMF"
        );
        assert!(pmf_state.root_layout_signature_changed());
        assert!(pmf_state.reload_project_config());
        // Duplicate physical alias in explicit `extensions` must NOT trigger false layout drift.
        let alias_dir = stdx::test_temp::tempdir().unwrap();
        let alias_root = alias_dir.path();
        std::fs::create_dir_all(alias_root.join("cf/src/Configuration")).unwrap();
        std::fs::write(
            alias_root.join("cf/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Base</name></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::create_dir_all(alias_root.join("ext_a/src/Configuration")).unwrap();
        std::fs::write(
            alias_root.join("ext_a/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>ExtA</name><configurationExtensionPurpose>AddOn</configurationExtensionPurpose></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::write(
            alias_root.join("bsl-analyzer.toml"),
            "[source]\nroot = \"cf\"\nextensions = [\"ext_a\", \"ext_a/../ext_a\"]\n",
        )
        .unwrap();
        let (s_alias, _r_alias) = crossbeam_channel::unbounded();
        let mut st_alias = GlobalState::new(s_alias);
        st_alias.init_empty_source_root();
        st_alias.set_workspace_root(alias_root.to_path_buf()).unwrap();
        assert_eq!(st_alias.project.as_ref().unwrap().extension_paths().len(), 1);
        assert!(
            !st_alias.root_layout_signature_changed(),
            "deduplicated physical aliases in explicit extensions must not loop reloads"
        );

        // Configured [source].root falling back to an existing base must flip signature when
        // the configured root's EDT `src/` descriptor later appears.
        let fb_dir = stdx::test_temp::tempdir().unwrap();
        let fb_root = fb_dir.path();
        std::fs::create_dir_all(fb_root.join("old")).unwrap();
        std::fs::write(fb_root.join("old/Configuration.xml"), "<Configuration/>").unwrap();
        std::fs::create_dir_all(fb_root.join("new/src/Configuration")).unwrap();
        std::fs::write(
            fb_root.join("bsl-analyzer.toml"),
            "[source]\nroot = \"new\"\nextensions = []\n",
        )
        .unwrap();
        let (s_fb, _r_fb) = crossbeam_channel::unbounded();
        let mut st_fb = GlobalState::new(s_fb);
        st_fb.init_empty_source_root();
        st_fb.set_workspace_root(fb_root.to_path_buf()).unwrap();
        assert_eq!(
            st_fb.project.as_ref().unwrap().configuration_path(),
            Some(fb_root.join("old").as_path())
        );
        std::fs::write(
            fb_root.join("new/src/Configuration/Configuration.mdo"),
            r#"<m:Configuration xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>N</name></m:Configuration>"#,
        )
        .unwrap();
        assert_eq!(
            Project::new(fb_root).unwrap().configuration_path(),
            Some(fb_root.join("new/src").as_path())
        );
        assert!(
            st_fb.root_layout_signature_changed(),
            "appearing EDT src/ descriptor of configured root must flip signature over fallback base"
        );

        // Creating an empty priority `cfe/` directory disables sibling Base-Project discovery
        // and delivers a live WatchOnly notification so LSP reloads immediately.
        let prio_dir = stdx::test_temp::tempdir().unwrap();
        let prio_root = prio_dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(prio_root.join("erp_cf/src/Configuration")).unwrap();
        std::fs::write(
            prio_root.join("erp_cf/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>ERP</name></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::create_dir_all(prio_root.join("erp_cfe_patch/DT-INF")).unwrap();
        std::fs::create_dir_all(prio_root.join("erp_cfe_patch/src/Configuration")).unwrap();
        std::fs::write(
            prio_root.join("erp_cfe_patch/DT-INF/PROJECT.PMF"),
            "Base-Project: erp_cf\n",
        )
        .unwrap();
        std::fs::write(
            prio_root.join("erp_cfe_patch/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Fix</name><objectBelonging>Adopted</objectBelonging></mdclass:Configuration>"#,
        )
        .unwrap();
        let (s_pr, _r_pr) = crossbeam_channel::unbounded();
        let mut st_pr = GlobalState::new(s_pr);
        st_pr.init_empty_source_root();
        st_pr.set_workspace_root(prio_root.clone()).unwrap();
        drain_until_finished(&st_pr);
        assert_eq!(st_pr.project.as_ref().unwrap().extension_paths().len(), 1);
        let cfe_dir = prio_root.join("cfe");
        std::fs::create_dir(&cfe_dir).unwrap();
        assert!(Project::new(&prio_root).unwrap().extension_paths().is_empty());
        let mut saw_cfe_watch = false;
        let deadline_pr = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline_pr {
            let Ok(msg) = st_pr.loader_receiver.recv_timeout(std::time::Duration::from_millis(200))
            else {
                continue;
            };
            if let vfs::loader::Message::WatchOnly { files } = msg {
                if files.iter().any(|p| AsRef::<std::path::Path>::as_ref(p) == cfe_dir.as_path()) {
                    saw_cfe_watch = true;
                    break;
                }
            }
        }
        assert!(saw_cfe_watch, "creating priority cfe/ dir must emit WatchOnly");
        assert!(st_pr.root_layout_signature_changed());
        assert!(st_pr.reload_project_config());
        assert!(st_pr.project.as_ref().unwrap().extension_paths().is_empty());

        // Adding a new extension inside the now-active empty priority `cfe/` dir emits WatchOnly.
        drain_until_finished(&st_pr);
        let new_cfe_xml = prio_root.join("cfe/New/Configuration.xml");
        std::fs::create_dir_all(new_cfe_xml.parent().unwrap()).unwrap();
        std::fs::write(
            &new_cfe_xml,
            "<MetaDataObject><Configuration><Properties><Name>New</Name><ConfigurationExtensionPurpose>AddOn</ConfigurationExtensionPurpose></Properties></Configuration></MetaDataObject>",
        )
        .unwrap();
        assert_eq!(Project::new(&prio_root).unwrap().extension_paths().len(), 1);
        let mut saw_new_cfe = false;
        let deadline_new_cfe = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline_new_cfe {
            let Ok(msg) = st_pr.loader_receiver.recv_timeout(std::time::Duration::from_millis(200))
            else {
                continue;
            };
            if let vfs::loader::Message::WatchOnly { files } = msg {
                if files
                    .iter()
                    .any(|p| AsRef::<std::path::Path>::as_ref(p) == new_cfe_xml.as_path())
                {
                    saw_new_cfe = true;
                    break;
                }
            }
        }
        assert!(saw_new_cfe, "adding cfe/New/Configuration.xml after reload must emit WatchOnly");
        std::fs::remove_dir_all(prio_root.join("cfe/New")).unwrap();

        // Unsorted explicit extensions whose fresh rediscovery fails must NOT report false drift.
        let uns_dir = stdx::test_temp::tempdir().unwrap();
        let uns_root = uns_dir.path();
        std::fs::create_dir_all(uns_root.join("cf/src/Configuration")).unwrap();
        std::fs::write(
            uns_root.join("cf/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Base</name></mdclass:Configuration>"#,
        )
        .unwrap();
        for ext in ["ext_z", "ext_a"] {
            std::fs::create_dir_all(uns_root.join(ext)).unwrap();
            std::fs::write(
                uns_root.join(ext).join("Configuration.xml"),
                format!("<MetaDataObject><Configuration><Properties><Name>{ext}</Name><ConfigurationExtensionPurpose>AddOn</ConfigurationExtensionPurpose></Properties></Configuration></MetaDataObject>"),
            )
            .unwrap();
        }
        std::fs::write(
            uns_root.join("bsl-analyzer.toml"),
            "[source]\nroot = \"cf\"\nextensions = [{ name = \"Zeta\", path = \"ext_z\" }, \"ext_a\"]\n",
        )
        .unwrap();
        let uns_proj = Project::new(uns_root).unwrap();
        std::fs::remove_dir_all(uns_root.join("ext_z")).unwrap();
        let (s_uns, _r_uns) = crossbeam_channel::unbounded();
        let mut st_uns = GlobalState::new(s_uns);
        st_uns.init_empty_source_root();
        st_uns.adopt_shared_project(uns_root.to_path_buf(), uns_proj);
        assert!(
            !st_uns.root_layout_signature_changed(),
            "unsorted explicit extensions must not false-drift when fresh rediscovery errors"
        );

        // Removing empty priority cfe/ flips signature via sibling_search_parent even when
        // sibling PMF points to `other` (so extension count stays 0 before and after).
        std::fs::write(prio_root.join("erp_cfe_patch/DT-INF/PROJECT.PMF"), "Base-Project: other\n")
            .unwrap();
        assert!(st_pr.reload_project_config());
        std::fs::remove_dir(&cfe_dir).unwrap();
        assert!(
            st_pr.root_layout_signature_changed(),
            "removing empty cfe/ must flip signature to re-arm sibling PMF watches"
        );

        // Flat EDT layout (`root/src` is source root): creating empty `root/src/cfe` inside
        // the recursive source root still emits WatchOnly and flips signature.
        let flat_dir = stdx::test_temp::tempdir().unwrap();
        let flat_root = flat_dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(flat_root.join("src/Configuration")).unwrap();
        std::fs::write(
            flat_root.join("src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Flat</name></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::create_dir_all(flat_root.join("cfe/ExtA/src/Configuration")).unwrap();
        std::fs::write(
            flat_root.join("cfe/ExtA/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>ExtA</name><objectBelonging>Adopted</objectBelonging></mdclass:Configuration>"#,
        )
        .unwrap();
        let (s_fl, _r_fl) = crossbeam_channel::unbounded();
        let mut st_fl = GlobalState::new(s_fl);
        st_fl.init_empty_source_root();
        st_fl.set_workspace_root(flat_root.clone()).unwrap();
        drain_until_finished(&st_fl);
        assert_eq!(st_fl.project.as_ref().unwrap().extension_paths().len(), 1);
        let src_cfe = flat_root.join("src/cfe");
        std::fs::create_dir_all(&src_cfe).unwrap();
        let mut saw_src_cfe = false;
        let deadline_fl = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline_fl {
            let Ok(msg) = st_fl.loader_receiver.recv_timeout(std::time::Duration::from_millis(200))
            else {
                continue;
            };
            if let vfs::loader::Message::WatchOnly { files } = msg {
                if files.iter().any(|p| AsRef::<std::path::Path>::as_ref(p) == src_cfe.as_path()) {
                    saw_src_cfe = true;
                    break;
                }
            }
        }
        assert!(
            saw_src_cfe,
            "creating empty priority src/cfe inside flat EDT source root must emit WatchOnly"
        );
        assert!(st_fl.root_layout_signature_changed());

        // Pre-existing empty `cfe/New/` at startup: writing `cfe/New/Configuration.xml` emits WatchOnly.
        let pre_dir = stdx::test_temp::tempdir().unwrap();
        let pre_root = pre_dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(pre_root.join("cf/src/Configuration")).unwrap();
        std::fs::write(
            pre_root.join("cf/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>B</name></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::create_dir_all(pre_root.join("cfe/New")).unwrap();
        std::fs::write(pre_root.join("bsl-analyzer.toml"), "[source]\nroot = \"cf\"\n").unwrap();
        let (s_pre, _r_pre) = crossbeam_channel::unbounded();
        let mut st_pre = GlobalState::new(s_pre);
        st_pre.init_empty_source_root();
        st_pre.set_workspace_root(pre_root.clone()).unwrap();
        drain_until_finished(&st_pre);
        let pre_xml = pre_root.join("cfe/New/Configuration.xml");
        std::fs::write(
            &pre_xml,
            "<MetaDataObject><Configuration><Properties><Name>New</Name><ConfigurationExtensionPurpose>AddOn</ConfigurationExtensionPurpose></Properties></Configuration></MetaDataObject>",
        )
        .unwrap();
        assert_eq!(Project::new(&pre_root).unwrap().extension_paths().len(), 1);
        let mut saw_pre_xml = false;
        let deadline_pre = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline_pre {
            let Ok(msg) =
                st_pre.loader_receiver.recv_timeout(std::time::Duration::from_millis(200))
            else {
                continue;
            };
            if let vfs::loader::Message::WatchOnly { files } = msg {
                if files.iter().any(|p| AsRef::<std::path::Path>::as_ref(p) == pre_xml.as_path()) {
                    saw_pre_xml = true;
                    break;
                }
            }
        }
        assert!(
            saw_pre_xml,
            "writing Configuration.xml inside pre-existing empty cfe/New/ must emit WatchOnly"
        );
    }

    #[test]
    fn live_base_form_bsl_changes_never_enter_bsl_source_root() {
        use base_db::{SourceDatabase, BSL_SOURCE_ROOT};

        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let (sender, _receiver) = crossbeam_channel::unbounded();
        let mut state = GlobalState::new(sender);
        state.init_empty_source_root();

        let p = VfsPath::new(root.join("Catalogs/C/Forms/F/BaseForm/Module.bsl"));
        state.vfs.write().set_file_contents(p.clone(), Some(Arc::from("//old")));
        state.process_changes(false);
        {
            let db = state.analysis_host.raw_database();
            assert!(
                db.source_root_input(BSL_SOURCE_ROOT)
                    .root(db)
                    .file_set()
                    .file_for_path(&p)
                    .is_none(),
                "historical BaseForm BSL must not enter BSL_SOURCE_ROOT on live create"
            );
        }
        state.vfs.write().set_file_contents(p.clone(), None);
        state.process_changes(false);
        let db = state.analysis_host.raw_database();
        assert!(db
            .source_root_input(BSL_SOURCE_ROOT)
            .root(db)
            .file_set()
            .file_for_path(&p)
            .is_none());
    }

    #[test]
    fn sibling_manifests_use_watch_only_not_content_load_and_tolerate_non_utf8_dirs() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("cf/src/Configuration")).unwrap();
        std::fs::write(
            root.join("cf/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Base</name></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::create_dir_all(root.join("other/DT-INF")).unwrap();
        let large_pmf = root.join("other/DT-INF/PROJECT.PMF");
        std::fs::write(&large_pmf, vec![b' '; 128 * 1024]).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let non_utf8 = root.join(std::ffi::OsStr::from_bytes(b"\xff"));
            std::fs::create_dir_all(non_utf8.join("DT-INF")).unwrap();
            std::fs::create_dir_all(non_utf8.join("src/Configuration")).unwrap();
            std::fs::write(non_utf8.join("DT-INF/PROJECT.PMF"), "Base-Project: cf\n").unwrap();
            std::fs::write(
                non_utf8.join("src/Configuration/Configuration.mdo"),
                r#"<m:Configuration xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>E</name><objectBelonging>Adopted</objectBelonging></m:Configuration>"#,
            )
            .unwrap();
        }
        std::fs::write(root.join("bsl-analyzer.toml"), "[source]\nroot = \"cf\"\n").unwrap();

        let (sender, _receiver) = crossbeam_channel::unbounded();
        let mut state = GlobalState::new(sender);
        state.init_empty_source_root();
        state.set_workspace_root(root.clone()).unwrap();
        // Drain loader messages until initial scan completes: PMF must arrive WatchOnly, never Loaded with bytes.
        let mut saw_pmf_loaded_bytes = false;
        let mut saw_pmf_watch_only = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            let Ok(msg) = state.loader_receiver.recv_timeout(std::time::Duration::from_millis(200))
            else {
                break;
            };
            match msg {
                vfs::loader::Message::Loaded { files }
                | vfs::loader::Message::Changed { files } => {
                    if files.iter().any(|(p, bytes)| {
                        AsRef::<std::path::Path>::as_ref(p) == large_pmf.as_path()
                            && bytes.is_some()
                    }) {
                        saw_pmf_loaded_bytes = true;
                    }
                }
                vfs::loader::Message::WatchOnly { files } => {
                    if files
                        .iter()
                        .any(|p| AsRef::<std::path::Path>::as_ref(p) == large_pmf.as_path())
                    {
                        saw_pmf_watch_only = true;
                    }
                }
                vfs::loader::Message::Progress {
                    n_done: vfs::loader::LoadingProgress::Finished,
                    ..
                } => break,
                _ => {}
            }
        }
        assert!(!saw_pmf_loaded_bytes, "PMF must not be read into memory via Entry::Files");
        assert!(saw_pmf_watch_only, "PMF must be watched via Entry::WatchOnlyFiles");

        // 1. Direct EDT descriptor (`Configuration/Configuration.mdo`) above explicit `src/` is watched.
        let exp_dir = stdx::test_temp::tempdir().unwrap();
        let exp_root = exp_dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(exp_root.join("cf/src/Configuration")).unwrap();
        std::fs::write(
            exp_root.join("cf/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Base</name></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::create_dir_all(exp_root.join("ext_a/src/Configuration")).unwrap();
        std::fs::write(
            exp_root.join("ext_a/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>ExtA</name><configurationExtensionPurpose>AddOn</configurationExtensionPurpose></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::write(
            exp_root.join("bsl-analyzer.toml"),
            "[source]\nroot = \"cf\"\nextensions = [\"ext_a\"]\n",
        )
        .unwrap();
        let (s_exp, _r_exp) = crossbeam_channel::unbounded();
        let mut st_exp = GlobalState::new(s_exp);
        st_exp.init_empty_source_root();
        st_exp.set_workspace_root(exp_root.clone()).unwrap();
        let direct_mdo = exp_root.join("ext_a/Configuration/Configuration.mdo");
        assert!(
            st_exp
                .watch_only_files()
                .iter()
                .any(|p| AsRef::<std::path::Path>::as_ref(p) == direct_mdo.as_path()),
            "direct EDT Configuration/Configuration.mdo above explicit src/ must be watched"
        );

        // 2. Switching Base-Project to match BEFORE descriptor exists flips layout signature so
        //    reloading arms watches on the sibling descriptor; creating DT-INF after boot emits WatchOnly.
        let ms_dir = stdx::test_temp::tempdir().unwrap();
        let ms_root = ms_dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(ms_root.join("erp_cf/src/Configuration")).unwrap();
        std::fs::write(
            ms_root.join("erp_cf/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>ERP</name></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::create_dir_all(ms_root.join("erp_cfe_patch/DT-INF")).unwrap();
        std::fs::create_dir_all(ms_root.join("erp_cfe_patch/src/Configuration")).unwrap();
        std::fs::write(
            ms_root.join("erp_cfe_patch/DT-INF/PROJECT.PMF"),
            "Base-Project: other_cf\n",
        )
        .unwrap();
        std::fs::create_dir_all(ms_root.join("erp_cfe_no_dtinf/src/Configuration")).unwrap();
        std::fs::write(
            ms_root.join("erp_cfe_no_dtinf/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Later</name><objectBelonging>Adopted</objectBelonging></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::write(ms_root.join("bsl-analyzer.toml"), "[source]\nroot = \"erp_cf\"\n").unwrap();
        let (s_ms, _r_ms) = crossbeam_channel::unbounded();
        let mut st_ms = GlobalState::new(s_ms);
        st_ms.init_empty_source_root();
        st_ms.set_workspace_root(ms_root.clone()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            let Ok(msg) = st_ms.loader_receiver.recv_timeout(std::time::Duration::from_millis(200))
            else {
                break;
            };
            if matches!(
                msg,
                vfs::loader::Message::Progress {
                    n_done: vfs::loader::LoadingProgress::Finished,
                    ..
                }
            ) {
                break;
            }
        }
        // Step A: switch Base-Project to match before Configuration.mdo exists -> signature MUST flip.
        std::fs::write(ms_root.join("erp_cfe_patch/DT-INF/PROJECT.PMF"), "Base-Project: erp_cf\n")
            .unwrap();
        assert!(
            st_ms.root_layout_signature_changed(),
            "switching Base-Project to match before descriptor exists must flip layout signature"
        );
        // Step B: create DT-INF/PROJECT.PMF inside sibling that had no DT-INF at boot -> WatchOnly delivered.
        std::fs::create_dir_all(ms_root.join("erp_cfe_no_dtinf/DT-INF")).unwrap();
        let created_pmf = ms_root.join("erp_cfe_no_dtinf/DT-INF/PROJECT.PMF");
        std::fs::write(&created_pmf, "Base-Project: erp_cf\n").unwrap();
        let mut saw_created_pmf = false;
        let deadline2 = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline2 {
            let Ok(msg) = st_ms.loader_receiver.recv_timeout(std::time::Duration::from_millis(200))
            else {
                continue;
            };
            if let vfs::loader::Message::WatchOnly { files } = msg {
                if files
                    .iter()
                    .any(|p| AsRef::<std::path::Path>::as_ref(p) == created_pmf.as_path())
                {
                    saw_created_pmf = true;
                    break;
                }
            }
        }
        assert!(
            saw_created_pmf,
            "creating DT-INF/PROJECT.PMF after boot must emit WatchOnly for the new manifest"
        );

        // Step C: moving a brand-new sibling EDT project into ws/ after boot emits WatchOnly
        // for its DT-INF/PROJECT.PMF without recursively walking unrelated trees.
        let staging_dir = stdx::test_temp::tempdir().unwrap();
        let staged_ext = staging_dir.path().join("moved_ext");
        std::fs::create_dir_all(staged_ext.join("DT-INF")).unwrap();
        std::fs::create_dir_all(staged_ext.join("src/Configuration")).unwrap();
        std::fs::write(staged_ext.join("DT-INF/PROJECT.PMF"), "Base-Project: erp_cf\n").unwrap();
        std::fs::write(
            staged_ext.join("src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Moved</name><objectBelonging>Adopted</objectBelonging></mdclass:Configuration>"#,
        )
        .unwrap();
        while st_ms.loader_receiver.try_recv().is_ok() {}
        let dest_ext = ms_root.join("moved_ext");
        std::fs::rename(&staged_ext, &dest_ext).unwrap();
        let moved_pmf = dest_ext.join("DT-INF/PROJECT.PMF");
        let mut saw_moved_pmf = false;
        let deadline3 = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline3 {
            let Ok(msg) = st_ms.loader_receiver.recv_timeout(std::time::Duration::from_millis(200))
            else {
                continue;
            };
            if let vfs::loader::Message::WatchOnly { files } = msg {
                if files.iter().any(|p| AsRef::<std::path::Path>::as_ref(p) == moved_pmf.as_path())
                {
                    saw_moved_pmf = true;
                    break;
                }
            }
        }
        assert!(saw_moved_pmf, "moving a new sibling EDT project into ws/ must emit WatchOnly");

        // Step C2: creating a sibling directory first, letting the watcher process its appearance,
        // and only afterwards writing src/ and DT-INF/PROJECT.PMF still delivers WatchOnly.
        while st_ms.loader_receiver.try_recv().is_ok() {}
        let step_ext = ms_root.join("step_ext");
        std::fs::create_dir(&step_ext).unwrap();
        // Sentinel on an already-watched manifest proves the watcher processed step_ext's Create.
        let sentinel_pmf = ms_root.join("erp_cfe_patch/DT-INF/PROJECT.PMF");
        std::fs::write(&sentinel_pmf, "Base-Project: erp_cf\n").unwrap();
        let sentinel_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < sentinel_deadline {
            let Ok(msg) = st_ms.loader_receiver.recv_timeout(std::time::Duration::from_millis(200))
            else {
                continue;
            };
            if let vfs::loader::Message::WatchOnly { files } = msg {
                if files
                    .iter()
                    .any(|p| AsRef::<std::path::Path>::as_ref(p) == sentinel_pmf.as_path())
                {
                    break;
                }
            }
        }
        std::fs::create_dir_all(step_ext.join("src/Configuration")).unwrap();
        std::fs::write(
            step_ext.join("src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Step</name><objectBelonging>Adopted</objectBelonging></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::create_dir_all(step_ext.join("DT-INF")).unwrap();
        let step_pmf = step_ext.join("DT-INF/PROJECT.PMF");
        std::fs::write(&step_pmf, "Base-Project: erp_cf\n").unwrap();
        let mut saw_step_pmf = false;
        let deadline_step = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline_step {
            let Ok(msg) = st_ms.loader_receiver.recv_timeout(std::time::Duration::from_millis(200))
            else {
                continue;
            };
            if let vfs::loader::Message::WatchOnly { files } = msg {
                if files.iter().any(|p| AsRef::<std::path::Path>::as_ref(p) == step_pmf.as_path()) {
                    saw_step_pmf = true;
                    break;
                }
            }
        }
        assert!(
            saw_step_pmf,
            "stepwise creation of sibling EDT dir followed by DT-INF/PROJECT.PMF must emit WatchOnly"
        );

        // Step D: missing explicit extension under an external ancestor must NEVER recursively
        // walk unrelated files under that ancestor.
        let anc_dir = stdx::test_temp::tempdir().unwrap();
        let anc_root = anc_dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(anc_root.join("ws/cf")).unwrap();
        std::fs::write(anc_root.join("ws/cf/Configuration.xml"), "<Configuration/>").unwrap();
        std::fs::create_dir_all(anc_root.join("other/unrelated/deep")).unwrap();
        let unrelated_xml = anc_root.join("other/unrelated/deep/X.xml");
        std::fs::write(&unrelated_xml, "<x/>").unwrap();
        std::fs::write(
            anc_root.join("ws/bsl-analyzer.toml"),
            format!(
                "[source]\nroot = \"cf\"\nextensions = ['{}']\n",
                anc_root.join("other/missing").display()
            ),
        )
        .unwrap();
        let (s_anc, _r_anc) = crossbeam_channel::unbounded();
        let mut st_anc = GlobalState::new(s_anc);
        st_anc.init_empty_source_root();
        st_anc.set_workspace_root(anc_root.join("ws")).unwrap();
        let mut saw_unrelated = false;
        let deadline4 = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline4 {
            let Ok(msg) =
                st_anc.loader_receiver.recv_timeout(std::time::Duration::from_millis(200))
            else {
                break;
            };
            match msg {
                vfs::loader::Message::WatchOnly { files } => {
                    if files
                        .iter()
                        .any(|p| AsRef::<std::path::Path>::as_ref(p) == unrelated_xml.as_path())
                    {
                        saw_unrelated = true;
                    }
                }
                vfs::loader::Message::Progress {
                    n_done: vfs::loader::LoadingProgress::Finished,
                    ..
                } => break,
                _ => {}
            }
        }
        assert!(
            !saw_unrelated,
            "missing extension ancestor must not be recursively walked into unrelated XML files"
        );

        // Step E: nested EDT sibling search parent (`root = "projects/cf"`) with zero initial
        // siblings still watches `projects/` so moving a new sibling EDT project into `projects/`
        // emits WatchOnly for its `DT-INF/PROJECT.PMF`.
        let nested_dir = stdx::test_temp::tempdir().unwrap();
        let nested_root = nested_dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(nested_root.join("projects/cf/src/Configuration")).unwrap();
        std::fs::write(
            nested_root.join("projects/cf/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>CF</name></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::write(nested_root.join("bsl-analyzer.toml"), "[source]\nroot = \"projects/cf\"\n")
            .unwrap();
        let (s_n, _r_n) = crossbeam_channel::unbounded();
        let mut st_n = GlobalState::new(s_n);
        st_n.init_empty_source_root();
        st_n.set_workspace_root(nested_root.clone()).unwrap();
        let deadline_n = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline_n {
            let Ok(msg) = st_n.loader_receiver.recv_timeout(std::time::Duration::from_millis(200))
            else {
                break;
            };
            if matches!(
                msg,
                vfs::loader::Message::Progress {
                    n_done: vfs::loader::LoadingProgress::Finished,
                    ..
                }
            ) {
                break;
            }
        }
        while st_n.loader_receiver.try_recv().is_ok() {}
        let nested_stage = stdx::test_temp::tempdir().unwrap();
        let staged_nested_ext = nested_stage.path().join("ext");
        std::fs::create_dir_all(staged_nested_ext.join("DT-INF")).unwrap();
        std::fs::create_dir_all(staged_nested_ext.join("src/Configuration")).unwrap();
        std::fs::write(staged_nested_ext.join("DT-INF/PROJECT.PMF"), "Base-Project: cf\n").unwrap();
        std::fs::write(
            staged_nested_ext.join("src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Ext</name><objectBelonging>Adopted</objectBelonging></mdclass:Configuration>"#,
        )
        .unwrap();
        let nested_ext_dest = nested_root.join("projects/ext");
        std::fs::rename(&staged_nested_ext, &nested_ext_dest).unwrap();
        let nested_pmf = nested_ext_dest.join("DT-INF/PROJECT.PMF");
        let mut saw_nested_pmf = false;
        let deadline_n2 = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline_n2 {
            let Ok(msg) = st_n.loader_receiver.recv_timeout(std::time::Duration::from_millis(200))
            else {
                continue;
            };
            if let vfs::loader::Message::WatchOnly { files } = msg {
                if files.iter().any(|p| AsRef::<std::path::Path>::as_ref(p) == nested_pmf.as_path())
                {
                    saw_nested_pmf = true;
                    break;
                }
            }
        }
        assert!(
            saw_nested_pmf,
            "moving a sibling EDT project into nested projects/ search parent must emit WatchOnly"
        );
    }

    #[test]
    fn root_layout_signature_and_watches_track_sibling_edt_external_with_explicit_empty_extensions()
    {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("erp_cf/src/Configuration")).unwrap();
        std::fs::write(
            root.join("erp_cf/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>ERP</name></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::create_dir_all(root.join("my_epf/DT-INF")).unwrap();
        let pmf = root.join("my_epf/DT-INF/PROJECT.PMF");
        std::fs::write(&pmf, "Base-Project: erp_cf\n").unwrap();
        let epf_dir = root.join("my_epf/src/ExternalDataProcessors/Tool");
        std::fs::create_dir_all(&epf_dir).unwrap();
        std::fs::write(
            epf_dir.join("Tool.mdo"),
            r#"<mdclass:ExternalDataProcessor xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="1"><name>Tool</name></mdclass:ExternalDataProcessor>"#,
        )
        .unwrap();
        std::fs::write(
            root.join("bsl-analyzer.toml"),
            "[source]\nroot = \"erp_cf\"\nextensions = []\n",
        )
        .unwrap();

        let p = Project::new(root).unwrap();
        assert_eq!(p.external_paths().len(), 1);
        assert!(
            p.edt_sibling_manifest_watch_paths().contains(&pmf),
            "sibling EDT external PMF must be watched even when extensions = []: {:?}",
            p.edt_sibling_manifest_watch_paths()
        );
        let sig_before = compute_root_layout_signature(Some(root), &p);
        std::fs::write(&pmf, "Base-Project: other_cf\n").unwrap();
        let sig_after = compute_root_layout_signature(Some(root), &p);
        assert_ne!(
            sig_before, sig_after,
            "repointing sibling EDT external Base-Project must change RootLayoutSignature"
        );

        // Adopting a stale snapshot whose sibling external already drifted on disk must
        // still report `root_layout_signature_changed() == true`.
        let (tx, _rx) = crossbeam_channel::unbounded();
        let mut adopted = GlobalState::new(tx);
        adopted.init_empty_source_root();
        adopted.adopt_shared_project(root.to_path_buf(), p.clone());
        assert!(Project::new(root).unwrap().external_paths().is_empty());
        assert!(
            adopted.root_layout_signature_changed(),
            "adopt_shared_project must detect external_paths drift against live topology"
        );

        // Incomplete sibling EDT external (PMF + object dir, missing `Tool.mdo`):
        // its candidate descriptor path must be watched so writing `Tool.mdo` later is observed.
        std::fs::write(&pmf, "Base-Project: erp_cf\n").unwrap();
        let tool_mdo = epf_dir.join("Tool.mdo");
        std::fs::remove_file(&tool_mdo).unwrap();
        let (tx2, _rx2) = crossbeam_channel::unbounded();
        let mut incomplete = GlobalState::new(tx2);
        incomplete.init_empty_source_root();
        incomplete.set_workspace_root(root.to_path_buf()).unwrap();
        assert!(incomplete.project.as_ref().unwrap().external_paths().is_empty());
        assert!(
            incomplete
                .watch_only_files()
                .iter()
                .any(|watch| AsRef::<Path>::as_ref(watch) == tool_mdo.as_path()),
            "incomplete sibling EDT external must watch candidate Tool.mdo: {:?}",
            incomplete.watch_only_files()
        );
        // Writing `Tool.mdo` and delivering it through `process_watch_only` must reload
        // the project and pick up the newly valid sibling EDT external.
        std::fs::write(
            &tool_mdo,
            r#"<mdclass:ExternalDataProcessor xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="1"><name>Tool</name></mdclass:ExternalDataProcessor>"#,
        )
        .unwrap();
        incomplete.vfs_done = true;
        crate::server::process_watch_only(
            &mut incomplete,
            vec![try_abs_utf8(tool_mdo.clone()).unwrap()],
        )
        .unwrap();
        assert_eq!(
            incomplete.project.as_ref().unwrap().external_paths().len(),
            1,
            "delivering Tool.mdo WatchOnly must reload and include the sibling EDT external"
        );

        // Explicit declared external normalized into `src/` must track its raw parent above
        // `src/` so a newly added `Configuration.xml` flips RootLayoutSignature and is watched.
        let exp_dir = stdx::test_temp::tempdir().unwrap();
        let exp_root = exp_dir.path();
        std::fs::create_dir_all(exp_root.join("erp_cf/src/Configuration")).unwrap();
        std::fs::write(
            exp_root.join("erp_cf/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>ERP</name></mdclass:Configuration>"#,
        )
        .unwrap();
        let exp_obj = exp_root.join("my_epf/src/ExternalDataProcessors/Tool");
        std::fs::create_dir_all(&exp_obj).unwrap();
        std::fs::write(
            exp_obj.join("Tool.mdo"),
            r#"<mdclass:ExternalDataProcessor xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="1"><name>Tool</name></mdclass:ExternalDataProcessor>"#,
        )
        .unwrap();
        std::fs::write(
            exp_root.join("bsl-analyzer.toml"),
            "[source]\nroot = \"erp_cf\"\nexternals = [{ name = \"E\", path = \"my_epf\" }]\n",
        )
        .unwrap();
        let exp_proj = Project::new(exp_root).unwrap();
        let exp_before = compute_root_layout_signature(Some(exp_root), &exp_proj);
        std::fs::write(exp_root.join("my_epf/Configuration.xml"), "<Configuration/>").unwrap();
        let exp_after = compute_root_layout_signature(Some(exp_root), &exp_proj);
        assert_ne!(
            exp_before, exp_after,
            "adding Configuration.xml above normalized external src/ must flip RootLayoutSignature"
        );

        // Changing external object kind at the SAME resolved path (`ExternalDataProcessor` ->
        // `ExternalReport` under `src/epf/P/src`) must flip `root_layout_signature_changed()`.
        let kind_dir = stdx::test_temp::tempdir().unwrap();
        let kind_root = kind_dir.path();
        std::fs::create_dir_all(kind_root.join("cf")).unwrap();
        std::fs::write(kind_root.join("cf/Configuration.xml"), "<Configuration/>").unwrap();
        std::fs::write(
            kind_root.join("bsl-analyzer.toml"),
            "[source]\nroot = \"cf\"\nextensions = []\n",
        )
        .unwrap();
        let epf_tool = kind_root.join("src/epf/P/src/ExternalDataProcessors/Tool");
        std::fs::create_dir_all(&epf_tool).unwrap();
        std::fs::write(
            epf_tool.join("Tool.mdo"),
            r#"<m:ExternalDataProcessor xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000001"><name>Tool</name></m:ExternalDataProcessor>"#,
        )
        .unwrap();
        let (tx_k, _rx_k) = crossbeam_channel::unbounded();
        let mut st_k = GlobalState::new(tx_k);
        st_k.init_empty_source_root();
        st_k.set_workspace_root(kind_root.to_path_buf()).unwrap();
        // Adding a competing Designer `Old.xml` directly inside `src/epf/P/src` makes
        // fresh `Project::new` reject `P` as ambiguous; WatchOnly for `Old.xml` must reload.
        let old_xml = kind_root.join("src/epf/P/src/Old.xml");
        std::fs::write(
            &old_xml,
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20"><ExternalDataProcessor uuid="00000000-0000-0000-0000-000000000001"><Properties><Name>Old</Name></Properties></ExternalDataProcessor></MetaDataObject>"#,
        )
        .unwrap();
        st_k.bootstrap_metadata_substrate();
        st_k.vfs_done = true;
        crate::server::process_watch_only(&mut st_k, vec![try_abs_utf8(old_xml.clone()).unwrap()])
            .unwrap();
        assert_eq!(
            st_k.project.as_ref().unwrap().external_paths().len(),
            0,
            "adding competing Old.xml under normalized EDT external src/ must drop P on reload"
        );
        // Removing competing `Old.xml` and delivering WatchOnly must restore `P` live.
        std::fs::remove_file(&old_xml).unwrap();
        st_k.vfs_done = true;
        crate::server::process_watch_only(&mut st_k, vec![try_abs_utf8(old_xml.clone()).unwrap()])
            .unwrap();
        assert_eq!(
            st_k.project.as_ref().unwrap().external_paths().len(),
            1,
            "removing competing Old.xml must restore EDT external P live"
        );
        let erf_tool = kind_root.join("src/epf/P/src/ExternalReports/Tool");
        std::fs::create_dir_all(&erf_tool).unwrap();
        std::fs::write(
            erf_tool.join("Tool.mdo"),
            r#"<m:ExternalReport xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000001"><name>Tool</name></m:ExternalReport>"#,
        )
        .unwrap();
        std::fs::remove_dir_all(kind_root.join("src/epf/P/src/ExternalDataProcessors")).unwrap();
        assert!(
            st_k.root_layout_signature_changed(),
            "changing ExternalDataProcessor -> ExternalReport at the same root path must flip signature"
        );

        // Creating a brand-new `Tool/` object directory + `Tool.mdo` inside an initially
        // empty `my_epf/src/ExternalDataProcessors` AFTER startup must emit WatchOnly live.
        let live_dir = stdx::test_temp::tempdir().unwrap();
        let live_root = live_dir.path();
        std::fs::create_dir_all(live_root.join("erp_cf/src/Configuration")).unwrap();
        std::fs::write(
            live_root.join("erp_cf/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>ERP</name></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::create_dir_all(live_root.join("my_epf/DT-INF")).unwrap();
        std::fs::write(live_root.join("my_epf/DT-INF/PROJECT.PMF"), "Base-Project: erp_cf\n")
            .unwrap();
        std::fs::create_dir_all(live_root.join("my_epf/src/ExternalDataProcessors")).unwrap();
        std::fs::write(
            live_root.join("bsl-analyzer.toml"),
            "[source]\nroot = \"erp_cf\"\nextensions = []\n",
        )
        .unwrap();
        let (tx_l, _rx_l) = crossbeam_channel::unbounded();
        let mut st_l = GlobalState::new(tx_l);
        st_l.init_empty_source_root();
        st_l.set_workspace_root(live_root.to_path_buf()).unwrap();
        let deadline_l = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline_l {
            let Ok(msg) = st_l.loader_receiver.recv_timeout(std::time::Duration::from_millis(200))
            else {
                continue;
            };
            if matches!(
                msg,
                vfs::loader::Message::Progress {
                    n_done: vfs::loader::LoadingProgress::Finished,
                    ..
                }
            ) {
                break;
            }
        }
        while st_l.loader_receiver.try_recv().is_ok() {}
        let new_tool_dir = live_root.join("my_epf/src/ExternalDataProcessors/Tool");
        std::fs::create_dir_all(&new_tool_dir).unwrap();
        let new_tool_mdo = new_tool_dir.join("Tool.mdo");
        std::fs::write(
            &new_tool_mdo,
            r#"<mdclass:ExternalDataProcessor xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="1"><name>Tool</name></mdclass:ExternalDataProcessor>"#,
        )
        .unwrap();
        let mut saw_tool_mdo = false;
        let deadline_l2 = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline_l2 {
            let Ok(msg) = st_l.loader_receiver.recv_timeout(std::time::Duration::from_millis(200))
            else {
                continue;
            };
            if let vfs::loader::Message::WatchOnly { files } = msg {
                if files.iter().any(|p| AsRef::<Path>::as_ref(p) == new_tool_mdo.as_path()) {
                    saw_tool_mdo = true;
                    break;
                }
            }
        }
        assert!(
            saw_tool_mdo,
            "creating Tool/Tool.mdo inside initially empty ExternalDataProcessors after start must emit WatchOnly"
        );

        let wait_finished = |st: &mut GlobalState| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while std::time::Instant::now() < deadline {
                let Ok(msg) =
                    st.loader_receiver.recv_timeout(std::time::Duration::from_millis(200))
                else {
                    continue;
                };
                if matches!(
                    msg,
                    vfs::loader::Message::Progress {
                        n_done: vfs::loader::LoadingProgress::Finished,
                        ..
                    }
                ) {
                    break;
                }
            }
            while st.loader_receiver.try_recv().is_ok() {}
        };
        let wait_watch_only = |st: &mut GlobalState, target: &Path| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while std::time::Instant::now() < deadline {
                let Ok(msg) =
                    st.loader_receiver.recv_timeout(std::time::Duration::from_millis(200))
                else {
                    continue;
                };
                if let vfs::loader::Message::WatchOnly { files } = msg {
                    if files.iter().any(|p| AsRef::<Path>::as_ref(p) == target) {
                        return true;
                    }
                }
            }
            false
        };

        // 1. Late creation of `src/` + decomposed-ё collection `ВнешниеОтче\u{0308}ты/Новый/Новый.mdo`.
        let late_dir = stdx::test_temp::tempdir().unwrap();
        let late_root = late_dir.path();
        std::fs::create_dir_all(late_root.join("erp_cf/src/Configuration")).unwrap();
        std::fs::write(
            late_root.join("erp_cf/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>ERP</name></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::create_dir_all(late_root.join("my_epf/DT-INF")).unwrap();
        std::fs::write(late_root.join("my_epf/DT-INF/PROJECT.PMF"), "Base-Project: erp_cf\n")
            .unwrap();
        std::fs::write(
            late_root.join("bsl-analyzer.toml"),
            "[source]\nroot = \"erp_cf\"\nextensions = []\n",
        )
        .unwrap();
        let (tx_late, _rx_late) = crossbeam_channel::unbounded();
        let mut st_late = GlobalState::new(tx_late);
        st_late.init_empty_source_root();
        st_late.set_workspace_root(late_root.to_path_buf()).unwrap();
        wait_finished(&mut st_late);
        let late_obj = late_root.join("my_epf/src/ВнешниеОтче\u{0308}ты/Новый");
        std::fs::create_dir_all(&late_obj).unwrap();
        let late_mdo = late_obj.join("Новый.mdo");
        std::fs::write(
            &late_mdo,
            r#"<mdclass:ExternalReport xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="1"><name>Новый</name></mdclass:ExternalReport>"#,
        )
        .unwrap();
        assert!(
            wait_watch_only(&mut st_late, &late_mdo),
            "late creation of src/ + decomposed-ё collection must emit WatchOnly for Новый.mdo"
        );

        // 2. Creating `epf/` AFTER startup and moving a pre-built EDT external project `P` into it.
        let mv_dir = stdx::test_temp::tempdir().unwrap();
        let mv_root = mv_dir.path();
        std::fs::create_dir_all(mv_root.join("cf")).unwrap();
        std::fs::write(mv_root.join("cf/Configuration.xml"), "<Configuration/>").unwrap();
        std::fs::write(
            mv_root.join("bsl-analyzer.toml"),
            "[source]\nroot = \"cf\"\nextensions = []\n",
        )
        .unwrap();
        let (tx_mv, _rx_mv) = crossbeam_channel::unbounded();
        let mut st_mv = GlobalState::new(tx_mv);
        st_mv.init_empty_source_root();
        st_mv.set_workspace_root(mv_root.to_path_buf()).unwrap();
        wait_finished(&mut st_mv);
        std::fs::create_dir_all(mv_root.join("epf")).unwrap();
        let stage_dir = stdx::test_temp::tempdir().unwrap();
        let staged_p = stage_dir.path().join("P");
        std::fs::create_dir_all(staged_p.join("src/ExternalDataProcessors/Tool")).unwrap();
        std::fs::write(
            staged_p.join("src/ExternalDataProcessors/Tool/Tool.mdo"),
            r#"<mdclass:ExternalDataProcessor xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="1"><name>Tool</name></mdclass:ExternalDataProcessor>"#,
        )
        .unwrap();
        let dest_p = mv_root.join("epf/P");
        std::fs::rename(&staged_p, &dest_p).unwrap();
        let moved_mdo = dest_p.join("src/ExternalDataProcessors/Tool/Tool.mdo");
        assert!(
            wait_watch_only(&mut st_mv, &moved_mdo),
            "creating epf/ after start and moving pre-built EDT external P into it must emit WatchOnly for Tool.mdo"
        );

        // 3. Sibling extension project literally named `ExternalReports` with `DT-INF/PROJECT.PMF`.
        let sib_dir = stdx::test_temp::tempdir().unwrap();
        let sib_root = sib_dir.path();
        std::fs::create_dir_all(sib_root.join("erp_cf/src/Configuration")).unwrap();
        std::fs::write(
            sib_root.join("erp_cf/src/Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>ERP</name></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::write(sib_root.join("bsl-analyzer.toml"), "[source]\nroot = \"erp_cf\"\n")
            .unwrap();
        let (tx_sib, _rx_sib) = crossbeam_channel::unbounded();
        let mut st_sib = GlobalState::new(tx_sib);
        st_sib.init_empty_source_root();
        st_sib.set_workspace_root(sib_root.to_path_buf()).unwrap();
        wait_finished(&mut st_sib);
        let stage_ext_dir = stdx::test_temp::tempdir().unwrap();
        let staged_ext = stage_ext_dir.path().join("ExternalReports");
        std::fs::create_dir_all(staged_ext.join("DT-INF")).unwrap();
        std::fs::create_dir_all(staged_ext.join("src/Configuration")).unwrap();
        std::fs::write(staged_ext.join("DT-INF/PROJECT.PMF"), "Base-Project: erp_cf\n").unwrap();
        std::fs::write(
            staged_ext.join("src/Configuration/Configuration.mdo"),
            r#"<m:Configuration xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>Patch</name><objectBelonging>Adopted</objectBelonging><configurationExtensionPurpose>Patch</configurationExtensionPurpose></m:Configuration>"#,
        )
        .unwrap();
        let dest_ext = sib_root.join("ExternalReports");
        std::fs::rename(&staged_ext, &dest_ext).unwrap();
        let ext_pmf = dest_ext.join("DT-INF/PROJECT.PMF");
        assert!(
            wait_watch_only(&mut st_sib, &ext_pmf),
            "sibling extension literally named ExternalReports must still emit WatchOnly for PROJECT.PMF"
        );

        // 4. Standalone LSP invalidates cached disk config when a protected EDT CommonModule
        //    becomes open readable text via `handle_vfs_msg`, marks workspace batch dirty on
        //    protected->corrupt flips, restores ProtectedBinary on didClose, and removes
        //    non-VFS ProtectedBinary entries on directory removal.
        let lsp_dir = stdx::test_temp::tempdir().unwrap();
        let lsp_root = lsp_dir.path();
        std::fs::write(
            lsp_root.join("bsl-analyzer.toml"),
            "[features]\nworkspaceDiagnostics = \"all\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(lsp_root.join("Configuration")).unwrap();
        std::fs::write(
            lsp_root.join("Configuration/Configuration.mdo"),
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>P</name></mdclass:Configuration>"#,
        )
        .unwrap();
        let cm_dir = lsp_root.join("CommonModules/Секрет");
        std::fs::create_dir_all(&cm_dir).unwrap();
        std::fs::write(
            cm_dir.join("Секрет.mdo"),
            r#"<mdclass:CommonModule xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000099"><name>Секрет</name><server>true</server></mdclass:CommonModule>"#,
        )
        .unwrap();
        let body_path = cm_dir.join("Module.bsl");
        let mut payload = bsl_metadata::source_layout::V8_CONTAINER_MAGIC.to_vec();
        payload.extend_from_slice(&[0x01, 0x00, 0x00, 0x00]);
        std::fs::write(&body_path, &payload).unwrap();
        let abs_body = try_abs_utf8(body_path.clone()).unwrap();
        let (tx_lsp, _rx_lsp) = crossbeam_channel::unbounded();
        let mut st_lsp = GlobalState::new(tx_lsp);
        st_lsp.init_empty_source_root();
        st_lsp.set_workspace_root(lsp_root.to_path_buf()).unwrap();
        crate::server::handle_vfs_msg(
            &mut st_lsp,
            vec![(abs_body.clone(), Some(payload.clone()))],
            false,
        )
        .unwrap();
        assert!(
            st_lsp.skipped_bsl.is_empty() && st_lsp.degraded_files_count == 0,
            "password-protected V8 .bsl must not be recorded as degraded/skipped in LSP"
        );
        st_lsp.init_source_root();
        st_lsp.analysis_host.raw_database_mut().set_workspace_load_complete(true);
        st_lsp.bootstrap_metadata_substrate();
        st_lsp.vfs_done = true;
        use bsl_metadata::traits::Module;
        let body_fid = st_lsp.vfs.read().file_id(&VfsPath::new(body_path.clone())).unwrap();
        {
            let cfg_closed = st_lsp.analysis_host.raw_database().configuration_for_root(lsp_root);
            assert!(cfg_closed.find_common_module("Секрет").unwrap().is_protected());
            assert!(
                cfg_closed.find_module_by_uri("CommonModules/Секрет/Module.bsl").is_none(),
                "re-protected CommonModule must clear find_module_by_uri index"
            );
            // Standalone dispatch freezes VFS + unread database BSL so pull `workspace/diagnostic`
            // includes the protected module and can emit an empty clearing report for its URI.
            let frozen = crate::frozen_context::FrozenFilePaths::freeze(&st_lsp.vfs.read())
                .with_unread_database_bsl(st_lsp.analysis_host.raw_database());
            assert!(
                frozen.path_for_file_id(body_fid).is_some(),
                "standalone FrozenFilePaths must retain ProtectedBinary BSL files for pull workspace/diagnostic"
            );
        }
        assert!(
            st_lsp
                .analysis_host
                .raw_database()
                .resolve_common_module_for_file(body_fid, "Секрет")
                .unwrap()
                .is_protected(),
            "per-module resolve_common_module_for_file must agree with configuration_for_root in LSP"
        );
        // Opening an editor overlay over the V8-protected disk file must clear `is_protected()`
        // in BOTH `resolve_common_module_for_file` and `configuration_for_root` (even without saving).
        let open_body_uri = lsp_types::Url::from_file_path(&body_path).unwrap();
        crate::handlers::handle_did_open(
            &mut st_lsp,
            lsp_types::DidOpenTextDocumentParams {
                text_document: lsp_types::TextDocumentItem {
                    uri: open_body_uri.clone(),
                    language_id: "bsl".to_string(),
                    version: 1,
                    text: "Процедура Открыто() Экспорт КонецПроцедуры\n".to_string(),
                },
            },
        )
        .unwrap();
        assert!(!st_lsp
            .analysis_host
            .raw_database()
            .resolve_common_module_for_file(body_fid, "Секрет")
            .unwrap()
            .is_protected());
        {
            let cfg_open = st_lsp.analysis_host.raw_database().configuration_for_root(lsp_root);
            let cm = cfg_open.find_common_module("Секрет").unwrap();
            assert!(
                !cm.is_protected(),
                "configuration_for_root must respect open editor overlay over V8-protected disk body"
            );
            assert_eq!(
                cm.uri(),
                Some("CommonModules/Секрет/Module.bsl"),
                "unprotected overlay must restore CommonModule URI"
            );
            assert!(
                cfg_open.find_module_by_uri("CommonModules/Секрет/Module.bsl").is_some(),
                "unprotected overlay must restore find_module_by_uri index"
            );
        }
        // Also open another document (`SessionModule.bsl`) so we verify `didClose` over V8
        // reschedules diagnostics for remaining open documents.
        let session_path = lsp_root.join("Configuration/SessionModule.bsl");
        std::fs::write(&session_path, "// session\n").unwrap();
        let session_uri = lsp_types::Url::from_file_path(&session_path).unwrap();
        crate::handlers::handle_did_open(
            &mut st_lsp,
            lsp_types::DidOpenTextDocumentParams {
                text_document: lsp_types::TextDocumentItem {
                    uri: session_uri.clone(),
                    language_id: "bsl".to_string(),
                    version: 1,
                    text: "// session\n".to_string(),
                },
            },
        )
        .unwrap();
        let session_gen_before = st_lsp.diagnostics_generation.get(&session_uri).copied();
        // While `Секрет/Module.bsl` has an open readable editor overlay over V8 bytes on disk,
        // `SessionModule` diagnostics must NOT report `ProtectedModule` for `Секрет`.
        {
            let sid = st_lsp.vfs.read().file_id(&VfsPath::new(session_path.clone())).unwrap();
            assert!(
                !st_lsp
                    .analysis_host
                    .analysis()
                    .diagnostics(sid, &ide::DiagnosticsConfig::all_enabled())
                    .iter()
                    .any(|d| d.code == ide::DiagnosticCode::ProtectedModule
                        && d.message.contains("Секрет")),
                "SessionModule diagnostics must not report ProtectedModule while readable overlay is open"
            );
        }
        crate::handlers::handle_did_close(
            &mut st_lsp,
            lsp_types::DidCloseTextDocumentParams {
                text_document: lsp_types::TextDocumentIdentifier { uri: open_body_uri },
            },
        )
        .unwrap();
        assert_ne!(
            st_lsp.diagnostics_generation.get(&session_uri).copied(),
            session_gen_before,
            "didClose over V8-protected disk bytes must reschedule diagnostics for other open documents"
        );
        {
            let cfg_closed = st_lsp.analysis_host.raw_database().configuration_for_root(lsp_root);
            assert!(cfg_closed.find_common_module("Секрет").unwrap().is_protected());
            assert!(
                cfg_closed.find_module_by_uri("CommonModules/Секрет/Module.bsl").is_none(),
                "re-protected CommonModule must clear find_module_by_uri index"
            );
            // Standalone dispatch freezes VFS + unread database BSL so pull `workspace/diagnostic`
            // includes the protected module and can emit an empty clearing report for its URI.
            let frozen = crate::frozen_context::FrozenFilePaths::freeze(&st_lsp.vfs.read())
                .with_unread_database_bsl(st_lsp.analysis_host.raw_database());
            assert!(
                frozen.path_for_file_id(body_fid).is_some(),
                "standalone FrozenFilePaths must retain ProtectedBinary BSL files for pull workspace/diagnostic"
            );
        }
        // Replacing V8 binary with corrupt `[0xff]` must clear protection AND re-arm
        // workspace batch diagnostics in standalone LSP.
        st_lsp.workspace_batch_dirty = false;
        std::fs::write(&body_path, [0xff]).unwrap();
        crate::server::handle_vfs_msg(
            &mut st_lsp,
            vec![(abs_body.clone(), Some(vec![0xff]))],
            true,
        )
        .unwrap();
        assert!(
            st_lsp.workspace_batch_dirty,
            "protected->corrupt transition must re-arm workspace batch diagnostics"
        );
        assert!(
            !st_lsp
                .analysis_host
                .raw_database()
                .configuration_for_root(lsp_root)
                .find_common_module("Секрет")
                .unwrap()
                .is_protected(),
            "replacing V8 binary with corrupt 0xFF in LSP must clear is_protected()"
        );
        // Back to V8, then open readable text.
        std::fs::write(&body_path, &payload).unwrap();
        crate::server::handle_vfs_msg(
            &mut st_lsp,
            vec![(abs_body.clone(), Some(payload.clone()))],
            true,
        )
        .unwrap();
        {
            let cfg_closed = st_lsp.analysis_host.raw_database().configuration_for_root(lsp_root);
            assert!(cfg_closed.find_common_module("Секрет").unwrap().is_protected());
            assert!(
                cfg_closed.find_module_by_uri("CommonModules/Секрет/Module.bsl").is_none(),
                "re-protected CommonModule must clear find_module_by_uri index"
            );
            // Standalone dispatch freezes VFS + unread database BSL so pull `workspace/diagnostic`
            // includes the protected module and can emit an empty clearing report for its URI.
            let frozen = crate::frozen_context::FrozenFilePaths::freeze(&st_lsp.vfs.read())
                .with_unread_database_bsl(st_lsp.analysis_host.raw_database());
            assert!(
                frozen.path_for_file_id(body_fid).is_some(),
                "standalone FrozenFilePaths must retain ProtectedBinary BSL files for pull workspace/diagnostic"
            );
        }
        std::fs::write(&body_path, "").unwrap();
        crate::server::handle_vfs_msg(&mut st_lsp, vec![(abs_body.clone(), Some(vec![]))], true)
            .unwrap();
        assert!(
            !st_lsp
                .analysis_host
                .raw_database()
                .configuration_for_root(lsp_root)
                .find_common_module("Секрет")
                .unwrap()
                .is_protected(),
            "standalone LSP must invalidate disk config cache when protected CommonModule becomes readable"
        );
        // Opening the readable module, encrypting it on disk to V8, and closing the editor
        // must restore `ProtectedBinary` instead of leaving stale readable overlay text.
        let body_uri = lsp_types::Url::from_file_path(&body_path).unwrap();
        crate::handlers::handle_did_open(
            &mut st_lsp,
            lsp_types::DidOpenTextDocumentParams {
                text_document: lsp_types::TextDocumentItem {
                    uri: body_uri.clone(),
                    language_id: "bsl".to_string(),
                    version: 1,
                    text: "Процедура П() КонецПроцедуры\n".to_string(),
                },
            },
        )
        .unwrap();
        std::fs::write(&body_path, &payload).unwrap();
        crate::server::handle_vfs_msg(
            &mut st_lsp,
            vec![(abs_body.clone(), Some(payload.clone()))],
            true,
        )
        .unwrap();
        crate::handlers::handle_did_close(
            &mut st_lsp,
            lsp_types::DidCloseTextDocumentParams {
                text_document: lsp_types::TextDocumentIdentifier { uri: body_uri },
            },
        )
        .unwrap();
        {
            use base_db::SourceDatabase as _;
            let db = st_lsp.analysis_host.raw_database();
            assert!(
                db.file_is_protected(body_fid),
                "didClose over V8-protected disk bytes must restore ProtectedBinary"
            );
            assert_eq!(
                db.try_file_text(body_fid).map(|t| t.text(db).as_str()),
                Some(""),
                "didClose over V8-protected disk bytes must clear stale readable overlay text"
            );
        }
        // Removing the directory containing a non-VFS `ProtectedBinary` file must evict it
        // from `BSL_SOURCE_ROOT`.
        std::fs::remove_dir_all(&cm_dir).unwrap();
        st_lsp.remove_directories(&[try_abs_utf8(cm_dir).unwrap()]);
        st_lsp.init_source_root();
        {
            use base_db::SourceDatabase as _;
            let db = st_lsp.analysis_host.raw_database();
            assert!(
                db.source_root_input(base_db::BSL_SOURCE_ROOT)
                    .root(db)
                    .file_set()
                    .path_for_file(&body_fid)
                    .is_none(),
                "remove_directories must evict non-VFS ProtectedBinary files from BSL_SOURCE_ROOT"
            );
        }

        // 5. Creating a competing `.xml` directly inside a watched EDT external root (`epf/P`)
        //    must emit WatchOnly so LSP reloads.
        let xml_dir = stdx::test_temp::tempdir().unwrap();
        let xml_root = xml_dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(xml_root.join("cf")).unwrap();
        std::fs::write(xml_root.join("cf/Configuration.xml"), "<Configuration/>").unwrap();
        std::fs::create_dir_all(xml_root.join("src/epf/P/ExternalDataProcessors/Tool")).unwrap();
        std::fs::write(
            xml_root.join("src/epf/P/ExternalDataProcessors/Tool/Tool.mdo"),
            r#"<mdclass:ExternalDataProcessor xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="1"><name>Tool</name></mdclass:ExternalDataProcessor>"#,
        )
        .unwrap();
        std::fs::write(
            xml_root.join("bsl-analyzer.toml"),
            "[source]\nroot = \"cf\"\nextensions = []\n",
        )
        .unwrap();
        let (tx_x, _rx_x) = crossbeam_channel::unbounded();
        let mut st_x = GlobalState::new(tx_x);
        st_x.init_empty_source_root();
        st_x.set_workspace_root(xml_root.clone()).unwrap();
        wait_finished(&mut st_x);
        let competing_xml = xml_root.join("src/epf/P/Old.xml");
        std::fs::write(&competing_xml, "<project/>").unwrap();
        assert!(
            wait_watch_only(&mut st_x, &competing_xml),
            "creating competing .xml inside watched external root must emit WatchOnly"
        );

        // 5b. Creating a higher-priority Designer `Old.xml` directly inside a declared
        //     external root (`P`) that was normalized to `P/src` must also emit WatchOnly.
        let exp_dir2 = stdx::test_temp::tempdir().unwrap();
        let exp_root2 = exp_dir2.path().canonicalize().unwrap();
        std::fs::create_dir_all(exp_root2.join("cf")).unwrap();
        std::fs::write(exp_root2.join("cf/Configuration.xml"), "<Configuration/>").unwrap();
        std::fs::create_dir_all(exp_root2.join("my_epf/src/ExternalReports/T")).unwrap();
        std::fs::write(
            exp_root2.join("my_epf/src/ExternalReports/T/T.mdo"),
            r#"<mdclass:ExternalReport xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="1"><name>T</name></mdclass:ExternalReport>"#,
        )
        .unwrap();
        std::fs::create_dir_all(exp_root2.join("my_epf/Old")).unwrap();
        std::fs::create_dir_all(exp_root2.join("my_epf/ExternalReports/U")).unwrap();
        std::fs::write(
            exp_root2.join("bsl-analyzer.toml"),
            "[source]\nroot = \"cf\"\nextensions = []\nexternals = [{ name = \"E\", path = \"my_epf\" }]\n",
        )
        .unwrap();
        let (tx_e2, _rx_e2) = crossbeam_channel::unbounded();
        let mut st_e2 = GlobalState::new(tx_e2);
        st_e2.init_empty_source_root();
        st_e2.set_workspace_root(exp_root2.clone()).unwrap();
        wait_finished(&mut st_e2);
        let u_mdo = exp_root2.join("my_epf/ExternalReports/U/U.mdo");
        std::fs::write(
            &u_mdo,
            r#"<m:ExternalReport xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>U</name></m:ExternalReport>"#,
        )
        .unwrap();
        assert!(
            wait_watch_only(&mut st_e2, &u_mdo),
            "creating direct U.mdo above src/ in declared external must emit WatchOnly"
        );
        let exp_old_xml = exp_root2.join("my_epf/Old.xml");
        std::fs::write(
            &exp_old_xml,
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses"><ExternalDataProcessor uuid="1"><Properties><Name>Old</Name></Properties></ExternalDataProcessor></MetaDataObject>"#,
        )
        .unwrap();
        assert!(
            wait_watch_only(&mut st_e2, &exp_old_xml),
            "creating Old.xml in raw declared external dir normalized to src/ must emit WatchOnly"
        );

        // 5c. Staged Designer external export: `epf/P/Tool.xml` exists at start without
        //     `epf/P/Tool/`; creating `epf/P/Tool/Ext` later emits WatchOnly for `Tool.xml`.
        let staged_des_dir = stdx::test_temp::tempdir().unwrap();
        let staged_des_root = staged_des_dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(staged_des_root.join("cf")).unwrap();
        std::fs::write(staged_des_root.join("cf/Configuration.xml"), "<Configuration/>").unwrap();
        std::fs::write(
            staged_des_root.join("bsl-analyzer.toml"),
            "[source]\nroot = \"cf\"\nextensions = []\n",
        )
        .unwrap();
        std::fs::create_dir_all(staged_des_root.join("epf/P")).unwrap();
        let staged_tool_xml = staged_des_root.join("epf/P/Tool.xml");
        std::fs::write(
            &staged_tool_xml,
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses"><ExternalDataProcessor uuid="1"><Properties><Name>Tool</Name></Properties></ExternalDataProcessor></MetaDataObject>"#,
        )
        .unwrap();
        let (tx_sd, _rx_sd) = crossbeam_channel::unbounded();
        let mut st_sd = GlobalState::new(tx_sd);
        st_sd.init_empty_source_root();
        st_sd.set_workspace_root(staged_des_root.clone()).unwrap();
        wait_finished(&mut st_sd);
        std::fs::create_dir_all(staged_des_root.join("epf/P/Tool/Ext")).unwrap();
        assert_eq!(Project::new(&staged_des_root).unwrap().external_paths().len(), 1);
        assert!(
            wait_watch_only(&mut st_sd, &staged_tool_xml),
            "creating epf/P/Tool/ beside existing Tool.xml must emit WatchOnly for Tool.xml"
        );

        // 6. Excluding a directory containing a ProtectedBinary module, deleting it on disk,
        //    and removing the exclusion must NOT resurrect the deleted file in BSL_SOURCE_ROOT.
        let ex_dir = stdx::test_temp::tempdir().unwrap();
        let ex_root = ex_dir.path();
        std::fs::write(ex_root.join("Configuration.xml"), "<Configuration/>").unwrap();
        std::fs::create_dir_all(ex_root.join("D")).unwrap();
        let ex_mod = ex_root.join("D/M.bsl");
        let mut ex_payload = bsl_metadata::source_layout::V8_CONTAINER_MAGIC.to_vec();
        ex_payload.extend_from_slice(&[0x01, 0x00, 0x00, 0x00]);
        std::fs::write(&ex_mod, &ex_payload).unwrap();
        let (tx_ex, _rx_ex) = crossbeam_channel::unbounded();
        let mut st_ex = GlobalState::new(tx_ex);
        st_ex.init_empty_source_root();
        st_ex.set_workspace_root(ex_root.to_path_buf()).unwrap();
        let abs_ex_mod = try_abs_utf8(ex_mod.clone()).unwrap();
        crate::server::handle_vfs_msg(&mut st_ex, vec![(abs_ex_mod, Some(ex_payload))], false)
            .unwrap();
        st_ex.init_source_root();
        st_ex.vfs_done = true;
        let ex_fid = st_ex.vfs.read().file_id(&VfsPath::new(ex_mod.clone())).unwrap();
        std::fs::write(ex_root.join("bsl-analyzer.toml"), "[source]\nexclude = [\"D\"]\n").unwrap();
        assert!(st_ex.reload_project_config());
        std::fs::remove_file(&ex_mod).unwrap();
        std::fs::write(ex_root.join("bsl-analyzer.toml"), "").unwrap();
        assert!(st_ex.reload_project_config());
        st_ex.init_source_root();
        {
            use base_db::SourceDatabase as _;
            let db = st_ex.analysis_host.raw_database();
            assert!(
                !db.file_is_protected(ex_fid),
                "excluding a ProtectedBinary module must clear its protected flag"
            );
            assert!(
                db.source_root_input(base_db::BSL_SOURCE_ROOT)
                    .root(db)
                    .file_set()
                    .path_for_file(&ex_fid)
                    .is_none(),
                "deleted ProtectedBinary module must not return to BSL_SOURCE_ROOT after unexcluding"
            );
        }

        // 6b. ProtectedBinary -> non-V8 corrupt UTF-8 (`Unreadable`) must remain in
        //     `BSL_SOURCE_ROOT` across subsequent `init_source_root()` rebuilds so pull
        //     `workspace/diagnostic` continues clearing stale diagnostics for its URI.
        {
            let un_dir = stdx::test_temp::tempdir().unwrap();
            let un_root = un_dir.path();
            let body_path = un_root.join("Module.bsl");
            let mut payload = bsl_metadata::source_layout::V8_CONTAINER_MAGIC.to_vec();
            payload.extend_from_slice(&[1, 0, 0, 0]);
            std::fs::write(&body_path, &payload).unwrap();
            let abs_body = try_abs_utf8(body_path.clone()).unwrap();
            let (tx_u, _rx_u) = crossbeam_channel::unbounded();
            let mut st_u = GlobalState::new(tx_u);
            st_u.init_empty_source_root();
            st_u.set_workspace_root(un_root.to_path_buf()).unwrap();
            crate::server::handle_vfs_msg(
                &mut st_u,
                vec![(abs_body.clone(), Some(payload))],
                false,
            )
            .unwrap();
            st_u.init_source_root();
            st_u.bootstrap_metadata_substrate();
            st_u.vfs_done = true;
            let fid = st_u.vfs.read().file_id(&VfsPath::new(body_path.clone())).unwrap();
            crate::server::handle_vfs_msg(&mut st_u, vec![(abs_body, Some(vec![0xff]))], true)
                .unwrap();
            st_u.init_source_root();
            use base_db::SourceDatabase as _;
            let db = st_u.analysis_host.raw_database();
            assert!(db.file_is_unread(fid));
            assert!(!db.file_is_protected(fid));
            assert!(
                db.source_root_input(base_db::BSL_SOURCE_ROOT)
                    .root(db)
                    .file_set()
                    .path_for_file(&fid)
                    .is_some(),
                "non-VFS Unreadable entry must survive init_source_root rebuild"
            );
        }

        // 7. Retargeting a symlink from a free V8-protected file to a colliding EDT body
        //    must evict the non-VFS ProtectedBinary FileId from BSL_SOURCE_ROOT.
        #[cfg(unix)]
        {
            let col_dir = stdx::test_temp::tempdir().unwrap();
            let col_root = col_dir.path();
            std::fs::write(col_root.join("Configuration.xml"), "<Configuration/>").unwrap();
            std::fs::create_dir_all(col_root.join("Configuration")).unwrap();
            std::fs::write(
                col_root.join("Configuration/Configuration.mdo"),
                "<mdclass:Configuration/>",
            )
            .unwrap();
            let free = col_root.join("free.bsl");
            let mut v8 = bsl_metadata::source_layout::V8_CONTAINER_MAGIC.to_vec();
            v8.extend_from_slice(&[0x01, 0x00, 0x00, 0x00]);
            std::fs::write(&free, &v8).unwrap();
            std::fs::create_dir_all(col_root.join("CommonModules/M")).unwrap();
            let edt_col = col_root.join("CommonModules/M/Module.bsl");
            std::fs::write(&edt_col, "//edt").unwrap();
            let alias = col_root.join("alias.bsl");
            std::os::unix::fs::symlink(&free, &alias).unwrap();
            let abs_alias = try_abs_utf8(alias.clone()).unwrap();
            let (tx_c, _rx_c) = crossbeam_channel::unbounded();
            let mut st_c = GlobalState::new(tx_c);
            st_c.init_empty_source_root();
            st_c.set_workspace_root(col_root.to_path_buf()).unwrap();
            crate::server::handle_vfs_msg(&mut st_c, vec![(abs_alias.clone(), Some(v8))], false)
                .unwrap();
            st_c.init_source_root();
            st_c.bootstrap_metadata_substrate();
            st_c.vfs_done = true;
            let alias_fid = st_c.vfs.read().file_id(&VfsPath::new(alias.clone())).unwrap();
            std::fs::remove_file(&alias).unwrap();
            std::os::unix::fs::symlink(&edt_col, &alias).unwrap();
            crate::server::handle_vfs_msg(
                &mut st_c,
                vec![(abs_alias, Some(b"//edt".to_vec()))],
                true,
            )
            .unwrap();
            use base_db::SourceDatabase as _;
            let db = st_c.analysis_host.raw_database();
            assert!(
                db.source_root_input(base_db::BSL_SOURCE_ROOT)
                    .root(db)
                    .file_set()
                    .path_for_file(&alias_fid)
                    .is_none(),
                "retargeted ProtectedBinary symlink becoming colliding EDT must leave BSL_SOURCE_ROOT"
            );
        }
    }

    #[test]
    fn watch_only_config_deduplicates_stored_src_and_respects_source_root_casing() {
        #[derive(Debug)]
        struct RecordingLoader(std::sync::mpsc::Sender<vfs::loader::Config>);
        impl vfs::loader::Handle for RecordingLoader {
            fn spawn(_sender: vfs::loader::Sender) -> Self
            where
                Self: Sized,
            {
                unreachable!("injected via with_loader")
            }
            fn set_config(&mut self, config: vfs::loader::Config) {
                let _ = self.0.send(config);
            }
            fn set_watch_only_files(&mut self, _files: Vec<paths::AbsPathBuf>) {}
            fn invalidate(&mut self, _path: paths::AbsPathBuf) {}
            fn load_sync(&mut self, _path: &paths::AbsPath) -> Option<Vec<u8>> {
                None
            }
        }

        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("cf")).unwrap();
        std::fs::write(root.join("cf/Configuration.xml"), "<Configuration/>").unwrap();
        std::fs::create_dir_all(root.join("SRC")).unwrap();
        std::fs::create_dir_all(root.join("P/SRC")).unwrap();
        std::fs::write(root.join("P/SRC/Configuration.xml"), "<Configuration/>").unwrap();
        let ext_path = if root.join("P/src").is_dir() { "P/src" } else { "P/SRC" };
        std::fs::write(
            root.join("bsl-analyzer.toml"),
            format!(
                "[source]\nroot = \"cf\"\nextensions = [{{ name = \"E\", path = \"{ext_path}\", scope = \"InfoBase\" }}]\n"
            ),
        )
        .unwrap();

        let (configs_tx, configs_rx) = std::sync::mpsc::channel();
        let (sender, _receiver) = crossbeam_channel::unbounded();
        let (_loader_tx, loader_receiver) = crossbeam_channel::bounded(4);
        let mut state = GlobalState::with_loader(
            sender,
            Box::new(RecordingLoader(configs_tx)),
            loader_receiver,
        );
        state.init_empty_source_root();
        state.set_workspace_root(root.to_path_buf()).unwrap();

        let config = configs_rx.try_recv().expect("initial loader config");
        let watch_dirs: Vec<PathBuf> = config
            .load
            .iter()
            .flat_map(|entry| match entry {
                vfs::loader::Entry::WatchOnlyDirs(dirs) => {
                    dirs.iter().map(|p| PathBuf::from(p.as_str())).collect::<Vec<_>>()
                }
                _ => Vec::new(),
            })
            .collect();
        let watch_files: Vec<PathBuf> = config
            .load
            .iter()
            .flat_map(|entry| match entry {
                vfs::loader::Entry::WatchOnlyFiles(files) => {
                    files.iter().map(|p| PathBuf::from(p.as_str())).collect::<Vec<_>>()
                }
                _ => Vec::new(),
            })
            .collect();

        let stored_src = root.join("SRC");
        let lower_src = root.join("src");
        assert_eq!(
            watch_dirs.iter().filter(|d| **d == stored_src).count(),
            1,
            "stored root SRC must be watched once: {watch_dirs:?}"
        );
        assert!(
            !watch_dirs.contains(&lower_src),
            "canonical lowercase src must not duplicate stored SRC: {watch_dirs:?}"
        );
        assert!(
            !watch_files.contains(&root.join("P/SRC/Configuration.xml")),
            "already-loaded extension descriptor must not leak into WatchOnlyFiles: {watch_files:?}"
        );

        #[cfg(unix)]
        {
            let alias = root.join("P/alias_src");
            std::os::unix::fs::symlink(root.join("P/SRC"), &alias).unwrap();
            let source_roots = vec![alias];
            let resolved = project_model::resolve_root_paths(&source_roots);
            assert!(
                project_model::is_path_covered_by_roots(
                    &root.join("P/SRC/Configuration.xml"),
                    &source_roots,
                    &resolved
                ),
                "resolved source root must cover paths under its canonical target"
            );

            // A file symlink outside `source_roots` pointing inside `source_roots` must
            // remain watched so replacing the symlink in its own directory is observed.
            let sym_dir = stdx::test_temp::tempdir().unwrap();
            let sym_root = sym_dir.path();
            std::fs::create_dir_all(sym_root.join("erp_cf/src/Configuration")).unwrap();
            let cfg_mdo = r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>ERP</name></mdclass:Configuration>"#;
            std::fs::write(sym_root.join("erp_cf/src/Configuration/Configuration.mdo"), cfg_mdo)
                .unwrap();
            let target_pmf = sym_root.join("erp_cf/src/base.txt");
            std::fs::write(&target_pmf, "Base-Project: erp_cf\n").unwrap();
            std::fs::create_dir_all(sym_root.join("ext/DT-INF")).unwrap();
            let pmf_link = sym_root.join("ext/DT-INF/PROJECT.PMF");
            std::os::unix::fs::symlink(&target_pmf, &pmf_link).unwrap();
            std::fs::write(sym_root.join("bsl-analyzer.toml"), "[source]\nroot = \"erp_cf\"\n")
                .unwrap();
            let (tx_sym, _rx_sym) = crossbeam_channel::unbounded();
            let (cfg_tx_sym, _cfg_rx_sym) = std::sync::mpsc::channel();
            let (_l_tx_sym, l_rx_sym) = crossbeam_channel::bounded(4);
            let mut st_sym =
                GlobalState::with_loader(tx_sym, Box::new(RecordingLoader(cfg_tx_sym)), l_rx_sym);
            st_sym.init_empty_source_root();
            st_sym.set_workspace_root(sym_root.to_path_buf()).unwrap();
            assert!(
                st_sym.topology_watch_only_paths().contains(&pmf_link),
                "symlinked PROJECT.PMF pointing inside source_roots must stay in WatchOnlyFiles"
            );

            // A symlink `src -> cfe` must not deduplicate away the `cfe` priority
            // container directory whose name `vfs-notify` keys on.
            let cfe_dir = stdx::test_temp::tempdir().unwrap();
            let cfe_root = cfe_dir.path();
            std::fs::create_dir_all(cfe_root.join("cf")).unwrap();
            std::fs::write(cfe_root.join("cf/Configuration.xml"), "<Configuration/>").unwrap();
            std::fs::create_dir_all(cfe_root.join("cfe")).unwrap();
            std::os::unix::fs::symlink(cfe_root.join("cfe"), cfe_root.join("src")).unwrap();
            std::fs::write(
                cfe_root.join("bsl-analyzer.toml"),
                "[source]\nroot = \"cf\"\nexternals = []\n",
            )
            .unwrap();
            let (tx_cfe, _rx_cfe) = crossbeam_channel::unbounded();
            let (cfg_tx_cfe, cfg_rx_cfe) = std::sync::mpsc::channel();
            let (_l_tx_cfe, l_rx_cfe) = crossbeam_channel::bounded(4);
            let mut st_cfe =
                GlobalState::with_loader(tx_cfe, Box::new(RecordingLoader(cfg_tx_cfe)), l_rx_cfe);
            st_cfe.init_empty_source_root();
            st_cfe.set_workspace_root(cfe_root.to_path_buf()).unwrap();
            let cfe_cfg = cfg_rx_cfe.try_recv().expect("cfe loader config");
            let cfe_watch_dirs: Vec<PathBuf> = cfe_cfg
                .load
                .iter()
                .flat_map(|entry| match entry {
                    vfs::loader::Entry::WatchOnlyDirs(dirs) => {
                        dirs.iter().map(|p| PathBuf::from(p.as_str())).collect::<Vec<_>>()
                    }
                    _ => Vec::new(),
                })
                .collect();
            assert!(
                cfe_watch_dirs.contains(&cfe_root.join("cfe")),
                "symlink src -> cfe must not drop cfe from WatchOnlyDirs: {cfe_watch_dirs:?}"
            );

            // A symlink `epf/P -> ../erf/P` shares its final name and depth, but has a
            // different parent and must not deduplicate away `erf/P`.
            let ext_sym_dir = stdx::test_temp::tempdir().unwrap();
            let ext_sym_root = ext_sym_dir.path();
            std::fs::create_dir_all(ext_sym_root.join("cf")).unwrap();
            std::fs::write(ext_sym_root.join("cf/Configuration.xml"), "<Configuration/>").unwrap();
            std::fs::create_dir_all(ext_sym_root.join("epf")).unwrap();
            std::fs::create_dir_all(ext_sym_root.join("erf/P")).unwrap();
            std::os::unix::fs::symlink("../erf/P", ext_sym_root.join("epf/P")).unwrap();
            std::fs::write(
                ext_sym_root.join("bsl-analyzer.toml"),
                "[source]\nroot = \"cf\"\nextensions = []\n",
            )
            .unwrap();
            let (tx_ext_sym, _rx_ext_sym) = crossbeam_channel::unbounded();
            let (cfg_tx_ext_sym, cfg_rx_ext_sym) = std::sync::mpsc::channel();
            let (_l_tx_ext_sym, l_rx_ext_sym) = crossbeam_channel::bounded(4);
            let mut st_ext_sym = GlobalState::with_loader(
                tx_ext_sym,
                Box::new(RecordingLoader(cfg_tx_ext_sym)),
                l_rx_ext_sym,
            );
            st_ext_sym.init_empty_source_root();
            st_ext_sym.set_workspace_root(ext_sym_root.to_path_buf()).unwrap();
            let ext_sym_cfg = cfg_rx_ext_sym.try_recv().expect("ext_sym loader config");
            let ext_sym_watch_dirs: Vec<PathBuf> = ext_sym_cfg
                .load
                .iter()
                .flat_map(|entry| match entry {
                    vfs::loader::Entry::WatchOnlyDirs(dirs) => {
                        dirs.iter().map(|p| PathBuf::from(p.as_str())).collect::<Vec<_>>()
                    }
                    _ => Vec::new(),
                })
                .collect();
            assert!(
                ext_sym_watch_dirs.contains(&ext_sym_root.join("epf/P"))
                    && ext_sym_watch_dirs.contains(&ext_sym_root.join("erf/P")),
                "symlink epf/P -> ../erf/P must keep both parents in WatchOnlyDirs: {ext_sym_watch_dirs:?}"
            );
        }

        // When `root = "src/cf"` lives under stored `SRC/cf`, the EDT sibling search
        // parent (`src`) must deduplicate against stored `SRC` in WatchOnlyDirs.
        let nested_dir = stdx::test_temp::tempdir().unwrap();
        let nested_root = nested_dir.path();
        std::fs::create_dir_all(nested_root.join("SRC/cf")).unwrap();
        std::fs::write(nested_root.join("SRC/cf/Configuration.xml"), "<Configuration/>").unwrap();
        let nested_cfg_root = if nested_root.join("src/cf").is_dir() { "src/cf" } else { "SRC/cf" };
        std::fs::write(
            nested_root.join("bsl-analyzer.toml"),
            format!("[source]\nroot = \"{nested_cfg_root}\"\nexternals = []\n"),
        )
        .unwrap();
        let (nested_cfg_tx, nested_cfg_rx) = std::sync::mpsc::channel();
        let (nested_tx, _nested_rx) = crossbeam_channel::unbounded();
        let (_nested_l_tx, nested_l_rx) = crossbeam_channel::bounded(4);
        let mut nested_state = GlobalState::with_loader(
            nested_tx,
            Box::new(RecordingLoader(nested_cfg_tx)),
            nested_l_rx,
        );
        nested_state.init_empty_source_root();
        nested_state.set_workspace_root(nested_root.to_path_buf()).unwrap();
        let nested_cfg = nested_cfg_rx.try_recv().expect("nested loader config");
        let nested_watch_dirs: Vec<PathBuf> = nested_cfg
            .load
            .iter()
            .flat_map(|entry| match entry {
                vfs::loader::Entry::WatchOnlyDirs(dirs) => {
                    dirs.iter().map(|p| PathBuf::from(p.as_str())).collect::<Vec<_>>()
                }
                _ => Vec::new(),
            })
            .collect();
        assert_eq!(
            nested_watch_dirs.iter().filter(|d| **d == nested_root.join("SRC")).count(),
            1,
            "stored SRC must appear once when also an EDT sibling search parent: {nested_watch_dirs:?}"
        );
        assert!(
            !nested_watch_dirs.contains(&nested_root.join("src")),
            "lowercase src from sibling search parent must not duplicate stored SRC: {nested_watch_dirs:?}"
        );

        // Creating priority container `SRC/cfe` under stored `SRC` must trigger topology
        // reload through `process_watch_only` on case-insensitive volumes.
        if root.join("src").is_dir() {
            let prio_dir = stdx::test_temp::tempdir().unwrap();
            let prio_root = prio_dir.path();
            std::fs::create_dir_all(prio_root.join("SRC")).unwrap();
            std::fs::create_dir_all(prio_root.join("cf")).unwrap();
            std::fs::write(prio_root.join("cf/Configuration.xml"), "<Configuration/>").unwrap();
            std::fs::create_dir_all(prio_root.join("cfe/E")).unwrap();
            std::fs::write(
                prio_root.join("cfe/E/Configuration.xml"),
                "<MetaDataObject><Configuration><Properties><Name>E</Name><ConfigurationExtensionPurpose>AddOn</ConfigurationExtensionPurpose></Properties></Configuration></MetaDataObject>",
            )
            .unwrap();
            std::fs::write(
                prio_root.join("bsl-analyzer.toml"),
                "[source]\nroot = \"cf\"\nexternals = []\n",
            )
            .unwrap();
            let (prio_cfg_tx, _prio_cfg_rx) = std::sync::mpsc::channel();
            let (prio_tx, _prio_rx) = crossbeam_channel::unbounded();
            let (_prio_l_tx, prio_l_rx) = crossbeam_channel::bounded(4);
            let mut prio_state = GlobalState::with_loader(
                prio_tx,
                Box::new(RecordingLoader(prio_cfg_tx)),
                prio_l_rx,
            );
            prio_state.init_empty_source_root();
            prio_state.set_workspace_root(prio_root.to_path_buf()).unwrap();
            prio_state.vfs_done = true;
            assert_eq!(prio_state.project.as_ref().unwrap().extension_paths().len(), 1);
            let created = prio_root.join("SRC/cfe");
            std::fs::create_dir_all(&created).unwrap();
            crate::server::process_watch_only(
                &mut prio_state,
                vec![paths::AbsPathBuf::assert_utf8(created)],
            )
            .unwrap();
            assert_eq!(
                prio_state.project.as_ref().unwrap().extension_paths().len(),
                0,
                "creating SRC/cfe must trigger live priority-container reload"
            );
        }
    }
}
