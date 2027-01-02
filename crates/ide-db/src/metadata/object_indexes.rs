use std::sync::Arc;

use intern::NormName;
use rustc_hash::FxHashMap;
use stdx::case::CaseExt;

use super::{
    heap_estimate, subsystem_lookup, warn_on_stem_name_divergence, MetadataListingInput,
    WorkspaceConfigsInput,
};

/// The main XML file of a single defined type, interned so
/// [`parse_defined_type_query`] keys on the file identity; its content revision
/// drives invalidation, so editing one defined type re-parses only it.
#[salsa::interned(debug, heap_size = stdx::heap::zero)]
pub struct DefinedTypeFile<'db> {
    #[returns(copy)]
    pub main: vfs::FileId,
}

/// Parse one defined type from its main XML, read through the versioned VFS. The
/// defined-type counterpart of [`super::parse_register_query`]; keeps the parsed `<Name>`
/// so [`resolve_defined_type`] can flag a stem-vs-`<Name>` divergence, then projects
/// to the underlying type (the resolution unit; an extension overlay replaces it
/// wholesale). Backdates on an unchanged defined type.
#[salsa::tracked(eviction(policy = sieve, capacity = 8192), heap_size = heap_estimate::defined_type_heap, returns(clone))]
pub fn parse_defined_type_query(
    db: &dyn base_db::SourceDatabase,
    file: DefinedTypeFile<'_>,
) -> Option<Arc<bsl_metadata::DefinedType>> {
    let _span = tracing::info_span!("parse_defined_type").entered();

    let main_text = db.file_text_ref(file.main(db));
    bsl_metadata::parse_defined_type_from_text(main_text).map(Arc::new)
}

/// A config root's `lowercased-name -> defined-type file` lookup, derived from its
/// [`MetadataListingInput`]'s `defined_types` field. Tracked on that field alone,
/// so a content edit leaves it memoised and an MDO structure change does not
/// invalidate it.
#[derive(Default, PartialEq, Eq, Debug)]
pub struct DefinedTypeIndex {
    pub(super) by_name: FxHashMap<NormName, vfs::FileId>,
}

impl DefinedTypeIndex {
    pub fn lookup(&self, name: &str) -> Option<vfs::FileId> {
        self.by_name.get(&NormName::intern(name)).copied()
    }
}

/// Build a config root's defined-type name lookup from its structure listing.
#[salsa::tracked(heap_size = heap_estimate::defined_type_index_heap, returns(ref))]
pub fn defined_type_index(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
) -> Arc<DefinedTypeIndex> {
    let _span = tracing::info_span!("defined_type_index").entered();

    let entries = listing.defined_types(db);
    let mut by_name: FxHashMap<_, _> =
        FxHashMap::with_capacity_and_hasher(entries.len(), Default::default());
    for entry in entries.iter() {
        by_name.insert(NormName::intern(&entry.name), entry.main);
    }
    Arc::new(DefinedTypeIndex { by_name })
}

/// Resolve a single defined type's underlying type within one config root, at
/// per-defined-type Salsa granularity.
#[salsa::tracked(heap_size = heap_estimate::defined_type_projection_heap, returns(clone))]
pub fn resolve_defined_type(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
    name: String,
) -> Option<Arc<bsl_metadata::AttributeType>> {
    resolve_defined_type_entry(db, listing, name).map(|(ty, _)| ty)
}

/// Resolve a single defined type's underlying type and whether that layer explicitly
/// declared a type (`false` only for adopted overlays that omitted `<type>`).
#[salsa::tracked(heap_size = heap_estimate::defined_type_entry_projection_heap, returns(clone))]
pub(crate) fn resolve_defined_type_entry(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
    name: String,
) -> Option<(Arc<bsl_metadata::AttributeType>, bool)> {
    let _span = tracing::info_span!("resolve_defined_type").entered();

    let index = defined_type_index(db, listing);
    let main = index.lookup(&name)?;
    let file = DefinedTypeFile::new(db, main);
    let defined_type = parse_defined_type_query(db, file)?;
    warn_on_stem_name_divergence("DefinedType", &name, defined_type.name());
    Some((Arc::new(defined_type.underlying_type().clone()), defined_type.has_explicit_type()))
}

