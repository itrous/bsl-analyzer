use std::path::PathBuf;
use std::sync::Arc;

use bsl_metadata::Configuration;

use super::{
    active_root_format_in_metadata_source, common_attribute_set, heap_estimate,
    inspection_origin_for_path, parse_common_module_query, parse_defined_type_query,
    parse_event_subscription_query, parse_http_service_query, parse_integration_service_query,
    parse_mdo_query, parse_read_object_query, parse_register_query, parse_role_query,
    parse_scheduled_job_query, parse_subsystem_query, parse_web_service_query,
    service_relative_uri, CommonModuleFile, DefinedTypeFile, EventSubscriptionFile,
    HTTPServiceFile, IntegrationServiceFile, MdoFiles, MetadataDb, MetadataListingInput,
    ReadObjectFile, RoleFiles, ScheduledJobFile, SubsystemFile, WebServiceFile,
};

#[salsa::interned(debug, heap_size = heap_estimate::configuration_path_input_heap)]
pub struct ConfigurationPathInput {
    pub path: String,
    #[returns(copy)]
    pub root_revision: u32,
}

pub fn intern_configuration_path<'db>(
    db: &'db dyn salsa::Database,
    raw_path: &str,
    root_revision: u32,
) -> ConfigurationPathInput<'db> {
    let canonical = canonicalize_configuration_path(raw_path);
    ConfigurationPathInput::new(db, canonical, root_revision)
}

/// Per-config-root revision counter, as a Salsa input so that config-dependent
/// queries which read it (via [`intern_configuration_path`] callers running
/// inside a tracked query) record a dependency on the specific root. Bumping one
/// root's revision then invalidates only the queries that touched that root,
/// instead of a single global counter invalidating every configuration.
#[salsa::input(debug, heap_size = stdx::heap::zero)]
pub struct ConfigRevisionInput {
    #[returns(copy)]
    pub revision: u32,
}

pub(crate) fn canonicalize_configuration_path(raw_path: &str) -> String {
    if cfg!(windows) {
        let trimmed = raw_path.strip_prefix(r"\\?\").unwrap_or(raw_path);
        let mut s = trimmed.replace('\\', "/");
        s.make_ascii_lowercase();
        s
    } else if raw_path.contains('\\') {
        raw_path.replace('\\', "/")
    } else {
        raw_path.to_owned()
    }
}

/// What a registered config root is. The label in `paths` tells the base from
/// the rest; the kind tells an extension from an external object, which shares
/// the extension's per-file plumbing (own-root matching, chain entry, listing)
/// but is a leaf: it sees every extension and no one sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootKind {
    Base,
    Extension,
    /// An external data processor or report export (EPF/ERF), of the kind the
    /// project established when it validated the root.
    External(bsl_metadata::ExternalObjectKind),
}

impl RootKind {
    /// The legacy reading of a label list: the unlabelled slot is the base and
    /// every other one an extension. External objects enter via the host
    /// project-to-snapshot adapter (`ide_host_core::workspace_configs_from_project`).
    pub fn from_labels(paths: &[(Option<String>, PathBuf)]) -> Vec<RootKind> {
        paths
            .iter()
            .map(|(label, _)| if label.is_none() { RootKind::Base } else { RootKind::Extension })
            .collect()
    }
}

/// Existing explicit settings tied to the project's main configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectCompilationOverrides {
    pub compatibility_mode: Option<String>,
    pub ordinary_app_support: Option<bool>,
}

