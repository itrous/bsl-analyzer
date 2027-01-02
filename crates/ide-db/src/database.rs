mod db_traits;
mod enumerate;
mod module_files;
mod resolve_across_roots;
mod resolve_for_file;
mod root_traits;
mod warming;
mod workspace_configs;
pub use warming::WarmStats;

use std::collections::HashSet;
use std::hash::BuildHasherDefault;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use stdx::case::CaseExt;

use dashmap::DashMap;
use rustc_hash::{FxHashMap, FxHasher};

use base_db::{
    FileIdInput, Files, RootQueryDb, SourceDatabase, SourceRoot, SourceRootId, BSL_SOURCE_ROOT,
};
use hir::{
    ConditionalTree, DefDatabase, ItemTree, ModuleBodies, ModuleData, ModuleId, RegionTree,
    SymbolTree,
};
use salsa::Revision;
use vfs::FileId;

use crate::features::FeaturesInput;
use crate::metadata::{GlobalConfigRevisionInput, MetadataDb};
use crate::queries::{
    line_index_query, method_cfg_query, module_metadata_query, reaching_definitions_query,
};
use crate::type_kernel::TypeKernelInner;
use crate::{metadata, queries, vfs_helpers, RootDatabase, SdblHirEntries};
use hir::{all_sdbl_in_file_query, sdbl_hir_for_file_query};
use intern::NormName;
use vfs_helpers::find_configuration_root_in_pass;

/// Query families whose salsa key is exactly one `MethodIdInput` — the memos
/// that live per method. The hot-key decoder reads the key through this
/// list, and the incrementality stands count executions per family from it,
/// so a per-method query missing here is invisible to both. Check the
/// signature before adding a name.
pub const METHOD_KEYED_QUERY_FAMILIES: &[&str] = &[
    "infer_method_query",
    "interface_method_query",
    "method_syntax_query",
    "method_line_index_query",
    "method_slab_query",
    "method_lower_query",
    "method_body_query",
    "method_sdbl_hir_query",
    "method_return_type_query",
    "method_result_open_query",
    "proc_signature_query",
    "doc_see_signature_query",
    "structure_param_keys_query",
    "returned_structure_query",
    "method_cfg_query",
    "method_body_events_query",
    "reaching_definitions_query",
    "method_path_terminates_query",
    "method_security_state_query",
    "method_hir_metrics_query",
    "method_cyclomatic_query",
    "method_effect_summary_query",
    "method_arg_diagnostics_query",
    "method_variable_writes_query",
];

/// The config roots visible to one file: the base configuration plus the
/// file's dependency-ordered extension chain. `chain` holds `(name, path)`
/// pairs — transitive dependencies in stable topological order, the file's
/// own extension last. Forward iteration is overlay-composition order;
/// reverse iteration is replacement/name-lookup precedence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleRoots {
    pub main: Option<PathBuf>,
    pub chain: Vec<(String, PathBuf)>,
}

/// One effective top-level member of a metadata object together with the root
/// whose overlay supplied the winning value. `None` denotes the base
/// configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveMetadataMember {
    pub member: EffectiveMetadataMemberValue,
    pub source_extension: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EffectiveMetadataMemberValue {
    Attribute(bsl_metadata::Attribute),
    TabularSection(bsl_metadata::TabularSection),
}

impl EffectiveMetadataMemberValue {
    fn declared_by(object: &bsl_metadata::MetadataObject) -> impl Iterator<Item = Self> + '_ {
        let attributes = object.attributes.iter().cloned().map(Self::Attribute);
        attributes.chain(object.tabular_sections.iter().cloned().map(Self::TabularSection))
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Attribute(attribute) => &attribute.name,
            Self::TabularSection(section) => section.name(),
        }
    }
}

#[salsa::db]
pub struct RootDatabaseImpl {
    storage: salsa::Storage<Self>,

    /// Newest revision where a real panic ran in this Salsa storage. Cloned
    /// database handles share storage and therefore share this stamp as well.
    panic_revision: Arc<Mutex<Option<Revision>>>,

    /// Seeded editor storages may load whole configurations only from their
    /// accepted metadata listing and file inputs. Batch/standalone databases keep
    /// the legacy filesystem loader unless explicitly opted into this mode.
    prepared_metadata_inputs: bool,

    files: Files,
    disk_file_opener: Option<Arc<dyn base_db::DiskFileOpener>>,
    frozen_file_content: Arc<OnceLock<Arc<base_db::FrozenFileContentSnapshot>>>,
    pub(crate) frozen_metadata_dir_index: Option<Arc<OnceLock<Arc<metadata::SnapshotDirIndex>>>>,