/// The main XML file of a single common module, interned so
/// [`parse_common_module_query`] keys on the file identity; its content revision
/// drives invalidation, so editing one common module re-parses only it.
#[salsa::interned(debug, heap_size = stdx::heap::zero)]
pub struct CommonModuleFile<'db> {
    #[returns(copy)]
    pub main: vfs::FileId,
}

/// Parse one common module's metadata from its main XML, read through the versioned
/// VFS. The common-module counterpart of [`parse_defined_type_query`]; only metadata
/// (flags + name) is read — the module body is resolved through the symbol tree.
/// Backdates on unchanged metadata.
#[salsa::tracked(eviction(policy = sieve, capacity = 8192), heap_size = heap_estimate::common_module_heap, returns(clone))]
pub fn parse_common_module_query(
    db: &dyn base_db::SourceDatabase,
    file: CommonModuleFile<'_>,
) -> Option<Arc<bsl_metadata::CommonModule>> {
    let _span = tracing::info_span!("parse_common_module").entered();

    let main_text = db.file_text_ref(file.main(db));
    bsl_metadata::parse_common_module_from_text(main_text).map(Arc::new)
}

/// Global candidates from one root's complete module metadata, independent of
/// object families and module bodies. Overlay/visibility policy stays in the resolver.
#[salsa::tracked(returns(ref))]
pub fn global_common_module_candidates(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
) -> Vec<hir::Name> {
    use bsl_metadata::traits::MdObject;
    listing
        .common_modules(db)
        .iter()
        .filter_map(|entry| {
            let file = CommonModuleFile::new(db, entry.main);
            let module = parse_common_module_query(db, file)?;
            module.is_global().then(|| hir::Name::new(module.name()))
        })
        .collect()
}

/// Privileged flags of raw visible-root candidates. A diagnostic intentionally
/// checks the union before overlay, so this does not resolve an effective module.
#[salsa::tracked(returns(ref))]
pub fn privileged_common_module_names(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
) -> Vec<String> {
    use bsl_metadata::traits::MdObject;
    listing
        .common_modules(db)
        .iter()
        .filter_map(|entry| {
            let file = CommonModuleFile::new(db, entry.main);
            let module = parse_common_module_query(db, file)?;
            module.is_privileged().then(|| module.name().to_owned())
        })
        .collect()
}

/// Only names which diverge from their descriptor stems. Built on an exceptional
/// source-owner miss, so ordinary metadata lookups do not parse unrelated headers.
#[salsa::tracked(returns(ref))]
fn declared_name_aliases(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
    kind: bsl_metadata::MdoType,
) -> Vec<String> {
    let entries: Vec<_> = if kind == bsl_metadata::MdoType::CommonModule {
        listing.common_modules(db).iter().map(|entry| (entry.name.clone(), entry.main)).collect()
    } else {
        listing
            .entries(db)
            .iter()
            .filter(|entry| entry.kind == kind)
            .map(|entry| (entry.name.clone(), entry.main))
            .collect()
    };
    entries
        .into_iter()
        .filter_map(|(stem, file)| {
            let name = bsl_metadata::xml_parser::declared_metadata_name(db.file_text_ref(file))?;
            (!stdx::case::eq_ignore_case(&stem, &name)).then_some(name)
        })
        .collect()
}

pub(crate) fn has_declared_name_alias(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
    kind: bsl_metadata::MdoType,
    name: &str,
) -> bool {
    declared_name_aliases(db, listing, kind)
        .iter()
        .any(|alias| stdx::case::eq_ignore_case(alias, name))
}

/// A config root's common-module lookup, derived from its [`MetadataListingInput`]'s
/// `common_modules` field: `lowercased-name -> main XML` for the by-name resolution,
/// and `module-file id -> name` for the reverse "which common module owns this
/// `.bsl`" lookup. Tracked on that field alone, so a content edit leaves it memoised.
#[derive(Default, PartialEq, Eq, Debug)]
pub struct CommonModuleIndex {
    pub(super) by_name: std::collections::HashMap<String, vfs::FileId>,
    pub(super) by_module_file: std::collections::HashMap<vfs::FileId, String>,
    /// `lowercased-name -> Ext/Module.bsl id`, for resolving a common module's
    /// body file scoped to this root (method/parameter validation needs the body,
    /// not the metadata XML). Absent for modules whose body was not enrolled.
    pub(super) module_file_by_name: std::collections::HashMap<String, vfs::FileId>,
    /// `lowercased-name -> Ext/Module.bsl id` for bodies that exist but could not
    /// be read. Disjoint from `module_file_by_name`: a body is in one or neither.
    pub(super) unread_module_file_by_name: std::collections::HashMap<String, vfs::FileId>,
}