/// Atomic roots and compilation choices. A single input prevents a reload from
/// exposing new owner paths with dependency closures from the previous project.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceConfigsSnapshot {
    /// Config roots in declaration order. At most one `None` label — the base;
    /// an extension-only project has none, and every entry is an extension or
    /// an external object.
    pub paths: Vec<(Option<String>, PathBuf)>,
    /// Compilation choices for external root slots; their owner roots stay outside topology.
    pub external_owners: Vec<(usize, bsl_config::ExternalConfigurationOwner)>,
    /// Existing explicit main-project settings; never inherited by a different owner.
    pub compilation_overrides: ProjectCompilationOverrides,
    /// Per entry (same order as `paths`): what the root is.
    pub kinds: Vec<RootKind>,
    /// Installation scope per root; base and external roots have no extension scope.
    pub extension_scopes: Vec<Option<bsl_metadata::ExtensionScope>>,
    /// Canonicalized counterpart of `paths` (same order) — what per-file
    /// longest-prefix matching uses, so a symlinked workspace still matches.
    pub canonical_paths: Vec<PathBuf>,
    /// Original configured root spelling when `paths` was canonicalized; disk loaders
    /// use it so a pause covering the declared spelling still gates reads through a
    /// symlinked root. Empty means `paths` itself is the walked spelling.
    pub walked_paths: Vec<PathBuf>,
    /// Per entry: ordered transitive dependency chain (indices into `paths`,
    /// dependencies first, the entry itself excluded). Empty for the base and
    /// for independent extensions — which keeps the pre-dependency semantics:
    /// a file sees the base plus its own extension only. For an external object
    /// it is what the topology gave it: every extension in topological order
    /// unless the object narrowed its view with `dependsOn`.
    pub closures: Vec<Vec<usize>>,
    /// Global root order for whole-workspace composition: the base first when the
    /// project has one, then extensions in dependencies-before-dependents order.
    /// Indices point into
    /// `paths`; unlike `closures`, this is the designer-wide view used when no
    /// file anchors visibility.
    pub topological_order: Vec<usize>,
    /// Topology fingerprint (full hex digest) when built from a validated
    /// project; `None` for legacy path-only registration.
    pub fingerprint: Option<String>,
    /// The project's `[source].exclude`. Part of this one value so a reload that
    /// narrows the project never shows new roots with old exclusions or the reverse;
    /// no metadata loader reads anything inside these directories.
    pub source_exclusions: stdx::path_exclusion::ExcludedPaths,
}