    /// Per-config-root revision inputs, keyed by the canonical root path. Shared
    /// across cloned database handles (snapshots) so every handle reads and bumps
    /// the same Salsa input for a root. A config-dependent query reads the input
    /// for its file's root (recording a Salsa dependency); bumping that root's
    /// revision invalidates only those queries, not every configuration.
    config_revisions:
        Arc<DashMap<String, metadata::ConfigRevisionInput, BuildHasherDefault<FxHasher>>>,

    /// Per-config-root metadata *structure* inputs, keyed by the canonical root
    /// path. Shared across cloned handles like [`config_revisions`]. Each holds the
    /// list of MDOs discovered in that root; a structure change re-sets it, driving
    /// `config_index`/`resolve_metadata_object` re-derivation for that root only.
    metadata_listings:
        Arc<DashMap<String, metadata::MetadataListingInput, BuildHasherDefault<FxHasher>>>,
    /// Whether any metadata structure listing was installed on this storage or a
    /// clone sharing it. Mirrors `!metadata_listings.is_empty()` without walking
    /// every DashMap shard on point metadata lookups.
    metadata_listings_present: Arc<AtomicBool>,

    type_kernel: Arc<TypeKernelInner>,

    /// Optional process-side cache of loaded configurations, keyed by the interned
    /// config-root path string (stable and consistent across this build's batch
    /// databases — not necessarily filesystem-canonical, which does not matter since
    /// every batch interns the same root the same way). Set only by the batched
    /// graph build, which opens a fresh
    /// database per batch: without it each batch would reload the whole
    /// configuration via [`metadata::load_configuration`] (re-running
    /// `bsl_metadata::load_from_directory` over every metadata file). A single
    /// `Arc` is shared across all of one build's batch databases (and their per-job
    /// clones), so the load happens once. `None` for the long-lived LSP database,
    /// which already memoises `load_configuration` per revision — there the field is
    /// absent and loading is unchanged.
    warm_probe: Option<Arc<warming::Probe>>,
    graph_config_cache: Option<Arc<GraphConfigCache>>,

    /// Opt-in salsa event counters (`BSL_SALSA_EVENTS=1`). `Some` installs an
    /// `event_callback` on the storage; the same `Arc` is shared across cloned
    /// handles so the counters are process-global for this database tree. `None`
    /// (the default) leaves the hot path at salsa's single `is_some` branch per
    /// event. See [`crate::salsa_events`].
    salsa_events: Option<Arc<crate::salsa_events::SalsaEventStats>>,

    /// A path lookup observed a missing file→root or source-root registration.
    /// Shared across clones: the query that saw the miss may run on a snapshot,
    /// and the later insert runs on the owning handle. Inserts bump
    /// [`FileRootLookupEpoch`] only after this is set, so a cold load that
    /// registers every file before any query does not rewrite the epoch per file.
    file_root_lookup_miss: Arc<AtomicBool>,

    /// Cached result of [`Self::find_configuration_root`] per directory. Shared across
    /// database clones (and batch snapshots) and cleared whenever workspace configs,
    /// config revisions, or source roots change.
    dir_config_root_cache: Arc<DirConfigRootCache>,

    /// Cached result of `configuration_descriptor_in(main, &scoped).is_some()` for
    /// [`Self::file_in_main_configuration`], keyed by `(main_root, exclusions_empty)`.
    main_config_described: Arc<DashMap<PathBuf, bool, BuildHasherDefault<FxHasher>>>,
}

/// Shared directory-to-configuration-root cache for [`RootDatabaseImpl::find_configuration_root`].
pub type DirConfigRootCache = DashMap<PathBuf, Option<PathBuf>, BuildHasherDefault<FxHasher>>;

/// Invalidation token for a path lookup that observed no registration.
///
/// The miss is a DashMap absence. Salsa cannot see that absence, and the
/// registration that appears later is a new input rather than a write to one the
/// memo read. Queries that took the fallback depend on this epoch; an insert
/// after a miss bumps it.
#[salsa::input(singleton, debug, heap_size = stdx::heap::zero)]
struct FileRootLookupEpoch {
    #[returns(copy)]
    epoch: u64,
}

/// Build-scoped cache of loaded configurations by interned config-root path string.
/// A fresh instance per build keeps it a content snapshot — a later build (new
/// instance) never sees a stale entry — so no version key is needed.
pub type GraphConfigCache = dashmap::DashMap<PathBuf, Arc<bsl_metadata::Configuration>>;

/// Input-only view for disposable semantic databases. Source texts are read lazily;
/// no parse tree or inferred body is shared with the caller or another batch.
pub struct ReferenceSnapshot<'a> {
    source: &'a RootDatabaseImpl,
    roots: Vec<(base_db::SourceRootId, base_db::SourceRoot)>,
    content: Arc<base_db::FrozenFileContentSnapshot>,
    cache: Arc<GraphConfigCache>,
    dir_config_root_cache: Arc<DirConfigRootCache>,
    metadata_dir_index: Arc<OnceLock<Arc<metadata::SnapshotDirIndex>>>,
}