impl CommonModuleIndex {
    pub fn lookup(&self, name: &str) -> Option<vfs::FileId> {
        self.by_name.get(&name.fold_lower()).copied()
    }

    /// The `Ext/Module.bsl` id of the common module `name` in this root, if known.
    pub fn lookup_module_file(&self, name: &str) -> Option<vfs::FileId> {
        self.module_file_by_name.get(&name.fold_lower()).copied()
    }

    /// The `Ext/Module.bsl` id of the common module `name` in this root when that
    /// body exists but could not be read.
    pub fn lookup_unread_module_file(&self, name: &str) -> Option<vfs::FileId> {
        self.unread_module_file_by_name.get(&name.fold_lower()).copied()
    }

    /// The lowercased name of the common module whose `Ext/Module.bsl` is
    /// `module_file`, if any.
    pub fn name_for_module_file(&self, module_file: vfs::FileId) -> Option<&str> {
        self.by_module_file.get(&module_file).map(String::as_str)
    }
}

/// Build a config root's common-module lookup from its structure listing.
#[salsa::tracked(heap_size = heap_estimate::common_module_index_heap, returns(ref))]
pub fn common_module_index(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
) -> Arc<CommonModuleIndex> {
    let _span = tracing::info_span!("common_module_index").entered();

    let entries = listing.common_modules(db);
    let mut by_name = std::collections::HashMap::with_capacity(entries.len());
    let mut by_module_file = std::collections::HashMap::new();
    let mut module_file_by_name = std::collections::HashMap::new();
    let mut unread_module_file_by_name = std::collections::HashMap::new();
    for entry in entries.iter() {
        by_name.insert(entry.name.fold_lower(), entry.main);
        if let Some(module_file) = entry.module_file {
            by_module_file.insert(module_file, entry.name.fold_lower());
            module_file_by_name.insert(entry.name.fold_lower(), module_file);
        }
        if let Some(unread) = entry.unread_module_file {
            unread_module_file_by_name.insert(entry.name.fold_lower(), unread);
            by_module_file.entry(unread).or_insert_with(|| entry.name.fold_lower());
        }
    }
    Arc::new(CommonModuleIndex {
        by_name,
        by_module_file,
        module_file_by_name,
        unread_module_file_by_name,
    })
}

/// Apply Salsa-tracked V8 binary protection from `body_file` onto a parsed CommonModule.
fn with_body_protection(
    db: &dyn base_db::SourceDatabase,
    module: Arc<bsl_metadata::CommonModule>,
    body_file: Option<vfs::FileId>,
) -> Arc<bsl_metadata::CommonModule> {
    if body_file.is_some_and(|body_id| db.file_is_protected(body_id)) {
        let mut cm = (*module).clone();
        cm.set_uri(None);
        cm.set_protected(true);
        Arc::new(cm)
    } else {
        module
    }
}

/// Resolve a single common module's metadata by name within one config root, at
/// per-common-module Salsa granularity. The common-module counterpart of
/// [`resolve_defined_type`]; extension overlay across roots is composed by callers
/// (a borrowed module inherits the properties absent in its XML from the base).
#[salsa::tracked(heap_size = heap_estimate::shared_common_module_heap, returns(clone))]
pub fn resolve_common_module(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
    name: String,
) -> Option<Arc<bsl_metadata::CommonModule>> {
    let _span = tracing::info_span!("resolve_common_module").entered();

    use bsl_metadata::traits::MdObject;
    let index = common_module_index(db, listing);
    let main = index.lookup(&name)?;
    let file = CommonModuleFile::new(db, main);
    let module = parse_common_module_query(db, file)?;
    warn_on_stem_name_divergence("CommonModule", &name, module.name());
    let body = index.lookup_module_file(&name).or_else(|| index.lookup_unread_module_file(&name));
    Some(with_body_protection(db, module, body))
}