impl WorkspaceConfigsSnapshot {
    /// Legacy shape: bare roots, no dependency edges. Every extension is
    /// independent, exactly the pre-`dependsOn` visibility.
    pub fn from_paths(paths: Vec<(Option<String>, PathBuf)>) -> Self {
        let walked_paths = paths.iter().map(|(_, p)| p.clone()).collect();
        let canonical_paths = paths
            .iter()
            .map(|(_, p)| std::fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
            .collect();
        let closures = vec![Vec::new(); paths.len()];
        let topological_order = (0..paths.len()).collect();
        let kinds = RootKind::from_labels(&paths);
        let extension_scopes = vec![None; paths.len()];
        Self {
            paths,
            external_owners: Vec::new(),
            compilation_overrides: ProjectCompilationOverrides::default(),
            kinds,
            extension_scopes,
            canonical_paths,
            walked_paths,
            closures,
            topological_order,
            fingerprint: None,
            source_exclusions: stdx::path_exclusion::ExcludedPaths::default(),
        }
    }

    /// Replace each configured root spelling with its canonical form. For hosts
    /// whose file universe is enumerated canonically (the MCP resident/graph
    /// scans): substrate back-links join a root against a canonical `.bsl`
    /// path, so the registered roots must be canonical too or the reverse
    /// lookup misses on a symlinked workspace.
    pub fn canonicalized(mut self) -> Self {
        if self.walked_paths.is_empty() {
            self.walked_paths = self.paths.iter().map(|(_, path)| path.clone()).collect();
        }
        for (_, owner) in &mut self.external_owners {
            match owner {
                bsl_config::ExternalConfigurationOwner::Selected(root)
                | bsl_config::ExternalConfigurationOwner::LegacyProjectDefault(root) => {
                    root.path.clone_from(&root.canonical_path);
                }
                bsl_config::ExternalConfigurationOwner::Unknown => {}
            }
        }
        for (idx, (_, path)) in self.paths.iter_mut().enumerate() {
            *path = self.canonical_paths[idx].clone();
        }
        self
    }

    /// Resolve only a published declaration; old path-only registrations retain their legacy default.
    pub fn external_owner(&self, index: usize) -> Option<bsl_config::ExternalConfigurationOwner> {
        if !self.is_external(index) {
            return None;
        }
        if let Some((_, owner)) = self.external_owners.iter().find(|(slot, _)| *slot == index) {
            return Some(owner.clone());
        }
        Some(self.paths.iter().enumerate().find(|(_, (label, _))| label.is_none()).map_or(
            bsl_config::ExternalConfigurationOwner::Unknown,
            |(index, (_, path))| {
                bsl_config::ExternalConfigurationOwner::LegacyProjectDefault(
                    bsl_config::OwnerConfigurationRoot {
                        path: path.clone(),
                        canonical_path: self.canonical_paths[index].clone(),
                    },
                )
            },
        ))
    }

    /// Visit every prepared root `(index, kind, configured, canonical)` without
    /// allocating a `Vec` or cloning `PathBuf`s. Indices `0..self.paths.len()` match
    /// `self.paths`; indices `>= self.paths.len()` are distinct external compilation owners.
    pub(crate) fn for_each_prepared_root(
        &self,
        mut f: impl FnMut(usize, RootKind, &std::path::Path, &std::path::Path),
    ) {
        for (index, (_, path)) in self.paths.iter().enumerate() {
            f(index, self.kinds[index], path, &self.canonical_paths[index]);
        }
        if self.external_owners.is_empty() {
            return;
        }
        let mut next_index = self.paths.len();
        for (owner_pos, (_, owner)) in self.external_owners.iter().enumerate() {
            let Some(root) = owner.compilation_root() else {
                continue;
            };
            let seen_in_paths =
                self.canonical_paths.iter().any(|canonical| canonical == &root.canonical_path);
            if seen_in_paths {
                continue;
            }
            let seen_earlier = self.external_owners[..owner_pos].iter().any(|(_, prev)| {
                prev.compilation_root()
                    .is_some_and(|prev_root| prev_root.canonical_path == root.canonical_path)
            });
            if seen_earlier {
                continue;
            }
            f(next_index, RootKind::Base, &root.path, &root.canonical_path);
            next_index += 1;
        }
    }

    /// Roots whose declarations must be prepared, with additional owners kept out of topology.
    pub fn prepared_roots(&self) -> Vec<(RootKind, PathBuf, PathBuf)> {
        let mut roots = Vec::with_capacity(self.paths.len() + self.external_owners.len());
        self.for_each_prepared_root(|_, kind, configured, canonical| {
            roots.push((kind, configured.to_path_buf(), canonical.to_path_buf()));
        });
        roots
    }

    pub fn is_external(&self, idx: usize) -> bool {
        self.kinds.get(idx).is_some_and(|kind| matches!(kind, RootKind::External(_)))
    }

    /// Whether any registered root is an external object.
    pub fn has_externals(&self) -> bool {
        (0..self.paths.len()).any(|idx| self.is_external(idx))
    }

    pub fn has_base(&self) -> bool {
        self.kinds.contains(&RootKind::Base)
    }

    /// The slot of the root owning `path`: the longest registered root — by its
    /// configured or its canonical spelling — that is a prefix of it.
    pub fn owner_of_path(&self, path: &std::path::Path) -> Option<usize> {
        let mut best: Option<(usize, usize)> = None;
        for (idx, ((_, configured), canonical)) in
            self.paths.iter().zip(&self.canonical_paths).enumerate()
        {
            if let Some(len) =
                crate::vfs_helpers::match_root_prefix_len(path, configured, canonical)
            {
                if best.is_none_or(|(best_len, _)| len >= best_len) {
                    best = Some((len, idx));
                }
            }
        }
        best.map(|(_, idx)| idx)
    }

    pub fn owner_kind_of_path(&self, path: &std::path::Path) -> Option<RootKind> {
        self.owner_of_path(path).map(|idx| self.kinds[idx])
    }

    /// The external root owning `path`, with its kind: the configured spelling
    /// (so a relative object path can be cut from a file enumerated either way,
    /// the caller strips whichever prefix matches) and the export's kind.
    pub fn external_root_of_path(
        &self,
        path: &std::path::Path,
    ) -> Option<(PathBuf, PathBuf, bsl_metadata::ExternalObjectKind)> {
        let idx = self.owner_of_path(path)?;
        match self.kinds[idx] {
            RootKind::External(kind) => {
                Some((self.paths[idx].1.clone(), self.canonical_paths[idx].clone(), kind))
            }
            _ => None,
        }
    }

    /// The designer's view of the project: the base and its extensions in
    /// topological order, external objects left out. What a consumer with no
    /// file to anchor visibility to composes over — an external object is
    /// visible from its own files only.
    pub fn designer_order(&self) -> impl Iterator<Item = usize> + '_ {
        self.topological_order.iter().copied().filter(|&idx| !self.is_external(idx))
    }

    /// The designer's view followed by every external object: what a lookup
    /// keyed by `(kind, name)` composes over. An external kind never names a
    /// designer object, so the externals at the tail shadow nothing and are the
    /// only roots that hold their own kinds.
    pub fn inventory_order(&self) -> impl Iterator<Item = usize> + '_ {
        let externals = self.topological_order.iter().copied().filter(|&idx| self.is_external(idx));
        self.designer_order().chain(externals)
    }
}