impl ReferenceSnapshot<'_> {
    /// Open an independent Salsa storage with the entire snapshot's file identities.
    pub fn open_batch(&self) -> RootDatabaseImpl {
        use salsa::Database as _;
        let source = self.source;
        source.unwind_if_revision_cancelled();
        let configs = source.workspace_configs_snapshot();
        let listings = source
            .metadata_listings
            .iter()
            .filter_map(|entry| {
                source
                    .metadata_listing_snapshot(entry.key())
                    .map(|listing| (entry.key().clone(), listing))
            })
            .collect::<Vec<_>>();
        let settings = (
            source.type_narrowing_enabled(),
            source.map_key_types_enabled(),
            source.env_options(),
            source.target_platform_version(),
            source.min_platform_version(),
            source.compatibility_mode(),
            source.vendor_support(),
            source.workspace_load_complete(),
        );
        let ordinary_form_fingerprints =
            crate::metadata::inspection::OrdinaryFormFingerprintsInput::try_get(source)
                .map(|input| input.values(source));
        let metadata_symlink_aliases =
            crate::metadata::inspection::MetadataSymlinkAliasesInput::try_get(source)
                .map(|input| input.values(source));
        let mut db =
            RootDatabaseImpl::new_inner_with_parent(false, Some(source.cancellation_token()));
        db.disk_file_opener.clone_from(&source.disk_file_opener);
        db.set_frozen_file_content(Arc::clone(&self.content));
        db.frozen_metadata_dir_index = Some(Arc::clone(&self.metadata_dir_index));
        db.set_graph_config_cache(Arc::clone(&self.cache));
        for (root_id, root) in &self.roots {
            db.set_source_root(*root_id, root.clone());
        }
        let files = db.files.clone();
        files.set_frozen_root_mappings(&mut db, &self.roots);
        db.set_workspace_configs_snapshot((*configs).clone());
        db.set_dir_config_root_cache(Arc::clone(&self.dir_config_root_cache));
        if let Some(fingerprints) = ordinary_form_fingerprints {
            db.set_ordinary_form_fingerprints(fingerprints);
        }
        if let Some(aliases) = metadata_symlink_aliases {
            db.set_metadata_symlink_aliases(aliases);
        }
        for (root, listing) in listings {
            db.set_metadata_listing_snapshot(&root, listing);
        }
        db.prepared_metadata_inputs = source.prepared_metadata_inputs;
        db.set_type_narrowing_enabled(settings.0);
        db.set_map_key_types_enabled(settings.1);
        db.set_env_options(settings.2);
        db.set_target_platform_version(settings.3);
        db.set_min_platform_version(settings.4);
        db.set_compatibility_mode(settings.5);
        db.set_vendor_support(settings.6);
        db.set_workspace_load_complete(settings.7);
        db
    }
}

/// Whether to install the salsa event-counter callback, gated by `BSL_SALSA_EVENTS=1`.
/// Off leaves the runtime hot path at salsa's single `is_some` branch per event.
fn salsa_events_enabled_by_env() -> bool {
    matches!(std::env::var("BSL_SALSA_EVENTS").as_deref(), Ok("1"))
}

/// Fold the same-named common modules of the visible roots, base first and the
/// file's own root last: an adopted copy overlays the fold so far, any other
/// same-named module is independent and replaces it.
fn overlay_common_modules(
    modules: impl Iterator<Item = Option<Arc<bsl_metadata::CommonModule>>>,
) -> Option<Arc<bsl_metadata::CommonModule>> {
    compose_common_modules(modules.flatten().map(|m| vec![m])).map(|composed| composed.module)
}