/// Resolve the common module whose `Ext/Module.bsl` is `module_file` within one
/// config root. Answers "which common module owns this `.bsl`?" via the reverse
/// index, then parses that module's metadata at per-common-module granularity.
#[salsa::tracked(heap_size = heap_estimate::shared_common_module_heap, returns(clone))]
pub fn resolve_common_module_by_file(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
    module_file: vfs::FileId,
) -> Option<Arc<bsl_metadata::CommonModule>> {
    let _span = tracing::info_span!("resolve_common_module_by_file").entered();

    let index = common_module_index(db, listing);
    let name = index.name_for_module_file(module_file)?;
    let main = index.lookup(name)?;
    let file = CommonModuleFile::new(db, main);
    let module = parse_common_module_query(db, file)?;
    Some(with_body_protection(db, module, Some(module_file)))
}

/// The main XML file of a single event subscription, interned so
/// [`parse_event_subscription_query`] keys on the file identity; its content
/// revision drives invalidation, so editing one subscription re-parses only it.
#[salsa::interned(debug, heap_size = stdx::heap::zero)]
pub struct EventSubscriptionFile<'db> {
    #[returns(copy)]
    pub main: vfs::FileId,
}

/// Parse one event subscription from its main XML, read through the versioned VFS.
/// Backdates on unchanged metadata.
#[salsa::tracked(eviction(policy = sieve, capacity = 8192), heap_size = heap_estimate::event_subscription_heap, returns(clone))]
pub fn parse_event_subscription_query(
    db: &dyn base_db::SourceDatabase,
    file: EventSubscriptionFile<'_>,
) -> Option<Arc<bsl_metadata::EventSubscription>> {
    let _span = tracing::info_span!("parse_event_subscription").entered();

    let main_text = db.file_text_ref(file.main(db));
    bsl_metadata::parse_event_subscription_from_text(main_text).map(Arc::new)
}

/// A config root's event-subscription lookup, derived from its
/// [`MetadataListingInput`]'s `event_subscriptions` field. Tracked on that field
/// alone, so a content edit leaves it memoised and unrelated MDO structure changes
/// do not invalidate it.
#[derive(Default, PartialEq, Eq, Debug)]
pub struct EventSubscriptionIndex {
    pub(super) by_name: std::collections::HashMap<String, vfs::FileId>,
}

impl EventSubscriptionIndex {
    pub fn lookup(&self, name: &str) -> Option<vfs::FileId> {
        self.by_name.get(&name.fold_lower()).copied()
    }
}

/// Build a config root's event-subscription name lookup from its structure listing.
#[salsa::tracked(heap_size = heap_estimate::event_subscription_index_heap, returns(ref))]
pub fn event_subscription_index(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
) -> Arc<EventSubscriptionIndex> {
    let _span = tracing::info_span!("event_subscription_index").entered();

    let entries = listing.event_subscriptions(db);
    let mut by_name = std::collections::HashMap::with_capacity(entries.len());
    for entry in entries.iter() {
        by_name.insert(entry.name.fold_lower(), entry.main);
    }
    Arc::new(EventSubscriptionIndex { by_name })
}

/// Resolve a single event subscription's metadata by name within one config root,
/// at per-event-subscription Salsa granularity. Extension overlay across roots is
/// composed by callers (an extension replaces the subscription wholesale).
#[salsa::tracked(heap_size = heap_estimate::shared_event_subscription_heap, returns(clone))]
pub fn resolve_event_subscription(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
    name: String,
) -> Option<Arc<bsl_metadata::EventSubscription>> {
    let _span = tracing::info_span!("resolve_event_subscription").entered();

    let index = event_subscription_index(db, listing);
    let main = index.lookup(&name)?;
    let file = EventSubscriptionFile::new(db, main);
    let subscription = parse_event_subscription_query(db, file)?;
    warn_on_stem_name_divergence("EventSubscription", &name, subscription.name());
    Some(subscription)
}

/// The main XML file of a single scheduled job, interned so
/// [`parse_scheduled_job_query`] keys on the file identity; its content revision
/// drives invalidation, so editing one scheduled job re-parses only it.
#[salsa::interned(debug, heap_size = stdx::heap::zero)]
pub struct ScheduledJobFile<'db> {
    #[returns(copy)]
    pub main: vfs::FileId,
}

/// Parse one scheduled job from its main XML, read through the versioned VFS. The
/// scheduled-job counterpart of [`parse_event_subscription_query`]; backdates on
/// unchanged metadata.
#[salsa::tracked(eviction(policy = sieve, capacity = 8192), heap_size = heap_estimate::scheduled_job_heap, returns(clone))]
pub fn parse_scheduled_job_query(
    db: &dyn base_db::SourceDatabase,
    file: ScheduledJobFile<'_>,
) -> Option<Arc<bsl_metadata::ScheduledJob>> {
    let _span = tracing::info_span!("parse_scheduled_job").entered();

    let main_text = db.file_text_ref(file.main(db));
    bsl_metadata::parse_scheduled_job_from_text(main_text).map(Arc::new)
}