#[salsa::input(singleton, debug, heap_size = heap_estimate::workspace_configs_input_heap)]
pub struct WorkspaceConfigsInput {
    #[returns(clone)]
    pub snapshot: Arc<WorkspaceConfigsSnapshot>,
}

/// Fallback revision counter for files that match no registered config root
/// (e.g. a single file opened without a workspace). Such reads record a
/// dependency here; coarse "everything changed" events bump it. A separate type
/// from the per-root [`ConfigRevisionInput`] so it can be a Salsa singleton:
/// there is exactly one global fallback per database.
#[salsa::input(singleton, debug, heap_size = stdx::heap::zero)]
pub struct GlobalConfigRevisionInput {
    #[returns(copy)]
    pub revision: u32,
}

/// Whether the host's initial workspace load has completed. Defaults to `true`
/// (batch analysis, the graph build, MCP and tests have no boot window); the
/// LSP server sets it to `false` while the initial VFS scan streams in and back
/// to `true` in its finalize, right before the metadata bootstrap and warm-up.
///
/// The whole-configuration loader consults it so that nothing computed during
/// the boot window can trigger the full-config XML parse — minutes of
/// non-cancellable work inside a single query, against a workspace that is not
/// even fully on disk in the VFS yet. The flag is a Salsa input (not a plain
/// field) so the read inside a calling query records a dependency: the finalize
/// flip then invalidates anything that resolved against the gated stub.
#[salsa::input(singleton, debug, heap_size = stdx::heap::zero)]
pub struct WorkspaceLoadStateInput {
    #[returns(copy)]
    pub complete: bool,
}

// Keyed by config root (base config + each extension), so the cache holds one entry
// per root, not per file/module — its size tracks the number of configurations, which
// is small. The cap must exceed the realistic number of extension roots: the graph
// build pre-warms every root before its parallel region (a per-root reload there would
// re-enter the metadata loader's `rayon::scope` inside a worker thread), so an eviction
// under the cap would let that load run in parallel and break the build's concurrency
// invariant. 1024 is far above any real extension count while still bounded.
#[salsa::tracked(
    eviction(policy = sieve, capacity = 1024),
    heap_size = heap_estimate::configuration_heap,
    returns(clone)
)]
pub fn load_configuration<'db>(
    db: &'db dyn salsa::Database,
    path_input: ConfigurationPathInput<'db>,
) -> Arc<Configuration> {
    load_configuration_from_disk(db, path_input, false)
}

/// Whole-configuration load including inspection-only payloads (`ObjectReadProperties`
/// and `read_objects`) for `metadata tree` and inspection parity checks. Kept separate
/// from [`load_configuration`] so semantic paths (graph build, diagnostics, inference,
/// references) do not hold hundreds of MiB of member synonyms, choice trees, and origin
/// strings in every base and extension configuration.
#[salsa::tracked(
    lru = 16,
    heap_size = heap_estimate::configuration_heap,
    returns(clone)
)]
pub fn load_configuration_for_inspection<'db>(
    db: &'db dyn salsa::Database,
    path_input: ConfigurationPathInput<'db>,
) -> Arc<Configuration> {
    load_configuration_from_disk(db, path_input, true)
}

pub(crate) fn with_db_cancel_hook<R>(db: &dyn salsa::Database, f: impl FnOnce() -> R) -> R {
    let db_ptr: *const dyn salsa::Database = db;
    let _cancel = stdx::read_gate::with_thread_cancel(move || {
        // SAFETY: `db` outlives this guard, and the hook is consulted only on this
        // thread while waiting inside this scope; it never escapes the call.
        let db = unsafe { &*db_ptr };
        db.unwind_if_revision_cancelled();
        false
    });
    f()
}