/// [`overlay_common_modules`] for a consumer that also reports whether the result is
/// proven to be the effective module. Candidates from the same root never adopt one
/// another, while a later root can still adopt a distinct identity from an earlier
/// colliding root.
fn compose_common_modules(
    roots: impl IntoIterator<Item = Vec<Arc<bsl_metadata::CommonModule>>>,
) -> Option<bsl_metadata::ComposedCommonModule> {
    use bsl_metadata::traits::MdObject;
    use bsl_metadata::ObjectBelonging;

    // Distinct identity chains: `(effective_module, unresolved_adoption, owner_root_idx)`.
    let mut chains: Vec<(Arc<bsl_metadata::CommonModule>, bool, usize)> = Vec::new();
    let mut active: Option<usize> = None;
    let mut resolution_incomplete = false;

    for (root_idx, root_modules) in roots.into_iter().enumerate() {
        let colliding_root = root_modules.len() > 1;
        if colliding_root {
            resolution_incomplete = true;
        }
        for overlay in root_modules {
            let matched = active
                .filter(|&i| chains[i].2 < root_idx && overlay.adopts(&chains[i].0))
                .or_else(|| {
                    chains
                        .iter()
                        .rposition(|(m, _, owner_root)| *owner_root < root_idx && overlay.adopts(m))
                });
            if let Some(idx) = matched {
                if active != Some(idx) {
                    resolution_incomplete = true;
                }
                if colliding_root {
                    // Keep prior-root chains intact so another colliding candidate in this
                    // same root can still inherit from the same earlier base.
                    let mut merged = Arc::unwrap_or_clone(Arc::clone(&chains[idx].0));
                    merged.apply_extension_overlay(&overlay);
                    let unresolved = chains[idx].1;
                    active = Some(chains.len());
                    chains.push((Arc::new(merged), unresolved, root_idx));
                } else {
                    Arc::make_mut(&mut chains[idx].0).apply_extension_overlay(&overlay);
                    chains[idx].2 = root_idx;
                    active = Some(idx);
                }
            } else {
                let unresolved = overlay.object_belonging() == ObjectBelonging::Adopted;
                if !chains.is_empty() || overlay.object_belonging() != ObjectBelonging::Own {
                    resolution_incomplete = true;
                }
                active = Some(chains.len());
                chains.push((overlay, unresolved, root_idx));
            }
        }
    }

    let idx = active?;
    let (module, unresolved_adoption, _) = chains.swap_remove(idx);
    Some(bsl_metadata::ComposedCommonModule { module, resolution_incomplete, unresolved_adoption })
}

impl Default for RootDatabaseImpl {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for RootDatabaseImpl {
    fn clone(&self) -> Self {
        Self {
            storage: self.storage.clone(),
            panic_revision: Arc::clone(&self.panic_revision),
            prepared_metadata_inputs: self.prepared_metadata_inputs,
            files: self.files.clone(),
            disk_file_opener: self.disk_file_opener.clone(),
            frozen_file_content: Arc::clone(&self.frozen_file_content),
            frozen_metadata_dir_index: self.frozen_metadata_dir_index.clone(),
            config_revisions: Arc::clone(&self.config_revisions),
            metadata_listings: Arc::clone(&self.metadata_listings),
            metadata_listings_present: Arc::clone(&self.metadata_listings_present),
            type_kernel: Arc::clone(&self.type_kernel),
            // Share the same cache across clones so a per-job db clone sees configs
            // loaded by its siblings.
            warm_probe: self.warm_probe.clone(),
            graph_config_cache: self.graph_config_cache.clone(),
            // Salsa shares one `event_callback` across all storage clones, so every
            // handle must point at the same stats to keep counts consistent.
            salsa_events: self.salsa_events.clone(),
            file_root_lookup_miss: Arc::clone(&self.file_root_lookup_miss),
            dir_config_root_cache: Arc::clone(&self.dir_config_root_cache),
            main_config_described: Arc::clone(&self.main_config_described),
        }
    }
}

impl RootDatabaseImpl {
    /// Capture the current file inputs without building a project-wide syntax index.
    pub fn reference_snapshot(&self) -> ReferenceSnapshot<'_> {
        use salsa::Database as _;
        let roots = [base_db::BSL_SOURCE_ROOT, base_db::METADATA_SOURCE_ROOT]
            .into_iter()
            .filter_map(|id| {
                self.try_source_root_input(id).map(|input| (id, input.root(self).clone()))
            })
            .collect::<Vec<_>>();
        let content = {
            let frozen = self.frozen_file_content_snapshot();
            let mut revisions = FxHashMap::default();
            let mut texts = FxHashMap::default();
            let mut unreadable = Vec::new();
            let mut protected = Vec::new();
            for (_, root) in &roots {
                for file_id in root.iter() {
                    self.unwind_if_revision_cancelled();
                    if let Some(input) = self.try_file_revision_input(file_id) {
                        revisions.insert(file_id, input.revision(self));
                    } else if let Some(revision) =
                        frozen.and_then(|snapshot| snapshot.revision(file_id))
                    {
                        revisions.insert(file_id, revision);
                    }
                    if let Some(input) = self.try_file_text_input(file_id) {
                        texts.insert(file_id, Arc::from(input.text(self).as_str()));
                    } else if let Some(text) =
                        frozen.and_then(|snapshot| snapshot.overlay_text(file_id))
                    {
                        texts.insert(file_id, text);
                    }
                    if self.file_is_unread(file_id) {
                        unreadable.push(file_id);
                    }
                    if self.file_is_protected(file_id) {
                        protected.push(file_id);
                    }
                }
            }
            let aliases =
                frozen.map(base_db::FrozenFileContentSnapshot::disk_aliases).unwrap_or_default();
            base_db::FrozenFileContentSnapshot::new(Arc::new(revisions), Arc::new(texts))
                .with_unreadable_files(unreadable)
                .with_protected_files(protected)
                .with_disk_aliases(aliases)
        };
        ReferenceSnapshot {
            source: self,
            roots,
            content: Arc::new(content),
            cache: Arc::default(),
            dir_config_root_cache: Arc::clone(&self.dir_config_root_cache),
            metadata_dir_index: Arc::new(OnceLock::new()),
        }
    }