/// A config root's scheduled-job lookup, derived from its
/// [`MetadataListingInput`]'s `scheduled_jobs` field. Tracked on that field alone,
/// so a content edit leaves it memoised and unrelated MDO structure changes do
/// not invalidate it.
#[derive(Default, PartialEq, Eq, Debug)]
pub struct ScheduledJobIndex {
    pub(super) by_name: std::collections::HashMap<String, vfs::FileId>,
}

impl ScheduledJobIndex {
    pub fn lookup(&self, name: &str) -> Option<vfs::FileId> {
        self.by_name.get(&name.fold_lower()).copied()
    }
}

/// Build a config root's scheduled-job name lookup from its structure listing.
#[salsa::tracked(heap_size = heap_estimate::scheduled_job_index_heap, returns(ref))]
pub fn scheduled_job_index(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
) -> Arc<ScheduledJobIndex> {
    let _span = tracing::info_span!("scheduled_job_index").entered();

    let entries = listing.scheduled_jobs(db);
    let mut by_name = std::collections::HashMap::with_capacity(entries.len());
    for entry in entries.iter() {
        by_name.insert(entry.name.fold_lower(), entry.main);
    }
    Arc::new(ScheduledJobIndex { by_name })
}

/// Resolve a single scheduled job's metadata by name within one config root, at
/// per-scheduled-job Salsa granularity. The scheduled-job counterpart of
/// [`resolve_event_subscription`]; extension overlay across roots is composed by
/// callers (an extension replaces the job wholesale).
#[salsa::tracked(heap_size = heap_estimate::shared_scheduled_job_heap, returns(clone))]
pub fn resolve_scheduled_job(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
    name: String,
) -> Option<Arc<bsl_metadata::ScheduledJob>> {
    let _span = tracing::info_span!("resolve_scheduled_job").entered();

    let index = scheduled_job_index(db, listing);
    let main = index.lookup(&name)?;
    let file = ScheduledJobFile::new(db, main);
    let job = parse_scheduled_job_query(db, file)?;
    warn_on_stem_name_divergence("ScheduledJob", &name, job.name());
    Some(job)
}

#[salsa::interned(debug, heap_size = stdx::heap::zero)]
pub struct RoleFiles<'db> {
    #[returns(copy)]
    pub main: vfs::FileId,
    #[returns(copy)]
    pub rights: Option<vfs::FileId>,
}

#[salsa::tracked(eviction(policy = sieve, capacity = 8192), heap_size = heap_estimate::role_heap, returns(clone))]
pub fn parse_role_query(
    db: &dyn base_db::SourceDatabase,
    files: RoleFiles<'_>,
) -> Option<Arc<bsl_metadata::Role>> {
    let _span = tracing::info_span!("parse_role").entered();

    let main_text = db.file_text_ref(files.main(db));
    let rights_text = files.rights(db).map(|fid| db.file_text_ref(fid));
    bsl_metadata::parse_role_from_texts(main_text, rights_text.map(|t| &**t)).map(Arc::new)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RoleFileIds {
    pub main: vfs::FileId,
    pub rights: Option<vfs::FileId>,
}

#[derive(Default, PartialEq, Eq, Debug)]
pub struct RoleIndex {
    pub(super) by_name: std::collections::HashMap<String, RoleFileIds>,
}

impl RoleIndex {
    pub fn lookup(&self, name: &str) -> Option<RoleFileIds> {
        self.by_name.get(&name.fold_lower()).copied()
    }
}

#[salsa::tracked(heap_size = heap_estimate::role_index_heap, returns(ref))]
pub fn role_index(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
) -> Arc<RoleIndex> {
    let _span = tracing::info_span!("role_index").entered();

    let entries = listing.roles(db);
    let mut by_name = std::collections::HashMap::with_capacity(entries.len());
    for entry in entries.iter() {
        by_name.insert(
            entry.name.fold_lower(),
            RoleFileIds { main: entry.main, rights: entry.rights },
        );
    }
    Arc::new(RoleIndex { by_name })
}

#[salsa::tracked(heap_size = heap_estimate::shared_role_heap, returns(clone))]
pub fn resolve_role(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
    name: String,
) -> Option<Arc<bsl_metadata::Role>> {
    let _span = tracing::info_span!("resolve_role").entered();

    let index = role_index(db, listing);
    let ids = index.lookup(&name)?;
    let files = RoleFiles::new(db, ids.main, ids.rights);
    let role = parse_role_query(db, files)?;
    warn_on_stem_name_divergence("Role", &name, role.name());
    Some(role)
}

/// The main XML file of a single subsystem, interned so
/// [`parse_subsystem_query`] keys on the file identity; its content revision
/// drives invalidation, so editing one subsystem re-parses only it. The
/// subsystem counterpart of [`ScheduledJobFile`].
#[salsa::interned(debug, heap_size = stdx::heap::zero)]
pub struct SubsystemFile<'db> {
    #[returns(copy)]
    pub main: vfs::FileId,
}