fn load_configuration_from_disk<'db>(
    db: &'db dyn salsa::Database,
    path_input: ConfigurationPathInput<'db>,
    include_inspection: bool,
) -> Arc<Configuration> {
    let _span = tracing::info_span!("load_configuration", include_inspection).entered();

    let path_str = path_input.path(db);
    let snapshot = WorkspaceConfigsInput::try_get(db).map(|input| input.snapshot(db));
    let (path, walked_path, configured_path) = snapshot
        .as_ref()
        .and_then(|snapshot| {
            snapshot.paths.iter().enumerate().find_map(|(index, (_, configured))| {
                [configured, &snapshot.canonical_paths[index]]
                    .into_iter()
                    .any(|root| {
                        canonicalize_configuration_path(&root.to_string_lossy()) == *path_str
                    })
                    .then(|| {
                        let canonical = snapshot
                            .canonical_paths
                            .get(index)
                            .filter(|path| !path.as_os_str().is_empty())
                            .cloned()
                            .unwrap_or_else(|| configured.clone());
                        let walked = snapshot
                            .walked_paths
                            .get(index)
                            .filter(|path| !path.as_os_str().is_empty())
                            .cloned()
                            .unwrap_or_else(|| configured.clone());
                        (canonical, walked, configured.clone())
                    })
            })
        })
        .unwrap_or_else(|| {
            let p = PathBuf::from(&path_str);
            (p.clone(), p.clone(), p)
        });

    tracing::warn!(?path, "METADATA LOAD: loading configuration from directory");

    let excluded = source_exclusions_for(db, path_input);
    // A configuration load waits on the source pause gate. Run it on a dedicated
    // thread with its own pool and thread-local cancellation hooks; this query polls
    // its own Salsa cancellation (local token and shared revision flag) and unwinds
    // while the loader and its workers stop at the next gate wait. The walked alias
    // is installed only on those threads, so pauses covering the configured spelling
    // still stop reads through the canonical root without changing what is loaded.
    let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let loader_cancelled = std::sync::Arc::clone(&cancelled);
    let loader_path = path.clone();
    let loader_walked = (walked_path != path).then_some(walked_path);
    let loader_snapshot = snapshot;
    let excluded = excluded;
    let (sender, receiver) = std::sync::mpsc::channel();
    let mut handle = Some(
        std::thread::Builder::new()
            .name("metadata-load".into())
            .spawn(move || {
                stdx::read_gate::set_thread_path_alias(
                    loader_path.clone(),
                    loader_walked.clone().unwrap_or_else(|| loader_path.clone()),
                );
                let thread_flag = std::sync::Arc::clone(&loader_cancelled);
                let _cancel = stdx::read_gate::with_thread_cancel(move || {
                    thread_flag.load(std::sync::atomic::Ordering::SeqCst)
                });
                let load = || {
                    if include_inspection {
                        bsl_metadata::load_from_directory_scoped_with_origins(
                            &loader_path,
                            &excluded,
                            &|main| inspection_origin_for_path(loader_snapshot.as_deref(), main),
                        )
                    } else {
                        bsl_metadata::load_from_directory_semantic(&loader_path, &excluded)
                    }
                };
                let threads = rayon::current_num_threads().max(1);
                let pool = rayon::ThreadPoolBuilder::new()
                    .thread_name(|index| format!("metadata-worker-{index}"))
                    .num_threads(threads)
                    .start_handler({
                        let flag = std::sync::Arc::clone(&loader_cancelled);
                        let canonical = loader_path.clone();
                        let walked = loader_walked.clone();
                        move |_| {
                            if let Some(walked) = &walked {
                                stdx::read_gate::set_thread_path_alias(
                                    canonical.clone(),
                                    walked.clone(),
                                );
                            }
                            let flag = std::sync::Arc::clone(&flag);
                            let guard = stdx::read_gate::with_thread_cancel(move || {
                                flag.load(std::sync::atomic::Ordering::SeqCst)
                            });
                            std::mem::forget(guard);
                        }
                    })
                    .build();
                let result = match pool {
                    Ok(pool) => pool.install(load),
                    Err(_) => load(),
                };
                let _ = sender.send(result);
            })
            .expect("spawn metadata loader"),
    );
    let result = loop {
        match receiver.recv_timeout(std::time::Duration::from_millis(50)) {
            Ok(result) => break result,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                let payload = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    db.unwind_if_revision_cancelled();
                }))
                .err();
                if let Some(payload) = payload {
                    cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
                    if let Some(handle) = handle.take() {
                        let _ = handle.join();
                    }
                    std::panic::resume_unwind(payload);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                break Err(bsl_metadata::MetadataError::InvalidFormat(
                    "metadata loader thread ended without a result".to_owned(),
                ));
            }
        }
    };
    if let Some(handle) = handle.take() {
        let _ = handle.join();
    }
    let mut config = result.unwrap_or_else(|e| {
        tracing::error!(error = %e, ?path, "failed to load configuration");
        Configuration::new("Configuration")
    });
    // Disk loading walks `path` (canonical), while per-kind queries (`parse_subsystem_query`,
    // `load_configuration_from_prepared_inputs`, `designer_config_roots`) record the configured
    // root spelling in `Subsystem::source_roots`. Align them so whole-config and per-kind
    // lookups agree when configured and canonical spellings differ (e.g. Windows `\\?\` or
    // symlinked workspaces).
    let canonical_root = path.to_string_lossy();
    let configured_root = configured_path.to_string_lossy();
    if configured_root != canonical_root {
        for subsystem in config.subsystems_mut() {
            for root in &mut subsystem.source_roots {
                if *root == canonical_root {
                    *root = configured_root.as_ref().to_owned();
                }
            }
        }
    }

    tracing::warn!(
        common_modules = config.common_modules().len(),
        metadata_objects = config.metadata_objects().len(),
        "METADATA LOAD: configuration loaded successfully"
    );

    Arc::new(config)
}