    pub fn new() -> Self {
        Self::new_inner(salsa_events_enabled_by_env())
    }

    /// A database with the salsa event counters installed regardless of
    /// `BSL_SALSA_EVENTS` (process-global and racy under the test harness).
    /// For stands and tests that assert *what* a change recomputes; the env
    /// gate stays the production switch.
    pub fn new_with_salsa_events() -> Self {
        Self::new_inner(true)
    }

    /// Restrict whole-configuration loading to metadata inputs prepared by the
    /// shared workspace owner. Call only after seeding a complete editor view.
    pub fn use_prepared_metadata_inputs(&mut self) {
        self.prepared_metadata_inputs = true;
    }

    /// Install the source reader before publishing or querying this fresh storage.
    pub fn set_disk_file_opener(&mut self, opener: Arc<dyn base_db::DiskFileOpener>) {
        self.disk_file_opener = Some(opener);
    }

    /// Record the walked spelling of one canonical disk path on the frozen source view.
    pub fn record_disk_alias(&self, canonical: &Path, walked: &Path) {
        if let Some(snapshot) = self.frozen_file_content.get() {
            snapshot.record_disk_alias(canonical.to_path_buf(), walked.to_path_buf());
        }
    }

    /// A copy of the walked-spelling table held by the frozen source view.
    pub fn disk_aliases(&self) -> Vec<(PathBuf, PathBuf)> {
        self.frozen_file_content.get().map(|snapshot| snapshot.disk_aliases()).unwrap_or_default()
    }

    /// Replace the walked-spelling table of the frozen source view.
    pub fn replace_disk_aliases(&self, aliases: impl IntoIterator<Item = (PathBuf, PathBuf)>) {
        if let Some(snapshot) = self.frozen_file_content.get() {
            snapshot.replace_disk_aliases(aliases);
        }
    }

    /// The walked spelling recorded for a canonical disk path, if any.
    pub fn disk_alias(&self, canonical: &Path) -> Option<PathBuf> {
        self.frozen_file_content.get().and_then(|snapshot| snapshot.disk_alias(canonical))
    }

    /// Derive a walked spelling for a newly added canonical path from known aliases.
    pub fn derived_disk_alias(&self, canonical: &Path) -> Option<PathBuf> {
        self.frozen_file_content.get().and_then(|snapshot| snapshot.derived_disk_alias(canonical))
    }
    /// Attach immutable file revisions and overlays for lazy batch reads.
    pub fn set_frozen_file_content(&mut self, snapshot: Arc<base_db::FrozenFileContentSnapshot>) {
        assert!(
            self.frozen_file_content.set(snapshot).is_ok(),
            "frozen file content can only be set once per database",
        );
    }

    /// Use one root input for files in the frozen source root that are read lazily.
    pub fn set_file_source_root_fallback(&mut self, source_root_id: base_db::SourceRootId) {
        let files = self.files.clone();
        files.set_file_source_root_fallback(self, source_root_id);
    }

    fn new_inner(events_enabled: bool) -> Self {
        Self::new_inner_with_parent(events_enabled, None)
    }