/// Parse one subsystem from its main XML, read through the versioned VFS. The
/// subsystem counterpart of [`parse_scheduled_job_query`]; backdates on
/// unchanged metadata.
#[salsa::tracked(eviction(policy = sieve, capacity = 8192), heap_size = heap_estimate::subsystem_heap, returns(clone))]
pub fn parse_subsystem_query(
    db: &dyn base_db::SourceDatabase,
    file: SubsystemFile<'_>,
) -> Option<Arc<bsl_metadata::Subsystem>> {
    let _span = tracing::info_span!("parse_subsystem").entered();

    let main_text = db.file_text_ref(file.main(db));
    let mut subsystem = bsl_metadata::parse_subsystem_from_text(main_text)?;
    if let Some(source) = db.try_source_root_input(base_db::METADATA_SOURCE_ROOT) {
        if let Some(path) = source.root(db).file_set().path_for_file(&file.main(db)) {
            if let Some(input) = WorkspaceConfigsInput::try_get(db) {
                let snapshot = input.snapshot(db);
                if let Some(root) =
                    subsystem_lookup::owning_root_for_path(&snapshot, path.as_path())
                {
                    subsystem.set_source_identity(root, path.as_path());
                }
            }
        }
    }
    Some(Arc::new(subsystem))
}

/// A config root's subsystem lookup, derived from its [`MetadataListingInput`]'s
/// `subsystems` field. Tracked on that field alone, so a content edit leaves it
/// memoised and unrelated MDO structure changes do not invalidate it. The
/// subsystem counterpart of [`ScheduledJobIndex`].
#[derive(Default, PartialEq, Eq, Debug)]
pub struct SubsystemIndex {
    pub(super) by_name: std::collections::HashMap<String, vfs::FileId>,
}

impl SubsystemIndex {
    pub fn lookup(&self, name: &str) -> Option<vfs::FileId> {
        self.by_name.get(&name.fold_lower()).copied()
    }
}

/// Build a config root's subsystem name lookup from its structure listing.
#[salsa::tracked(heap_size = heap_estimate::subsystem_index_heap, returns(ref))]
pub fn subsystem_index(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
) -> Arc<SubsystemIndex> {
    let _span = tracing::info_span!("subsystem_index").entered();

    let entries = listing.subsystems(db);
    let mut by_name = std::collections::HashMap::with_capacity(entries.len());
    for entry in entries.iter() {
        by_name.insert(entry.name.fold_lower(), entry.main);
    }
    Arc::new(SubsystemIndex { by_name })
}

/// Resolve a single subsystem's metadata by name within one config root, at
/// per-subsystem Salsa granularity. The subsystem counterpart of
/// [`resolve_scheduled_job`]; extension overlay across roots is composed by
/// callers (an extension adds to a same-name base via
/// [`bsl_metadata::Subsystem::merge_from`]).
#[salsa::tracked(heap_size = heap_estimate::shared_subsystem_heap, returns(clone))]
pub fn resolve_subsystem(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
    name: String,
) -> Option<Arc<bsl_metadata::Subsystem>> {
    let _span = tracing::info_span!("resolve_subsystem").entered();

    let index = subsystem_index(db, listing);
    let main = index.lookup(&name)?;
    let file = SubsystemFile::new(db, main);
    let subsystem = parse_subsystem_query(db, file)?;
    warn_on_stem_name_divergence("Subsystem", &name, subsystem.name());
    Some(subsystem)
}