/// Build a complete configuration from the owner's prepared listing and this
/// storage's source-file inputs. This path intentionally has no filesystem walk;
/// every parser below consumes a FileId accepted by the shared owner.
#[salsa::tracked(
    eviction(policy = sieve, capacity = 1024),
    heap_size = heap_estimate::configuration_heap,
    returns(clone)
)]
pub fn load_configuration_from_prepared_inputs<'db>(
    db: &'db dyn crate::RootDatabase,
    path_input: ConfigurationPathInput<'db>,
    listing: MetadataListingInput,
) -> Arc<Configuration> {
    let _span = tracing::info_span!("load_configuration_from_prepared_inputs").entered();
    let root = path_input.path(db);
    let _ = path_input.root_revision(db);
    let source_root_path = WorkspaceConfigsInput::try_get(db)
        .and_then(|input| {
            input
                .snapshot(db)
                .paths
                .iter()
                .find(|(_, path)| canonicalize_configuration_path(&path.to_string_lossy()) == *root)
                .map(|(_, path)| path.clone())
        })
        .unwrap_or_else(|| PathBuf::from(root));

    let mut config = Configuration::new("Configuration");
    if let Some(source_root) = db.try_source_root_input(base_db::METADATA_SOURCE_ROOT) {
        for (candidate_path, modes) in
            bsl_metadata::source_layout::header_candidates_for_root(&source_root_path)
        {
            let candidate = candidate_path.to_string_lossy().into_owned();
            if let Some(header) =
                base_db::resolve_vfs_path_ci_query(db, source_root, candidate, modes)
            {
                if !db.file_is_unread(header) {
                    if let Ok(header) = Configuration::from_xml_str(db.file_text_ref(header)) {
                        config.apply_source_header(&header);
                    }
                }
                // Designer wins over EDT whenever Configuration.xml exists, even if unreadable.
                break;
            }
        }
    }

    for entry in listing.entries(db).iter() {
        let files = MdoFiles::new(db, entry.kind, entry.main, entry.predefined, listing);
        if entry.kind.is_register() {
            if let Some(register) = parse_register_query(db, files) {
                config.add_register((*register).clone());
            }
        } else if let Some(object) = parse_mdo_query(db, files) {
            config.add_metadata_object((*object).clone());
        }
    }
    for entry in listing.defined_types(db).iter() {
        if let Some(value) = parse_defined_type_query(db, DefinedTypeFile::new(db, entry.main)) {
            config.add_defined_type((*value).clone());
        }
    }
    for entry in listing.common_modules(db).iter() {
        if let Some(value) = parse_common_module_query(db, CommonModuleFile::new(db, entry.main)) {
            let mut cm = (*value).clone();
            if entry
                .module_file
                .or(entry.unread_module_file)
                .is_some_and(|body_id| db.file_is_protected(body_id))
            {
                cm.set_uri(None);
                cm.set_protected(true);
            }
            config.add_common_module(cm);
        }
    }
    for entry in listing.event_subscriptions(db).iter() {
        if let Some(value) =
            parse_event_subscription_query(db, EventSubscriptionFile::new(db, entry.main))
        {
            config.add_event_subscription((*value).clone());
        }
    }
    for entry in listing.scheduled_jobs(db).iter() {
        if let Some(value) = parse_scheduled_job_query(db, ScheduledJobFile::new(db, entry.main)) {
            config.add_scheduled_job((*value).clone());
        }
    }
    for entry in listing.roles(db).iter() {
        if let Some(value) = parse_role_query(db, RoleFiles::new(db, entry.main, entry.rights)) {
            config.add_role((*value).clone());
        }
    }
    for entry in listing.http_services(db).iter() {
        if let Some(value) = parse_http_service_query(db, HTTPServiceFile::new(db, entry.main)) {
            let mut service = (*value).clone();
            if let Some(uri) =
                entry.module_file.and_then(|id| service_relative_uri(db, &source_root_path, id))
            {
                service.set_uri(uri);
            }
            config.add_http_service(service);
        }
    }
    for entry in listing.web_services(db).iter() {
        if let Some(value) = parse_web_service_query(db, WebServiceFile::new(db, entry.main)) {
            let mut service = (*value).clone();
            if let Some(uri) =
                entry.module_file.and_then(|id| service_relative_uri(db, &source_root_path, id))
            {
                service.set_uri(uri);
            }
            config.add_web_service(service);
        }
    }
    for entry in listing.integration_services(db).iter() {
        if let Some(value) =
            parse_integration_service_query(db, IntegrationServiceFile::new(db, entry.main))
        {
            config.add_integration_service((*value).clone());
        }
    }
    for entry in listing.subsystems(db).iter() {
        if let Some(value) = parse_subsystem_query(db, SubsystemFile::new(db, entry.main)) {
            config.add_subsystem((*value).clone());
        }
    }
    if let Some(input) = db.try_source_root_input(base_db::METADATA_SOURCE_ROOT) {
        let active_format = active_root_format_in_metadata_source(db, input, &source_root_path);
        let source = input.root(db);
        for id in source.file_set().iter() {
            let Some(path) = source.file_set().path_for_file(&id) else {
                continue;
            };
            let Ok(relative) = path.as_path().strip_prefix(&source_root_path) else {
                continue;
            };
            let Some(kind) = relative
                .iter()
                .next()
                .and_then(|part| part.to_str())
                .and_then(bsl_metadata::read_object::ReadObjectKind::parse)
            else {
                continue;
            };
            if !bsl_metadata::source_layout::matches_read_object_rel_path(relative, active_format) {
                continue;
            }
            if let Some(object) = parse_read_object_query(db, ReadObjectFile::new(db, kind, id)) {
                config.add_read_object((*object).clone());
            }
        }
    }
    config.apply_common_attributes(&common_attribute_set(db, listing));
    let document_journals: Vec<String> =
        listing.document_journals(db).iter().map(|entry| entry.name.clone()).collect();
    if *listing.document_journals_incomplete(db) {
        config.set_document_journals_partial(document_journals);
    } else {
        config.set_document_journals(document_journals);
    }

    tracing::debug!(%root, "built configuration from prepared metadata inputs");
    Arc::new(config)
}