    fn new_inner_with_parent(
        events_enabled: bool,
        parent: Option<salsa::CancellationToken>,
    ) -> Self {
        // Install the event callback (if any) before any input is created so it
        // observes the whole database lifetime, including the singleton inputs below.
        let salsa_events =
            events_enabled.then(|| Arc::new(crate::salsa_events::SalsaEventStats::default()));
        let storage = match (salsa_events.clone(), parent) {
            (stats, parent) if stats.is_some() || parent.is_some() => salsa::Storage::builder()
                .event_callback(Box::new(move |event| {
                    if parent.as_ref().is_some_and(|token| token.is_cancelled()) {
                        std::panic::resume_unwind(Box::new(salsa::Cancelled::Local));
                    }
                    if let Some(stats) = &stats {
                        stats.record(&event);
                    }
                }))
                .build(),
            _ => salsa::Storage::default(),
        };
        let db = Self {
            storage,
            panic_revision: Arc::new(Mutex::new(None)),
            prepared_metadata_inputs: false,
            files: Files::new(),
            disk_file_opener: None,
            frozen_file_content: Arc::new(OnceLock::new()),
            frozen_metadata_dir_index: None,
            config_revisions: Arc::new(DashMap::default()),
            metadata_listings: Arc::new(DashMap::default()),
            metadata_listings_present: Arc::new(AtomicBool::new(false)),
            type_kernel: Arc::new(TypeKernelInner::new()),
            warm_probe: None,
            graph_config_cache: None,
            salsa_events,
            file_root_lookup_miss: Arc::new(AtomicBool::new(false)),
            dir_config_root_cache: Arc::new(DashMap::default()),
            main_config_described: Arc::new(DashMap::default()),
        };
        // The singleton inputs are created once here and retrieved via `::get()`
        // afterwards; a second `new()` against the same storage would panic inside
        // salsa, but every construction path goes through this function.
        //
        // The workspace/metadata inputs are MEDIUM durability: they change only on
        // config drift or reload — rare batches against the keystroke stream. A
        // `.bsl` edit is a LOW write, so every memo whose cone is MEDIUM-floored
        // (the metadata chain) shallow-verifies in O(1) instead of re-walking its
        // dependency edges on each keystroke.
        use salsa::Durability;
        let _ = metadata::WorkspaceConfigsInput::builder(Arc::new(
            metadata::WorkspaceConfigsSnapshot::default(),
        ))
        .durability(Durability::MEDIUM)
        .new(&db);
        let _ = metadata::WorkspaceLoadStateInput::builder(true)
            .durability(Durability::MEDIUM)
            .new(&db);
        let _ = GlobalConfigRevisionInput::builder(0).durability(Durability::MEDIUM).new(&db);
        let _ = FileRootLookupEpoch::builder(0).durability(Durability::LOW).new(&db);
        let defaults = bsl_config::FeaturesConfig::default();
        let _ = FeaturesInput::builder(
            defaults.type_narrowing,
            defaults.map_key_types,
            hir::execution_env::EnvOptions::default(),
            None,
            None,
            None,
            None,
        )
        .durability(Durability::MEDIUM)
        .new(&db);
        db
    }

    /// Record a real panic observed while this database's Salsa storage was
    /// attached. This is shared by clones of the same storage, not other views.
    pub fn record_query_panic(&self, revision: Revision) {
        let mut seen = self.panic_revision.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if seen.is_none_or(|previous| previous < revision) {
            *seen = Some(revision);
        }
    }

    /// Record a panic on whichever [`RootDatabaseImpl`] storage is attached to
    /// the current thread, if any. Keeps the Salsa plumbing downcast inside
    /// `ide-db` where the concrete database lives.
    pub fn record_attached_query_panic() {
        salsa::plumbing::with_attached_database(|attached| {
            if let Some(db) = (attached as &dyn std::any::Any).downcast_ref::<Self>() {
                db.record_query_panic(salsa::plumbing::current_revision(attached));
            }
        });
    }

    /// Whether a real panic in this storage can be replayed in `revision`.
    pub fn query_panicked_in(&self, revision: Revision) -> bool {
        self.panic_revision
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some_and(|seen| seen >= revision)
    }

