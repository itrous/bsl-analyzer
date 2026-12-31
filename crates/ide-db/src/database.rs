mod enumerate;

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

    /// Warm body inference for every method of a large module in parallel, before
    /// the sequential `infer_query` fold reads them from cache. Each method infers
    /// its own body and pulls callee return types via `method_return_type`, which
    /// projects `infer_method` — so a method's inference can recurse into another
    /// `infer_method`. Both queries carry salsa Fixpoint recovery, so recursive and
    /// mutually recursive call SCCs converge rather than panic, and the warming
    /// stays cycle safe under cross-thread demand. The payoff is when this module is
    /// the straggler tail of its batch chunk: the inner `par_iter` reclaims the
    /// cores left idle by the finished files. Returns the number of methods warmed,
    /// or 0 if the module has fewer than `min_methods` (priming a small module is
    /// pure overhead).
    pub fn prime_module_inference(&self, file_id: FileId, min_methods: usize) -> usize {
        use hir::HirDatabase;
        use rayon::prelude::*;

        let module_id = ModuleId { file_id };
        let method_ids: Vec<hir::MethodId> = self
            .module_bodies_ref(module_id)
            .iter_bodies()
            .map(|(local_id, _)| hir::MethodId { module: module_id, local_id })
            .collect();
        if method_ids.len() < min_methods {
            return 0;
        }
        let n = method_ids.len();
        method_ids.par_iter().for_each_with(self.clone(), |db, &method_id| {
            let method_input = hir::MethodIdInput::new(&*db, method_id);
            let _ = db.infer_method_ref(method_input);
        });
        n
    }

    /// Compute the source root's foreign handler bindings with the per-file work spread
    /// over the rayon pool. The query itself scans every file of the root one after
    /// another; asked first from inside a batch, it holds the asking worker - and every
    /// form module that asks next - for the whole scan.
    pub fn prime_foreign_handler_bindings(&self, source_root_id: base_db::SourceRootId) {
        self.prime_foreign_handler_bindings_while(source_root_id, || true);
    }

    /// [`Self::prime_foreign_handler_bindings`] for a caller that may be told to stop:
    /// `keep_going` is asked before each file and before the fold itself, and after a
    /// "no" the rest is left to whoever asks for the fold next. The per-file work runs
    /// on handles of its own, which a cancellation of this handle does not reach - the
    /// question is what stops them.
    pub fn prime_foreign_handler_bindings_while(
        &self,
        source_root_id: base_db::SourceRootId,
        keep_going: impl Fn() -> bool + Sync,
    ) {
        use rayon::prelude::*;

        let source_root_input = self.source_root_input(source_root_id);
        hir::foreign_handler_binding_scan_files(self, source_root_input).par_iter().for_each_with(
            self.clone(),
            |db, &file_id| {
                if keep_going() {
                    hir::prime_file_foreign_handler_bindings(&*db, file_id)
                }
            },
        );
        if keep_going() {
            let _ = hir::DefDatabase::workspace_foreign_handler_bindings(self, source_root_id);
        }
    }

    /// Warm the lexical reverse index behind `UnusedParameters`' foreign common-module
    /// callbacks: only the per-file shares and their fold, never semantic inference.
    pub fn prime_notify_module_names(&self, source_root_id: base_db::SourceRootId) {
        self.prime_notify_module_names_while(source_root_id, || true);
    }

    /// [`Self::prime_notify_module_names`] for a caller that may be told to stop; the
    /// remaining shares stay to whoever asks for the fold next.
    pub fn prime_notify_module_names_while(
        &self,
        source_root_id: base_db::SourceRootId,
        keep_going: impl Fn() -> bool + Sync,
    ) {
        use rayon::prelude::*;

        let source_root_input = self.source_root_input(source_root_id);
        hir::foreign_handler_binding_scan_files(self, source_root_input).par_iter().for_each_with(
            self.clone(),
            |db, &file_id| {
                if keep_going() && !db.file_is_unread(file_id) {
                    hir::prime_file_notify_module_names(&*db, file_id);
                }
            },
        );
        if keep_going() {
            let _ = hir::notify_module_name_index_query(self, source_root_input);
        }
    }

    fn workspace_configs(&self) -> metadata::WorkspaceConfigsInput {
        metadata::WorkspaceConfigsInput::try_get(self)
            .expect("WorkspaceConfigsInput is created in RootDatabaseImpl::new")
    }

    fn workspace_load_state(&self) -> metadata::WorkspaceLoadStateInput {
        metadata::WorkspaceLoadStateInput::try_get(self)
            .expect("WorkspaceLoadStateInput is created in RootDatabaseImpl::new")
    }

    /// Whether the host's initial workspace load has completed; see
    /// [`metadata::WorkspaceLoadStateInput`]. Reading it inside a tracked query
    /// records a dependency, so the finalize flip recomputes whatever resolved
    /// against the boot-window stub.
    pub fn workspace_load_complete(&self) -> bool {
        self.workspace_load_state().complete(self)
    }

    pub fn set_workspace_load_complete(&mut self, complete: bool) {
        use salsa::Setter;
        let input = self.workspace_load_state();
        input.set_complete(self).to(complete);
    }

    fn global_config_revision_input(&self) -> GlobalConfigRevisionInput {
        GlobalConfigRevisionInput::try_get(self)
            .expect("GlobalConfigRevisionInput is created in RootDatabaseImpl::new")
    }

    /// The current revision for a registered config root, as recorded in its
    /// Salsa [`ConfigRevisionInput`](metadata::ConfigRevisionInput). Reading the
    /// input field here records a dependency on that specific root for the
    /// enclosing tracked query, so a later [`bump_config_revision`] invalidates
    /// only the queries that touched this root. Unregistered roots fall back to
    /// the global revision input, so they still record a dependency (coarse).
    pub fn config_revision(&self, root: &str) -> u32 {
        let key = metadata::canonicalize_configuration_path(root);
        match self.config_revisions.get(&key).map(|e| *e.value()) {
            Some(input) => input.revision(self),
            None => self.global_config_revision_input().revision(self),
        }
    }

    /// The longest registered config root that is a prefix of `path` (the same
    /// matching rule used by both reads and bumps, so their revision keys always
    /// agree). Reading the workspace config paths records a dependency, so a
    /// workspace reload invalidates every config-dependent query.
    pub fn longest_config_root_for_path(&self, path: &Path) -> Option<PathBuf> {
        let snapshot = self.workspace_configs_snapshot();
        let mut best: Option<(usize, PathBuf)> = None;
        snapshot.for_each_prepared_root(|_, _, configured, canonical| {
            if let Some(len) = vfs_helpers::match_root_prefix_len(path, configured, canonical) {
                if best.as_ref().is_none_or(|(best_len, _)| len >= *best_len) {
                    best = Some((len, configured.to_path_buf()));
                }
            }
        });
        best.map(|(_, root)| root)
    }

    /// The revision token to fold into a config's interned key for any reader
    /// concerned with `path` (a source file or a config root). Derives the root
    /// by [`longest_config_root_for_path`] so file readers and per-root config
    /// readers share one key; unmatched paths use the global fallback revision.
    pub fn config_root_revision_for_path(&self, path: &Path) -> u32 {
        match self.longest_config_root_for_path(path) {
            Some(root) => self.config_revision(&root.to_string_lossy()),
            None => self.global_config_revision_input().revision(self),
        }
    }

    pub fn try_file_text(&self, file_id: vfs::FileId) -> Option<base_db::FileTextInput> {
        self.files.try_file_text(file_id)
    }

    /// Create the [`ConfigRevisionInput`](metadata::ConfigRevisionInput) for a
    /// root if it does not exist yet. Must be called outside any tracked query
    /// (Salsa forbids creating inputs during query execution). Idempotent: an
    /// existing root keeps its accumulated revision so previously recorded
    /// dependencies stay valid across workspace reloads.
    pub fn ensure_config_revision_input(&mut self, root: &str) {
        let key = metadata::canonicalize_configuration_path(root);
        if self.config_revisions.contains_key(&key) {
            return;
        }
        let input = metadata::ConfigRevisionInput::builder(0)
            .durability(salsa::Durability::MEDIUM)
            .new(self);
        self.config_revisions.insert(key, input);
    }

    /// Bump one config root's revision, invalidating only the queries that read
    /// that root's configuration. Creates the input first if needed.
    pub fn bump_config_revision(&mut self, root: &str) {
        use salsa::Setter;
        self.clear_dir_root_caches();
        self.ensure_config_revision_input(root);
        let key = metadata::canonicalize_configuration_path(root);
        let input = match self.config_revisions.get(&key).map(|e| *e.value()) {
            Some(input) => input,
            None => return,
        };
        let current = input.revision(self);
        input.set_revision(self).to(current.wrapping_add(1));
    }

    /// Bump the revision for the config root that owns `path`, matched the same
    /// way reads derive their revision key. A path under no registered root bumps
    /// the global fallback instead.
    pub fn bump_config_for_path(&mut self, path: &Path) {
        use salsa::Setter;
        match self.longest_config_root_for_path(path) {
            Some(root) => self.bump_config_revision(&root.to_string_lossy()),
            None => {
                let input = self.global_config_revision_input();
                let current = input.revision(self);
                input.set_revision(self).to(current.wrapping_add(1));
            }
        }
    }

    /// Bump the revision for every config root that owns one of `paths`, each
    /// root at most once (so an N-file batch under one root is a single revision
    /// write, not N). Paths under no registered root bump the global fallback once.
    pub fn bump_config_for_paths<'a, I>(&mut self, paths: I)
    where
        I: IntoIterator<Item = &'a Path>,
    {
        use salsa::Setter;
        let mut roots: Vec<String> = Vec::new();
        let mut bump_global = false;
        for path in paths {
            match self.longest_config_root_for_path(path) {
                Some(root) => {
                    let key = metadata::canonicalize_configuration_path(&root.to_string_lossy());
                    if !roots.contains(&key) {
                        roots.push(key);
                    }
                }
                None => bump_global = true,
            }
        }
        for key in &roots {
            self.bump_config_revision(key);
        }
        if bump_global {
            let input = self.global_config_revision_input();
            let current = input.revision(self);
            input.set_revision(self).to(current.wrapping_add(1));
        }
    }

    /// Bump every config revision (all registered roots plus the global
    /// fallback). Used when the change is not attributable to a single root
    /// (e.g. metadata watch registration completing after the bootstrap load).
    pub fn bump_all_config_revisions(&mut self) {
        use salsa::Setter;
        self.clear_dir_root_caches();
        let inputs: Vec<metadata::ConfigRevisionInput> =
            self.config_revisions.iter().map(|e| *e.value()).collect();
        for input in inputs {
            let current = input.revision(self);
            input.set_revision(self).to(current.wrapping_add(1));
        }
        let global = self.global_config_revision_input();
        let current = global.revision(self);
        global.set_revision(self).to(current.wrapping_add(1));
    }

    /// Set the workspace config roots without dependency topology (every
    /// extension independent — the pre-`dependsOn` semantics). At most ONE entry
    /// may carry the `None` label (the base configuration); every other entry is
    /// an extension with a `Some(name)` label. Two `None` entries would silently be
    /// treated as two bases.
    ///
    /// Zero is legal and means an extension-only project, which has no base at all.
    /// Consumers that split base from extensions must handle it: such a project is
    /// bootstrapped once its own roots are listed, and the readers that take a
    /// single side read the file's visibility chain instead of a base — see
    /// [`Self::substrate_listings`].
    pub fn set_all_config_paths(
        &mut self,
        paths: Vec<(Option<String>, std::path::PathBuf)>,
        extension_scope: Option<bsl_metadata::ExtensionScope>,
    ) {
        let mut snapshot = metadata::WorkspaceConfigsSnapshot::from_paths(paths);
        snapshot.extension_scopes = snapshot
            .kinds
            .iter()
            .map(|kind| if *kind == metadata::RootKind::Extension { extension_scope } else { None })
            .collect();
        self.set_workspace_configs_snapshot(snapshot);
    }

    /// Set the full workspace-configs snapshot (roots + dependency closures +
    /// topology fingerprint) as ONE input write, so a project reload is atomic:
    /// no query can observe new paths with old closures or vice versa.
    pub fn set_workspace_configs_snapshot(&mut self, snapshot: metadata::WorkspaceConfigsSnapshot) {
        use salsa::Setter;
        assert_eq!(
            snapshot.paths.len(),
            snapshot.canonical_paths.len(),
            "workspace-configs snapshot: canonical_paths must parallel paths"
        );
        assert_eq!(
            snapshot.paths.len(),
            snapshot.closures.len(),
            "workspace-configs snapshot: closures must parallel paths"
        );
        assert_eq!(
            snapshot.paths.len(),
            snapshot.topological_order.len(),
            "workspace-configs snapshot: topological_order must cover every path"
        );
        assert_eq!(
            snapshot.paths.len(),
            snapshot.kinds.len(),
            "workspace-configs snapshot: kinds must parallel paths"
        );
        assert_eq!(
            snapshot.paths.len(),
            snapshot.extension_scopes.len(),
            "workspace-configs snapshot: extension_scopes must parallel paths"
        );
        assert!(
            snapshot.kinds.iter().zip(&snapshot.extension_scopes).all(|(kind, scope)| {
                matches!((kind, scope), (metadata::RootKind::Extension, _))
                    || (*kind != metadata::RootKind::Extension && scope.is_none())
            }),
            "workspace-configs snapshot: base and external roots cannot declare an extension Scope"
        );
        assert!(
            snapshot.closures.iter().flatten().all(|&dep| dep < snapshot.paths.len()),
            "workspace-configs snapshot: closure indices must point into paths"
        );
        assert!(
            snapshot.topological_order.iter().all(|&idx| idx < snapshot.paths.len()),
            "workspace-configs snapshot: topological_order indices must point into paths"
        );
        let mut unique_order = snapshot.topological_order.clone();
        unique_order.sort_unstable();
        unique_order.dedup();
        assert_eq!(
            unique_order.len(),
            snapshot.paths.len(),
            "workspace-configs snapshot: topological_order must not repeat paths"
        );
        for (_, path, _) in snapshot.prepared_roots() {
            self.ensure_config_revision_input(&path.to_string_lossy());
        }
        self.clear_dir_root_caches();
        let input = self.workspace_configs();
        input.set_snapshot(self).to(Arc::new(snapshot));
    }

    pub fn workspace_configs_snapshot(&self) -> Arc<metadata::WorkspaceConfigsSnapshot> {
        self.workspace_configs().snapshot(self)
    }

    pub fn all_config_paths(&self) -> Vec<(Option<String>, std::path::PathBuf)> {
        self.workspace_configs().snapshot(self).paths.clone()
    }

    /// The base and its extensions in topological order — the designer's view,
    /// with external objects left out. See [`metadata::WorkspaceConfigsSnapshot::designer_order`].
    pub fn designer_config_paths(&self) -> Vec<(Option<String>, std::path::PathBuf)> {
        let snapshot = self.workspace_configs_snapshot();
        snapshot.designer_order().map(|idx| snapshot.paths[idx].clone()).collect()
    }

    pub fn config_root_rank_and_label(&self, file_id: FileId) -> Option<(usize, Option<String>)> {
        let file_path = vfs_helpers::get_file_path(self, file_id)?;
        self.config_root_rank_for_path(&file_path)
    }

    /// The same ranking, addressed by PATH.
    ///
    /// A caller that already holds the path must not go back through the file id:
    /// graph batches intentionally register text and file→root inputs only for
    /// their own slice. Path lookup can use the shared root's exact FileId without
    /// those registrations, but this method's caller already has the path.
    /// See `CommonModuleCandidates::reflagged` for the same asymmetry.
    pub fn config_root_rank_for_path(
        &self,
        file_path: &std::path::Path,
    ) -> Option<(usize, Option<String>)> {
        let snapshot = self.workspace_configs_snapshot();
        let mut best: Option<(usize, usize, Option<String>)> = None;
        for (rank, &index) in snapshot.topological_order.iter().enumerate() {
            let configured = &snapshot.paths[index].1;
            let canonical = &snapshot.canonical_paths[index];
            if let Some(matched) =
                vfs_helpers::match_root_prefix_components(file_path, configured, canonical)
            {
                if best.as_ref().is_none_or(|(best_len, _, _)| matched >= *best_len) {
                    best = Some((matched, rank, snapshot.paths[index].0.clone()));
                }
            }
        }
        if !snapshot.external_owners.is_empty() {
            let base_rank = snapshot.topological_order.len();
            snapshot.for_each_prepared_root(|index, _, configured, canonical| {
                if index < snapshot.paths.len() {
                    return;
                }
                if let Some(matched) =
                    vfs_helpers::match_root_prefix_components(file_path, configured, canonical)
                {
                    let rank = base_rank + (index - snapshot.paths.len());
                    if best.as_ref().is_none_or(|(best_len, _, _)| matched >= *best_len) {
                        best = Some((matched, rank, None));
                    }
                }
            });
        }
        best.map(|(_, rank, label)| (rank, label))
    }

    pub fn visible_config_root_ranks(&self, file_id: FileId) -> Option<Vec<usize>> {
        let roots = self.visible_roots_for_file(file_id)?;
        Some(
            roots
                .main
                .iter()
                .chain(roots.chain.iter().map(|(_, path)| path))
                .filter_map(|path| self.config_root_rank_for_path(path).map(|(rank, _)| rank))
                .collect(),
        )
    }

    /// Set (or update) one config root's metadata structure listing. Must run
    /// outside any tracked query. On reload it updates the existing input in place
    /// so previously recorded `config_index`/`resolve_metadata_object` dependencies
    /// stay valid and re-derive from the new structure.
    pub fn set_metadata_listing(&mut self, root: &str, listing: metadata::MetadataListingData) {
        self.set_metadata_listing_snapshot(root, listing.into());
    }

    /// Install owner-prepared listing data while creating this storage's own
    /// Salsa input IDs. The Arc payloads can remain shared across storages.
    ///
    /// A field is written only when its value changes: a storage that follows an owner
    /// gets the whole listing again with every publication, and a write sends every
    /// query that read the field back to recompute — the whole configuration's parse
    /// among them.
    pub fn set_metadata_listing_snapshot(
        &mut self,
        root: &str,
        listing: metadata::MetadataListingSnapshot,
    ) {
        use salsa::Setter;
        self.metadata_listings_present.store(true, Ordering::Release);
        let key = metadata::canonicalize_configuration_path(root);
        let metadata::MetadataListingSnapshot {
            entries,
            defined_types,
            common_modules,
            event_subscriptions,
            scheduled_jobs,
            roles,
            http_services,
            web_services,
            integration_services,
            subsystems,
            common_attributes,
            document_journals,
            document_journals_incomplete,
        } = listing;
        match self.metadata_listings.get(&key).map(|e| *e.value()) {
            Some(input) => {
                macro_rules! set_changed {
                    ($($field:ident => $setter:ident),* $(,)?) => {$(
                        if *input.$field(self) != $field {
                            input.$setter(self).to($field);
                        }
                    )*};
                }
                set_changed!(
                    entries => set_entries,
                    defined_types => set_defined_types,
                    common_modules => set_common_modules,
                    event_subscriptions => set_event_subscriptions,
                    scheduled_jobs => set_scheduled_jobs,
                    roles => set_roles,
                    http_services => set_http_services,
                    web_services => set_web_services,
                    integration_services => set_integration_services,
                    subsystems => set_subsystems,
                    common_attributes => set_common_attributes,
                    document_journals => set_document_journals,
                    document_journals_incomplete => set_document_journals_incomplete,
                );
            }
            None => {
                let input = metadata::MetadataListingInput::builder(
                    entries,
                    defined_types,
                    common_modules,
                    event_subscriptions,
                    scheduled_jobs,
                    roles,
                    http_services,
                    web_services,
                    integration_services,
                    subsystems,
                    common_attributes,
                    document_journals,
                    document_journals_incomplete,
                )
                .durability(salsa::Durability::MEDIUM)
                .new(self);
                self.metadata_listings.insert(key, input);
            }
        }
    }

    /// The metadata structure-listing input for a config root, if one was set.
    /// Resolution consumers fold this through `resolve_metadata_object`.
    pub fn metadata_listing(&self, root: &str) -> Option<metadata::MetadataListingInput> {
        let key = metadata::canonicalize_configuration_path(root);
        self.metadata_listings.get(&key).map(|e| *e.value())
    }

    fn has_metadata_listings(&self) -> bool {
        self.metadata_listings_present.load(Ordering::Acquire)
    }

    /// Copy a prepared metadata listing into storage-neutral values. A second
    /// Salsa storage must create its own inputs rather than reuse this input ID.
    pub fn metadata_listing_data(&self, root: &str) -> Option<metadata::MetadataListingData> {
        let snapshot = self.metadata_listing_snapshot(root)?;
        Some(metadata::MetadataListingData {
            entries: snapshot.entries.as_ref().clone(),
            defined_types: snapshot.defined_types.as_ref().clone(),
            common_modules: snapshot.common_modules.as_ref().clone(),
            event_subscriptions: snapshot.event_subscriptions.as_ref().clone(),
            scheduled_jobs: snapshot.scheduled_jobs.as_ref().clone(),
            roles: snapshot.roles.as_ref().clone(),
            http_services: snapshot.http_services.as_ref().clone(),
            web_services: snapshot.web_services.as_ref().clone(),
            integration_services: snapshot.integration_services.as_ref().clone(),
            subsystems: snapshot.subsystems.as_ref().clone(),
            common_attributes: snapshot.common_attributes.as_ref().clone(),
            document_journals: snapshot.document_journals.as_ref().clone(),
            document_journals_incomplete: snapshot.document_journals_incomplete,
        })
    }

    /// Clone the prepared Arc-backed fields without copying metadata names or
    /// allocating Salsa IDs from the source storage.
    pub fn metadata_listing_snapshot(
        &self,
        root: &str,
    ) -> Option<metadata::MetadataListingSnapshot> {
        let input = self.metadata_listing(root)?;
        Some(metadata::MetadataListingSnapshot {
            entries: input.entries(self).clone(),
            defined_types: input.defined_types(self).clone(),
            common_modules: input.common_modules(self).clone(),
            event_subscriptions: input.event_subscriptions(self).clone(),
            scheduled_jobs: input.scheduled_jobs(self).clone(),
            roles: input.roles(self).clone(),
            http_services: input.http_services(self).clone(),
            web_services: input.web_services(self).clone(),
            integration_services: input.integration_services(self).clone(),
            subsystems: input.subsystems(self).clone(),
            common_attributes: input.common_attributes(self).clone(),
            document_journals: input.document_journals(self).clone(),
            document_journals_incomplete: *input.document_journals_incomplete(self),
        })
    }

    /// The ONE per-file visibility resolver: the config roots a file may see.
    /// `chain` lists the file's transitive extension dependencies in stable
    /// topological order with the file's own extension LAST — so forward overlay
    /// composition applies dependencies before dependents, and reverse iteration
    /// gives replacement/name-lookup precedence (own first). A base-config file
    /// gets an empty chain; without declared dependencies the chain is exactly
    /// `[own]`, the pre-dependency semantics. `None` when no config roots are
    /// registered or the file's path is unknown.
    pub fn visible_roots_for_file(&self, file_id: FileId) -> Option<VisibleRoots> {
        let file_path = vfs_helpers::get_file_path(self, file_id)?;
        let snapshot = RootDatabaseImpl::workspace_configs_snapshot(self);
        if snapshot.paths.is_empty() {
            return None;
        }

        let mut best: Option<(usize, usize)> = None;
        let mut matched_extra_configured: Option<PathBuf> = None;
        snapshot.for_each_prepared_root(|index, _, configured, canonical| {
            if let Some(len) = vfs_helpers::match_root_prefix_len(&file_path, configured, canonical)
            {
                if best.is_none_or(|(best_len, _)| len >= best_len) {
                    best = Some((len, index));
                    matched_extra_configured =
                        (index >= snapshot.paths.len()).then(|| configured.to_path_buf());
                }
            }
        });
        let matched = best.map(|(_, index)| index);
        if let Some(configured) = matched_extra_configured {
            return Some(VisibleRoots { main: Some(configured), chain: Vec::new() });
        }
        let own = matched.filter(|index| snapshot.paths[*index].0.is_some());
        let main = own.and_then(|index| snapshot.external_owner(index)).map_or_else(
            || {
                snapshot
                    .paths
                    .iter()
                    .find_map(|(label, path)| label.is_none().then(|| path.clone()))
            },
            |owner| {
                owner.compilation_root().map(|root| {
                    let mut found = None;
                    snapshot.for_each_prepared_root(|_, _, configured, canonical| {
                        if found.is_none() && canonical == root.canonical_path {
                            found = Some(configured.to_path_buf());
                        }
                    });
                    found.unwrap_or_else(|| root.path.clone())
                })
            },
        );

        let chain = own
            .map(|own_idx| {
                let entry = |idx: usize| {
                    let (label, path) = &snapshot.paths[idx];
                    (label.clone().unwrap_or_default(), path.clone())
                };
                let mut chain: Vec<(String, PathBuf)> =
                    snapshot.closures[own_idx].iter().map(|&dep| entry(dep)).collect();
                chain.push(entry(own_idx));
                chain
            })
            .unwrap_or_default();

        Some(VisibleRoots { main, chain })
    }

    /// Owning extension qualifier for `path`, or `None` for the base configuration, external
    /// objects, or paths outside registered roots. Legacy extensions sharing a basename are
    /// disambiguated via [`bsl_config::extension_graph_qualifiers`].
    pub fn extension_name_for_path(&self, file_path: &Path) -> Option<String> {
        let snapshot = RootDatabaseImpl::workspace_configs_snapshot(self);
        let mut best: Option<(usize, usize)> = None;
        snapshot.for_each_prepared_root(|index, _, configured, canonical| {
            if let Some(len) = vfs_helpers::match_root_prefix_len(file_path, configured, canonical)
            {
                if best.is_none_or(|(best_len, _)| len >= best_len) {
                    best = Some((len, index));
                }
            }
        });
        let (_, index) = best?;
        if index >= snapshot.paths.len() || snapshot.kinds[index] != metadata::RootKind::Extension {
            return None;
        }
        let ext_entries: Vec<(usize, (String, PathBuf))> = snapshot
            .paths
            .iter()
            .enumerate()
            .filter(|(i, _)| snapshot.kinds[*i] == metadata::RootKind::Extension)
            .filter_map(|(i, (label, path))| Some((i, (label.clone()?, path.clone()))))
            .collect();
        let pos = ext_entries.iter().position(|(i, _)| *i == index)?;
        let pairs: Vec<(String, PathBuf)> = ext_entries.into_iter().map(|(_, pair)| pair).collect();
        bsl_config::extension_graph_qualifiers(&pairs).into_iter().nth(pos)
    }

    /// For `file_id`: the structure listing of the main config root and the
    /// listings of the file's visibility chain (dependencies first, own extension
    /// last), plus whether the per-MDO substrate is populated (the bootstrap ran
    /// for the roots this resolution touches). `None` if the file has no config
    /// root. Shared by the per-file resolvers so they pick the same roots and
    /// make the same bootstrapped-vs-fallback decision.
    fn metadata_listings_for_file(
        &self,
        file_id: FileId,
    ) -> Option<(
        Option<metadata::MetadataListingInput>,
        Vec<Option<metadata::MetadataListingInput>>,
        bool,
    )> {
        let roots = match self.visible_roots_for_file(file_id) {
            Some(roots) => roots,
            // No registered config roots (single-file / batch mode): report "not
            // bootstrapped" with empty listings so callers reach their
            // whole-config fallback, exactly as before the chain resolver.
            // `None` overall remains reserved for a file with no known path.
            None => {
                vfs_helpers::get_file_path(self, file_id)?;
                VisibleRoots { main: None, chain: Vec::new() }
            }
        };

        let main_listing = roots.main.as_ref().map(|p| self.metadata_listing(&p.to_string_lossy()));
        let chain_listings: Vec<Option<metadata::MetadataListingInput>> =
            roots.chain.iter().map(|(_, p)| self.metadata_listing(&p.to_string_lossy())).collect();
        // "Bootstrapped" means every listing this resolution needs is present.
        // Which listings those are depends on the project: one with a base needs the
        // base listed, while an extension-only project has no base to list and is
        // served entirely by the chain. Demanding a base listing from a project that
        // has none would pin it to the whole-config fallback forever.
        //
        // With no config roots registered at all (the batch / CLI path that never
        // calls `set_workspace_configs`) the chain is empty and nothing is
        // bootstrapped, so callers reach their whole-config fallback. A root present
        // but without a listing (batch/graph/tests) is likewise not bootstrapped —
        // EVERY chain root must be listed, or the per-MDO path would silently drop a
        // dependency's objects.
        let base_ready = match roots.main {
            Some(_) => matches!(main_listing, Some(Some(_))),
            None => !roots.chain.is_empty(),
        };
        let bootstrapped = base_ready && chain_listings.iter().all(|l| l.is_some());

        Some((main_listing.flatten(), chain_listings, bootstrapped))
    }

    /// The listings a per-file lookup reads once the substrate is populated: the
    /// base when the project has one, otherwise the file's own visibility chain.
    ///
    /// Lookups that compose a base with an overlay take `main` and the chain apart
    /// themselves; this is for the ones that read a single side. Reading `main`
    /// alone would answer "not found" for an extension-only project, which has no
    /// base — while the whole-config fallback answers correctly from the extension.
    fn substrate_listings(
        main_listing: Option<metadata::MetadataListingInput>,
        chain_listings: &[Option<metadata::MetadataListingInput>],
    ) -> Vec<metadata::MetadataListingInput> {
        match main_listing {
            Some(listing) => vec![listing],
            // The chain is stored dependencies-first with the file's own extension
            // last, but replacement runs the other way: the extension that owns the
            // file wins over the one it borrows from. Reading it forward would hand
            // back a dependency's object and quietly disagree with the whole-config
            // path, which composes the overlay.
            None => chain_listings.iter().rev().flatten().copied().collect(),
        }
    }

    /// Event subscriptions do not overlay another object's metadata: declarations
    /// in the base and every visible extension remain independently active. Keep
    /// the base first so a duplicate name retains the established base-first lookup.
    fn visible_event_subscription_listings(
        main_listing: Option<metadata::MetadataListingInput>,
        chain_listings: &[Option<metadata::MetadataListingInput>],
    ) -> Vec<metadata::MetadataListingInput> {
        main_listing.into_iter().chain(chain_listings.iter().flatten().copied()).collect()
    }

    /// Names collected from several listings, deduplicated the way
    /// [`Self::subsystem_names_for_file`] does it: one chain can declare the same
    /// object in a dependency and in the extension that borrows it, and a list shown
    /// to the user must carry it once. Case-insensitive, because BSL names are.
    fn dedup_names(names: impl IntoIterator<Item = String>) -> Vec<String> {
        let mut seen = HashSet::new();
        names.into_iter().filter(|name| seen.insert(name.fold_lower())).collect()
    }

    fn extension_common_attributes_for_listing(
        &self,
        listing: metadata::MetadataListingInput,
        main_listing: Option<metadata::MetadataListingInput>,
        mdo_type: bsl_metadata::MdoType,
        name: &str,
    ) -> Option<bsl_metadata::ObjectCommonAttributes> {
        let snapshot = self.workspace_configs_snapshot();
        let owner = snapshot.paths.iter().enumerate().find_map(|(idx, (_, path))| {
            (self.metadata_listing(&path.to_string_lossy()) == Some(listing)).then_some(idx)
        })?;
        if snapshot.kinds[owner] != metadata::RootKind::Extension {
            return None;
        }
        let local = metadata::common_attribute_set(self, listing);
        let main = main_listing.map(|listing| metadata::common_attribute_set(self, listing));
        Some(match snapshot.extension_scopes[owner] {
            Some(scope) => local.for_extension_object(main.as_deref(), scope, mdo_type, name),
            None => local.for_legacy_object(mdo_type, name),
        })
    }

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

    /// [`Self::document_journal_exists_for_file`] over the designer's view alone, for a query
    /// that belongs to no file. A root without a complete listing leaves the answer unknown
    /// unless another root already holds the journal.
    pub fn document_journal_exists_across_designer_roots(&self, name: &str) -> Option<bool> {
        let roots = self.designer_config_roots();
        if roots.is_empty() {
            return None;
        }
        let mut incomplete = false;
        for root in roots {
            let Some(listing) = self.metadata_listing(&root) else {
                incomplete = true;
                continue;
            };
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

    /// Config-root path strings in visibility precedence: the base configuration first,
    /// then each extension, then every external object. Order is load-bearing for the
    /// `*_across_roots` resolvers — the base is an object's authoritative definition,
    /// extensions overlay it, and an external root holds only its own kind.
    fn ordered_config_roots(&self) -> Vec<String> {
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
    fn designer_config_roots(&self) -> Vec<String> {
        let snapshot = self.workspace_configs_snapshot();
        snapshot
            .designer_order()
            .map(|idx| snapshot.paths[idx].1.to_string_lossy().into_owned())
            .collect()
    }

    fn effective_metadata_members_from_roots(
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

    fn resolve_metadata_object_over(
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

    fn document_recorders_across_designer_roots(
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

    fn resolve_register_over(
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

    fn resolve_defined_type_over(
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

    fn reconcile_common_module_protection(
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

    fn common_module_owner_of_file(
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

    fn resolve_application_module_files_uncached_impl(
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

    fn features(&self) -> FeaturesInput {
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

    fn note_unregistered_file_root(&self) {
        self.file_root_lookup_miss.store(true, Ordering::Release);
        let _epoch = self.file_root_lookup_epoch();
    }

    fn file_root_lookup_epoch(&self) -> u64 {
        FileRootLookupEpoch::try_get(self)
            .expect("FileRootLookupEpoch is created in RootDatabaseImpl::new")
            .epoch(self)
    }

    fn bump_file_root_lookup_epoch_if_observed(&mut self) {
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
    fn configuration_input_with_walk<'db>(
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

use vfs_helpers::find_configuration_root_in_pass;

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

#[cfg(test)]
#[path = "database_impl_tests.rs"]
mod database_impl_tests;