/// The user's exclusions, whole, as the whole-config load of `path_input` reads them.
///
/// A projection of the workspace snapshot rather than a read of it, so a snapshot set
/// again with the same exclusions — every project reload sets one — is backdated here
/// and leaves the root's load standing instead of re-parsing it. Deliberately not
/// narrowed to the exclusions near the root: a symlink inside the root can lead
/// anywhere, and the loader must be able to refuse to follow it into any of them.
#[salsa::tracked(returns(clone))]
fn source_exclusions_for<'db>(
    db: &'db dyn salsa::Database,
    path_input: ConfigurationPathInput<'db>,
) -> stdx::path_exclusion::ExcludedPaths {
    let _ = path_input;
    WorkspaceConfigsInput::try_get(db)
        .map(|input| input.snapshot(db).source_exclusions.clone())
        .unwrap_or_default()
}

/// Project the owner kind and scope so unrelated snapshot changes can be backdated.
#[salsa::tracked]
fn configuration_context(
    db: &dyn salsa::Database,
    path: ConfigurationPathInput<'_>,
) -> Option<(RootKind, Option<bsl_metadata::ExtensionScope>)> {
    let snapshot = WorkspaceConfigsInput::try_get(db)?.snapshot(db);
    let requested = path.path(db);
    snapshot.paths.iter().enumerate().find_map(|(idx, (_, configured))| {
        let canonical = &snapshot.canonical_paths[idx];
        [configured, canonical]
            .into_iter()
            .any(|p| canonicalize_configuration_path(&p.to_string_lossy()) == *requested)
            .then(|| (snapshot.kinds[idx], snapshot.extension_scopes[idx]))
    })
}