    /// Clear this storage's panic stamp for an isolated test.
    #[doc(hidden)]
    pub fn reset_query_panic_for_test(&self) {
        *self.panic_revision.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    pub(crate) fn type_kernel_inner(&self) -> &Arc<TypeKernelInner> {
        &self.type_kernel
    }

    /// Run salsa's LRU trim now, dropping memoized values beyond each query's
    /// configured `lru` cap and releasing their heap. salsa only trims
    /// automatically at a revision boundary, so a single-revision batch (seed
    /// inputs once, never mutate) must call this explicitly — e.g. between
    /// chunks of files — to bound resident memory. Requires exclusive `&mut`
    /// access and blocks on any live snapshot, so never call it mid-`par_iter`.
    pub fn enforce_lru(&mut self) {
        salsa::Database::trigger_lru_eviction(self);
    }

    /// Run one deep LRU trim: evict with the heaviest per-file caps (parse trees,
    /// lowered bodies, inference) shrunk to a small sweep profile, then restore the interactive
    /// caps — restoring evicts nothing, the wide window simply repopulates on
    /// demand. For a whole-workspace sweep's final cleanup, where the swept files'
    /// memos are working set nothing will read again: a plain [`Self::enforce_lru`]
    /// would leave a full interactive window of them resident. The shrink/restore
    /// pair lives inside this method so no caller can strand the shrunk caps on the
    /// long-lived database. Same exclusivity contract as [`Self::enforce_lru`].
    pub fn enforce_lru_deep(&mut self) {
        self.set_sweep_lru(true);
        self.enforce_lru();
        self.set_sweep_lru(false);
        intern::trim_raw_cache();
    }

    /// Switch the heaviest per-file LRU caps between the interactive profile and the
    /// small sweep profile. The caps take effect at the next eviction; switching
    /// evicts nothing by itself. Like any salsa write this cancels in-flight
    /// snapshots — private on purpose, so the only user is the shrink/evict/restore
    /// sequence of [`Self::enforce_lru_deep`].
    fn set_sweep_lru(&mut self, sweep: bool) {
        base_db::set_parse_lru_sweep_mode(self, sweep);
        hir::set_lowering_lru_sweep_mode(self, sweep);
        hir::set_infer_method_lru_sweep_mode(self, sweep);
        queries::set_dataflow_lru_sweep_mode(self, sweep);
    }

    /// Per-ingredient memory snapshot for diagnostics tooling, via salsa's
    /// `memory_usage` introspection (the `salsa_unstable` feature). Each tuple is
    /// `(ingredient name, live entry count, salsa metadata bytes, field stack bytes,
    /// optional heap bytes)`. `heap` is `None` unless the ingredient implements a
    /// `heap_size` hook, so the strongest signal here is `count` (whether LRU is
    /// actually evicting) rather than absolute bytes. Requires exclusive `&mut`
    /// access and cancels/waits for any live snapshot, same as [`Self::enforce_lru`].
    pub fn memory_report(&mut self) -> Vec<(&'static str, usize, usize, usize, Option<usize>)> {
        let db: &mut dyn salsa::Database = self;
        let info = db.memory_usage();
        info.structs
            .iter()
            .chain(info.queries.values())
            .map(|ing| {
                (
                    ing.debug_name(),
                    ing.count(),
                    ing.size_of_metadata(),
                    ing.size_of_fields(),
                    ing.heap_size_of_fields(),
                )
            })
            .collect()
    }

    /// Per-ingredient salsa event counters (executes / validates / discards /
    /// interns), sorted by descending execute count. `None` unless the database was
    /// built with events enabled (`BSL_SALSA_EVENTS=1`). Names are resolved here via
    /// [`salsa::Database::ingredient_debug_name`] — the callback that accumulates the
    /// counts cannot touch the database.
    pub fn salsa_event_report(&self) -> Option<Vec<crate::salsa_events::SalsaEventRow>> {
        use salsa::Database;
        let stats = self.salsa_events.as_ref()?;
        Some(stats.rows(|idx| self.ingredient_debug_name(idx).into_owned()))
    }

    /// Global (keyless) salsa event counters — cancellation checks/flags and
    /// accumulator discards. `None` unless events are enabled; see
    /// [`Self::salsa_event_report`].
    pub fn salsa_event_global(&self) -> Option<crate::salsa_events::GlobalCounts> {
        self.salsa_events.as_ref().map(|s| s.global_counts())
    }

    /// `(execute, validate)` of one query family in the current observation
    /// window, matched on the family's unqualified name (`infer_method_query`).
    /// A family that recorded no event in the window reads as `(0, 0)` — the
    /// value a churn assertion wants. `None` unless events are enabled.
    pub fn salsa_family_churn(&self, family: &str) -> Option<(u64, u64)> {
        let rows = self.salsa_event_report()?;
        Some(
            rows.iter()
                .find(|r| r.name.rsplit("::").next().unwrap_or(&r.name) == family)
                .map_or((0, 0), |r| (r.execute, r.validate)),
        )
    }

    /// The `k` hottest salsa *keys* (concrete file/method query instances) by
    /// re-execution count, resolved to readable names. This answers "which files
    /// or methods drove the churn", the per-key complement to
    /// [`Self::salsa_event_report`]'s per-query-type view. `None` unless events are
    /// enabled (`BSL_SALSA_EVENTS=1`).
    ///
    /// Resolution decodes the key's interned input (`FileIdInput` / `MethodIdInput`)
    /// back to a path, which is only sound *in the revision that produced the keys*:
    /// a later revision may have reused the interned slot (salsa ids carry a
    /// generation), so a stale decode could misname or fault. Callers must therefore
    /// invoke this at the end of a single-revision batch (the CLI `analyze` / smoke
    /// runs), not from an incremental LSP session. The [`salsa::attach`] scope makes
    /// the fallback for unlisted query families render as `query(Id(..))` rather than
    /// raw numeric indices; each interned read is panic-guarded so a decode fault
    /// degrades one row to that fallback instead of aborting the report.
    pub fn salsa_key_event_report(
        &self,
        k: usize,
    ) -> Option<Vec<crate::salsa_events::KeyEventRow>> {
        let stats = self.salsa_events.as_ref()?;
        let counts = stats.top_keys(k);
        Some(salsa::attach(self, || {
            counts
                .into_iter()
                .map(|c| crate::salsa_events::KeyEventRow {
                    name: self.resolve_hot_key_name(c.key),
                    execute: c.execute,
                    discard_stale: c.discard_stale,
                })
                .collect()
        }))
    }

    /// Zero the salsa event counters, opening a fresh observation window.
    /// Returns `false` when events are disabled (no `BSL_SALSA_EVENTS=1`).
    /// See [`crate::salsa_events::SalsaEventStats::reset`] for the quiescence
    /// contract.
    pub fn salsa_events_reset(&self) -> bool {
        match self.salsa_events.as_ref() {
            Some(stats) => {
                stats.reset();
                true
            }
            None => false,
        }
    }

    /// The *complete* per-key churn of the current observation window — exact
    /// distinct-key count and every key resolved to a readable name — unlike
    /// the hottest-N sample of [`Self::salsa_key_event_report`].
    ///
    /// Same revision constraint as the top-K report, restated as a windowed
    /// protocol: open the window with [`Self::salsa_events_reset`], apply at
    /// most one revision-bumping change, run the queries under observation,
    /// and call this *before any further revision bump* — every recorded key
    /// then decodes in the revision that produced it. `None` unless events
    /// are enabled.
    pub fn salsa_key_event_window(&self) -> Option<crate::salsa_events::KeyEventWindow> {
        let stats = self.salsa_events.as_ref()?;
        let counts = stats.all_keys();
        let distinct_keys = counts.len();
        let rows = salsa::attach(self, || {
            counts
                .into_iter()
                .map(|c| crate::salsa_events::KeyEventRow {
                    name: self.resolve_hot_key_name(c.key),
                    execute: c.execute,
                    discard_stale: c.discard_stale,
                })
                .collect()
        });
        Some(crate::salsa_events::KeyEventWindow { distinct_keys, rows })
    }

    /// Name one hot salsa key: `query(<module path>[#<name>#<ordinal>])` for the curated
    /// per-file / per-method query families, else the attach-rendered
    /// `query(Id(..))` fallback. Must run inside a [`salsa::attach`] scope (for the
    /// fallback) and only within the key's originating revision (see
    /// [`Self::salsa_key_event_report`]).
    fn resolve_hot_key_name(&self, key: salsa::DatabaseKeyIndex) -> String {
        use salsa::Database;
        let query = self.ingredient_debug_name(key.ingredient_index());
        self.decode_hot_key(query.as_ref(), key.key_index()).unwrap_or_else(|| format!("{key:?}"))
    }

    /// Decode a hot key's interned id to a readable location for the curated query
    /// families. Returns `None` for unlisted queries so the caller falls back to the
    /// raw id — an unknown family is never guessed, which would risk decoding the id
    /// against the wrong interned table.
    fn decode_hot_key(&self, query: &str, id: salsa::Id) -> Option<String> {
        use salsa::plumbing::FromId;
        // A qualified debug name (`crate::module::parse_query`) still matches on its
        // final segment.
        let name = query.rsplit("::").next().unwrap_or(query);

        // Only queries whose salsa key is a *single* interned input can be decoded
        // this way: the key id then IS that input's id. Queries with a composite key
        // (e.g. `file_diagnostics_query(FileIdInput, DiagnosticsConfigId)`) intern the
        // whole tuple, so their id is not a `FileIdInput` and must not be listed —
        // it would decode against the wrong table. An unlisted query degrades to the
        // raw-id fallback rather than risking a wrong-table decode.
        const FILE_KEYED: &[&str] = &[
            "parse_query",
            "file_text_query",
            "item_tree_query",
            "symbol_tree_query",
            "infer_query",
            "infer_module_code_query",
            "module_bodies_query",
            "module_code_reaching_definitions_query",
            "module_code_body_events_query",
            "module_code_security_state_query",
            "module_code_arg_diagnostics_query",
        ];
        const METHOD_KEYED: &[&str] = METHOD_KEYED_QUERY_FAMILIES;

        if FILE_KEYED.contains(&name) {
            let file_id = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                FileIdInput::from_id(id).file_id(self)
            }))
            .ok()?;
            let path = vfs_helpers::get_file_path(self, file_id)?;
            Some(format!("{query}({})", path.display()))
        } else if METHOD_KEYED.contains(&name) {
            let method_id = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                hir::MethodIdInput::from_id(id).method_id(self)
            }))
            .ok()?;
            let path = vfs_helpers::get_file_path(self, method_id.module.file_id)?;
            Some(format!("{query}({}#{:?})", path.display(), method_id.local_id))
        } else {
            None
        }
    }

    /// Attach a build-scoped configuration cache shared across this build's batch
    /// databases. See [`GraphConfigCache`] and the `graph_config_cache` field.
    pub fn set_graph_config_cache(&mut self, cache: Arc<GraphConfigCache>) {
        self.graph_config_cache = Some(cache);
    }

    /// Share a directory-to-configuration-root cache across disposable batch
    /// databases of one build so ancestor marker walks run once per directory.
    pub fn set_dir_config_root_cache(&mut self, cache: Arc<DirConfigRootCache>) {
        self.dir_config_root_cache = cache;
    }

    fn clear_dir_root_caches(&self) {
        if !self.dir_config_root_cache.is_empty() {
            self.dir_config_root_cache.clear();
        }
        if !self.main_config_described.is_empty() {
            self.main_config_described.clear();
        }
    }
}

#[cfg(test)]
#[path = "database_impl_tests.rs"]
mod database_impl_tests;