/// The base configuration merged with one extension's overlay, memoised per
/// (base, extension) path pair. `Configuration::merged_with_extension` deep-clones the
/// whole base configuration, so without this every metadata lookup of every extension
/// file re-cloned the entire configuration — the dominant cost when analysing a
/// heavily-extended project. Keyed on the two path inputs (which carry the config-root
/// revisions), so the merge runs once per extension and re-runs only when a config
/// actually changes. The result is identical to the inline merge, just shared.
#[salsa::tracked(
    eviction(policy = sieve, capacity = 1024),
    heap_size = heap_estimate::configuration_heap,
    returns(clone)
)]
pub fn merged_configuration<'db>(
    db: &'db dyn MetadataDb,
    main_input: ConfigurationPathInput<'db>,
    extension_input: ConfigurationPathInput<'db>,
) -> Arc<Configuration> {
    let _span = tracing::info_span!("merged_configuration").entered();
    // Through the trait method, never the free query: the graph build's batch
    // databases interpose a build-wide config cache there, and bypassing it made
    // every batch re-run the whole-config XML load inside the worker pool.
    let main = db.load_configuration(main_input);
    let extension = db.load_configuration(extension_input);
    let scope =
        configuration_context(db.as_dyn_database(), extension_input).and_then(|(_, scope)| scope);
    let base_attributes = configuration_context(db.as_dyn_database(), main_input)
        .filter(|(kind, _)| *kind == RootKind::Base)
        .map(|_| main.common_attribute_set());
    Arc::new(main.merged_with_extension(&extension, scope, base_attributes))
}

/// An ordered visibility chain of config roots: the base first, then the
/// file's transitive extension dependencies, then its own extension last.
/// Interned so equal chains (every file of one extension) share one query key,
/// and so the recursive prefix of a chain is itself a chain.
#[salsa::interned(debug, heap_size = stdx::heap::zero)]
pub struct ConfigChainInput<'db> {
    #[returns(ref)]
    pub inputs: Vec<ConfigurationPathInput<'db>>,
}

/// The whole-config merge of an ordered visibility chain, composed FORWARD:
/// each overlay is applied onto the accumulated configuration, so dependencies
/// apply before their dependents and the file's own extension wins last. The
/// recursion memoizes every prefix — the chain `[base, d1, own]` reuses
/// `[base, d1]`, which is exactly the chain of `d1`'s own files. Memoized
/// entries are bounded by the number of unique prefixes: at most the sum of
/// all chain lengths, far below the LRU cap for realistic extension counts.
#[salsa::tracked(
    eviction(policy = sieve, capacity = 1024),
    heap_size = heap_estimate::configuration_heap,
    returns(clone)
)]
pub fn chain_configuration<'db>(
    db: &'db dyn MetadataDb,
    chain: ConfigChainInput<'db>,
) -> Arc<Configuration> {
    let _span = tracing::info_span!("chain_configuration").entered();
    let inputs = chain.inputs(db.as_dyn_database());
    match inputs.split_last() {
        None => Arc::new(Configuration::new("Configuration")),
        Some((only, [])) => {
            let config = db.load_configuration(*only);
            match configuration_context(db.as_dyn_database(), *only) {
                Some((RootKind::Extension, Some(scope))) => {
                    let mut standalone = (*config).clone();
                    standalone.apply_extension_common_attributes(*scope);
                    Arc::new(standalone)
                }
                Some((RootKind::Extension, None)) => {
                    let mut standalone = (*config).clone();
                    standalone.apply_legacy_common_attributes();
                    Arc::new(standalone)
                }
                _ => config,
            }
        }
        Some((last, prefix)) => {
            let prefix_chain = ConfigChainInput::new(db.as_dyn_database(), prefix.to_vec());
            let base = chain_configuration(db, prefix_chain);
            let overlay = db.load_configuration(*last);
            let scope =
                configuration_context(db.as_dyn_database(), *last).and_then(|(_, scope)| scope);
            let main = inputs
                .iter()
                .find(|input| {
                    configuration_context(db.as_dyn_database(), **input)
                        .is_some_and(|(kind, _)| kind == RootKind::Base)
                })
                .map(|input| db.load_configuration(*input));
            Arc::new(base.merged_with_extension(
                &overlay,
                scope,
                main.as_ref().map(|main| main.common_attribute_set()),
            ))
        }
    }
}
