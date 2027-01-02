use std::path::{Path, PathBuf};
use std::sync::Arc;

use base_db::SourceDatabase as _;
use intern::NormName;
use rustc_hash::FxHashMap;
use stdx::case::CaseExt;

use super::{heap_estimate, inspection_origin, SnapshotDirTree};

/// The composing files of a single metadata object: the main `<Name>.xml` and an
/// optional `Ext/Predefined.xml`, plus the kind that selects the parser. Interned
/// so [`parse_mdo_query`] keys on the file identities; the per-file content
/// revisions drive invalidation, so editing one MDO's XML re-parses only it.
///
/// `listing` is the config root the object belongs to: its common attributes add fields to
/// the object, so the parse attaches them and the object is held once, already complete.
#[salsa::interned(debug, heap_size = stdx::heap::zero)]
pub struct MdoFiles<'db> {
    #[returns(copy)]
    pub mdo_type: bsl_metadata::MdoType,
    #[returns(copy)]
    pub main: vfs::FileId,
    #[returns(copy)]
    pub predefined: Option<vfs::FileId>,
    #[returns(copy)]
    pub listing: MetadataListingInput,
}

/// Whether a loose-XML metadata object's discovery key (its file stem) disagrees
/// with the `<Name>` parsed from the file, compared case-insensitively (BSL names
/// fold). Discovery keys these substrates by stem for structure-only invalidation;
/// the 1C designer keeps stem == `<Name>` (a rename touches both), so a divergence
/// only arises in hand-built or non-standard dumps.
pub(super) fn stem_name_diverges(stem_key: &str, xml_name: &str) -> bool {
    stem_key.fold_lower() != xml_name.fold_lower()
}

/// Surface a stem-vs-`<Name>` divergence for a loose-XML metadata object as a
/// `warn`. Bootstrapped `resolve_*`/enumeration keys by the file stem while the
/// whole-config `find_*` keys by the parsed `<Name>`, so a divergence makes the two
/// paths disagree silently (a `<Name>` lookup misses the stem index; enumeration
/// reports the stem, not the `<Name>`). This is observability only — the resolve
/// still keys by stem. `stem_key` is the lookup key that matched the stem index.
pub(super) fn warn_on_stem_name_divergence(kind: &str, stem_key: &str, xml_name: &str) {
    if stem_name_diverges(stem_key, xml_name) {
        tracing::warn!(
            kind,
            stem_key,
            xml_name,
            "metadata file stem disagrees with its <Name>; bootstrapped resolve keys by \
             stem and diverges from the whole-config <Name> lookup"
        );
    }
}

/// Parse one metadata object from its composing files, read through the versioned
/// VFS (`file_text`). Memoised per MDO and backdated on an unchanged object, so a
/// reload re-parses only the files that actually changed and only that object's
/// consumers are invalidated.
#[salsa::tracked(lru = 512, heap_size = heap_estimate::mdo_heap, returns(clone))]
pub fn parse_mdo_query<'db>(
    db: &'db dyn base_db::SourceDatabase,
    files: MdoFiles<'db>,
) -> Option<Arc<bsl_metadata::MetadataObject>> {
    let _span = tracing::info_span!("parse_mdo").entered();

    let main_text = db.file_text_ref(files.main(db));
    let predefined_text = files.predefined(db).map(|fid| db.file_text_ref(fid));

    let mut object = bsl_metadata::parse_metadata_object_from_texts(
        files.mdo_type(db),
        main_text,
        predefined_text.map(|t| &**t),
    )?;
    object.read_properties.set_source_origin(&inspection_origin(db, files.main(db)));
    if object.mdo_type == bsl_metadata::MdoType::ExchangePlan {
        if let Some(source) = db.try_source_root_input(base_db::METADATA_SOURCE_ROOT) {
            let path = source.root(db).file_set().path_for_file(&files.main(db));
            if let Some(main) = path
                .map(|path| path.as_path())
                .filter(|main| bsl_conventions::has_extension(main, bsl_conventions::XML_EXTENSION))
            {
                let candidate = main
                    .with_extension("")
                    .join(bsl_conventions::ConventionalName::Ext.canonical())
                    .join(bsl_conventions::ConventionalName::ContentXml.canonical())
                    .to_string_lossy()
                    .into_owned();
                if let Some(id) = base_db::resolve_vfs_path_ci_query(
                    db,
                    source,
                    candidate,
                    &[
                        bsl_conventions::SegmentMatch::Exact,
                        bsl_conventions::SegmentMatch::Ci,
                        bsl_conventions::SegmentMatch::Ci,
                    ],
                ) {
                    object.read_properties.exchange_plan_content =
                        bsl_metadata::source_content::parse_exchange_plan_content(
                            db.file_text_ref(id),
                        );
                    object.read_properties.exchange_plan_content_complete =
                        object.read_properties.exchange_plan_content.is_some();
                }
            }
        }
    }
    let applied =
        common_attribute_set(db, files.listing(db)).for_object(object.mdo_type, &object.name);
    if !applied.is_empty() {
        object.set_common_attributes(applied);
    }
    Some(Arc::new(object))
}

/// Semantic counterpart of [`parse_mdo_query`]: omits inspection-only
/// `ObjectReadProperties` (member synonyms, choice trees, fill values, property origins,
/// exchange-plan content, predefined accounts) so hot type-inference, SDBL, and
/// diagnostics sweeps do not pin hundreds of MiB of inspection payloads.
#[salsa::tracked(eviction(policy = sieve, capacity = 8192), heap_size = heap_estimate::mdo_heap, returns(clone))]
pub fn parse_mdo_semantic_query<'db>(
    db: &'db dyn base_db::SourceDatabase,
    files: MdoFiles<'db>,
) -> Option<Arc<bsl_metadata::MetadataObject>> {
    let _span = tracing::info_span!("parse_mdo_semantic").entered();

    let main_text = db.file_text_ref(files.main(db));
    let predefined_text = files.predefined(db).map(|fid| db.file_text_ref(fid));

    let mut object = bsl_metadata::parse_metadata_object_from_texts_semantic(
        files.mdo_type(db),
        main_text,
        predefined_text.map(|t| &**t),
    )?;
    let applied =
        common_attribute_set(db, files.listing(db)).for_object(object.mdo_type, &object.name);
    if !applied.is_empty() {
        object.set_common_attributes(applied);
    }
    Some(Arc::new(object))
}

#[salsa::interned(debug,heap_size = stdx::heap::zero)]
pub struct ReadObjectFile<'db> {
    #[returns(copy)]
    pub kind: bsl_metadata::read_object::ReadObjectKind,
    #[returns(copy)]
    pub main: vfs::FileId,
}

#[salsa::tracked(lru=8192,heap_size=heap_estimate::read_object_heap,returns(clone))]
pub fn parse_read_object_query(
    db: &dyn base_db::SourceDatabase,
    file: ReadObjectFile<'_>,
) -> Option<Arc<bsl_metadata::read_object::ReadObject>> {
    if db.file_is_unread(file.main(db)) {
        return None;
    }
    bsl_metadata::read_object::ReadObject::from_xml(db.file_text_ref(file.main(db)), file.kind(db))
        .ok()
        .map(Arc::new)
}

pub(super) fn active_root_format_in_metadata_source(
    db: &dyn base_db::SourceDatabase,
    source: base_db::SourceRootInput,
    root: &Path,
) -> bsl_metadata::SourceFormat {
    bsl_metadata::source_layout::header_candidates_with_format(root)
        .into_iter()
        .find_map(|(fmt, cand, modes)| {
            base_db::resolve_vfs_path_ci_query(
                db,
                source,
                cand.to_string_lossy().into_owned(),
                modes,
            )
            .map(|_| fmt)
        })
        .unwrap_or(bsl_metadata::SourceFormat::Designer)
}

pub(crate) fn active_file_in_root(
    source_root: &base_db::SourceRoot,
    path: &Path,
) -> Option<vfs::FileId> {
    source_root
        .file_set()
        .file_for_path(&vfs::VfsPath::new(path.to_path_buf()))
        .copied()
        .filter(|&id| !source_root.is_detached(id))
}

pub(super) fn resolve_metadata_file_in_root(
    db: &crate::RootDatabaseImpl,
    source: base_db::SourceRootInput,
    exact_path: PathBuf,
    fallback: impl FnOnce(&dyn bsl_conventions::DirTree) -> Option<PathBuf>,
) -> Option<vfs::FileId> {
    let source_root = source.root(db);
    if let Some(id) = active_file_in_root(source_root, &exact_path) {
        return Some(id);
    }
    let index = db.metadata_dir_index(source);
    let tree = SnapshotDirTree { source_root, index: &index, follow_symlink_aliases: false };
    let path = fallback(&tree)?;
    tree.active_file(&path)
}

/// `name` comes from a request rather than from a stored path, so its letter case is free,
/// as in the name indexes the other kinds are looked up in.
pub fn resolve_read_object_in_root(
    db: &crate::RootDatabaseImpl,
    root: &str,
    kind: bsl_metadata::read_object::ReadObjectKind,
    name: &str,
) -> Option<Arc<bsl_metadata::read_object::ReadObject>> {
    if name.is_empty() || name.contains(['/', '\\', '.']) {
        return None;
    }
    let source = db.try_source_root_input(base_db::METADATA_SOURCE_ROOT)?;
    let root_path = Path::new(root);
    let active_format = active_root_format_in_metadata_source(db, source, root_path);
    let exact = bsl_metadata::source_layout::read_object_candidate(
        root_path,
        active_format,
        kind.collection(),
        name,
    );
    let main = resolve_metadata_file_in_root(db, source, exact, |tree| {
        bsl_metadata::source_layout::resolve_read_object_in(
            root_path,
            active_format,
            kind.collection(),
            name,
            tree,
        )
    })?;
    parse_read_object_query(db, ReadObjectFile::new(db, kind, main))
}

/// One discovered metadata object in a config root's *structure* listing: which
/// kind, its name, and the [`vfs::FileId`]s of its composing files. Carries no
/// parsed content — only identities — so the listing changes on add/remove/rename
/// of an MDO, never on a content edit within one.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct MdoEntry {
    pub kind: bsl_metadata::MdoType,
    pub name: String,
    pub main: vfs::FileId,
    pub predefined: Option<vfs::FileId>,
}

/// One discovered defined type in a config root's *structure* listing: its name
/// and the [`vfs::FileId`] of its main XML. Defined types are global (keyed by
/// name, no kind, no predefined sidecar), so they ride a separate field of the
/// listing rather than [`MdoEntry`].
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DefinedTypeEntry {
    pub name: String,
    pub main: vfs::FileId,
}

/// One discovered common module in a config root's *structure* listing: its name,
/// the [`vfs::FileId`] of its metadata XML, and the [`vfs::FileId`] of its
/// `Ext/Module.bsl` (the module source) when present. The module-file id backs the
/// reverse "which common module owns this `.bsl`" lookup ([`super::CommonModuleIndex`]'s
/// `by_module_file`); it is `None` for protected/binary modules with no source.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct CommonModuleEntry {
    pub name: String,
    pub main: vfs::FileId,
    pub module_file: Option<vfs::FileId>,
    /// The body's id when the body exists but could not be read. Kept beside
    /// `module_file` rather than inside it because the two answer different
    /// questions: `module_file` is "a body you can read", which every consumer of
    /// the back-link wants, while this one is "a body whose absence from the list
    /// above proves nothing" — the only thing that lets name resolution refuse to
    /// conclude a module has no API.
    pub unread_module_file: Option<vfs::FileId>,
}

/// One discovered event subscription in a config root's *structure* listing: its
/// name and the [`vfs::FileId`] of its main XML. Event subscriptions are global
/// flat metadata objects, keyed by name, so they ride a dedicated listing field.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct EventSubscriptionEntry {
    pub name: String,
    pub main: vfs::FileId,
}

/// One discovered scheduled job in a config root's *structure* listing: its name
/// and the [`vfs::FileId`] of its main XML (`ScheduledJobs/<Name>.xml`). Scheduled
/// jobs are global flat metadata objects, keyed by name, so they ride a dedicated
/// listing field — the scheduled-job counterpart of [`EventSubscriptionEntry`].
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ScheduledJobEntry {
    pub name: String,
    pub main: vfs::FileId,
}

/// One discovered role in a config root's *structure* listing: its name, main
/// XML (`Roles/<Name>.xml`), and optional rights sidecar
/// (`Roles/<Name>/Ext/Rights.xml`). Roles are flat metadata keyed by name, but
/// parsing needs both files when the sidecar exists.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RoleEntry {
    pub name: String,
    pub main: vfs::FileId,
    pub rights: Option<vfs::FileId>,
}

/// One discovered HTTP service in a config root's *structure* listing: its main
/// XML and optional module body (`HTTPServices/<Name>/Ext/Module.bsl`).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct HTTPServiceEntry {
    pub name: String,
    pub main: vfs::FileId,
    pub module_file: Option<vfs::FileId>,
}

/// One discovered Web service in a config root's *structure* listing: its main
/// XML and optional module body (`WebServices/<Name>/Ext/Module.bsl`).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct WebServiceEntry {
    pub name: String,
    pub main: vfs::FileId,
    pub module_file: Option<vfs::FileId>,
}

/// One discovered integration service in a config root's *structure* listing: its
/// main XML and optional module body (`IntegrationServices/<Name>/Ext/Module.bsl`).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct IntegrationServiceEntry {
    pub name: String,
    pub main: vfs::FileId,
    pub module_file: Option<vfs::FileId>,
}

/// One discovered subsystem in a config root's *structure* listing: its name and
/// the [`vfs::FileId`] of its main XML (`Subsystems/<Name>.xml`). Subsystems are
/// global flat metadata objects, keyed by name, so they ride a dedicated listing
/// field — the subsystem counterpart of [`ScheduledJobEntry`].
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SubsystemEntry {
    pub name: String,
    pub main: vfs::FileId,
}

/// One discovered common attribute in a config root's *structure* listing: its name and the
/// [`vfs::FileId`] of its XML (`CommonAttributes/<Name>.xml`). Common attributes are read as a
/// set per root ([`common_attribute_set`]) because each one may add a field to any object.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct CommonAttributeEntry {
    pub name: String,
    pub main: vfs::FileId,
}

/// One discovered document journal in a config root's *structure* listing: its name only.
/// The analyzer has no model of a journal's columns, so no file is tracked; the entry exists
/// to answer whether `ЖурналДокументов.<Имя>` names something.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DocumentJournalEntry {
    pub name: String,
}

/// One config root's discovered metadata listing, grouped for the database setter
/// while keeping each metadata family typed separately.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct MetadataListingData {
    pub entries: Vec<MdoEntry>,
    pub defined_types: Vec<DefinedTypeEntry>,
    pub common_modules: Vec<CommonModuleEntry>,
    pub event_subscriptions: Vec<EventSubscriptionEntry>,
    pub scheduled_jobs: Vec<ScheduledJobEntry>,
    pub roles: Vec<RoleEntry>,
    pub http_services: Vec<HTTPServiceEntry>,
    pub web_services: Vec<WebServiceEntry>,
    pub integration_services: Vec<IntegrationServiceEntry>,
    pub subsystems: Vec<SubsystemEntry>,
    pub common_attributes: Vec<CommonAttributeEntry>,
    pub document_journals: Vec<DocumentJournalEntry>,
    pub document_journals_incomplete: bool,
}

/// Storage-neutral handles to a prepared metadata listing. The values contain
/// stable `FileId`s and may be shared while each Salsa storage creates new input
/// IDs of its own.
#[derive(Clone, Default)]
pub struct MetadataListingSnapshot {
    pub entries: Arc<Vec<MdoEntry>>,
    pub defined_types: Arc<Vec<DefinedTypeEntry>>,
    pub common_modules: Arc<Vec<CommonModuleEntry>>,
    pub event_subscriptions: Arc<Vec<EventSubscriptionEntry>>,
    pub scheduled_jobs: Arc<Vec<ScheduledJobEntry>>,
    pub roles: Arc<Vec<RoleEntry>>,
    pub http_services: Arc<Vec<HTTPServiceEntry>>,
    pub web_services: Arc<Vec<WebServiceEntry>>,
    pub integration_services: Arc<Vec<IntegrationServiceEntry>>,
    pub subsystems: Arc<Vec<SubsystemEntry>>,
    pub common_attributes: Arc<Vec<CommonAttributeEntry>>,
    pub document_journals: Arc<Vec<DocumentJournalEntry>>,
    pub document_journals_incomplete: bool,
}

impl From<MetadataListingData> for MetadataListingSnapshot {
    fn from(data: MetadataListingData) -> Self {
        Self {
            entries: Arc::new(data.entries),
            defined_types: Arc::new(data.defined_types),
            common_modules: Arc::new(data.common_modules),
            event_subscriptions: Arc::new(data.event_subscriptions),
            scheduled_jobs: Arc::new(data.scheduled_jobs),
            roles: Arc::new(data.roles),
            http_services: Arc::new(data.http_services),
            web_services: Arc::new(data.web_services),
            integration_services: Arc::new(data.integration_services),
            subsystems: Arc::new(data.subsystems),
            common_attributes: Arc::new(data.common_attributes),
            document_journals: Arc::new(data.document_journals),
            document_journals_incomplete: data.document_journals_incomplete,
        }
    }
}

/// The per-config-root *structure* input: the MDOs and defined types that exist in
/// one config root (base config or one extension). Set out-of-query by the
/// bootstrap; re-set only when the directory structure changes. Keeping it per-root
/// means an extension's MDOs never collide with the base config's in
/// [`config_index`], and a structure change in one root does not invalidate
/// another. `entries` (MDOs + registers), `defined_types`, and `common_modules` are
/// separate fields, so a structure change to one family does not invalidate the
/// indexes derived from the others.
#[salsa::input(debug, heap_size = heap_estimate::metadata_listing_input_heap)]
pub struct MetadataListingInput {
    pub entries: Arc<Vec<MdoEntry>>,
    pub defined_types: Arc<Vec<DefinedTypeEntry>>,
    pub common_modules: Arc<Vec<CommonModuleEntry>>,
    pub event_subscriptions: Arc<Vec<EventSubscriptionEntry>>,
    pub scheduled_jobs: Arc<Vec<ScheduledJobEntry>>,
    pub roles: Arc<Vec<RoleEntry>>,
    pub http_services: Arc<Vec<HTTPServiceEntry>>,
    pub web_services: Arc<Vec<WebServiceEntry>>,
    pub integration_services: Arc<Vec<IntegrationServiceEntry>>,
    pub subsystems: Arc<Vec<SubsystemEntry>>,
    pub common_attributes: Arc<Vec<CommonAttributeEntry>>,
    pub document_journals: Arc<Vec<DocumentJournalEntry>>,
    pub document_journals_incomplete: bool,
}

/// The composing-file identities for one MDO, as held in a [`ConfigIndex`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MdoFileIds {
    pub main: vfs::FileId,
    pub predefined: Option<vfs::FileId>,
}

/// A config root's `(kind, lowercased-name) -> files` lookup, derived from its
/// [`MetadataListingInput`]. Built by [`config_index`]; depends only on the
/// structure input, so a content edit leaves it memoised.
#[derive(Default, PartialEq, Eq, Debug)]
pub struct ConfigIndex {
    pub(super) by_name: FxHashMap<(bsl_metadata::MdoType, NormName), MdoFileIds>,
    /// Registers keyed by name alone (no kind), for callers that know only the
    /// register name (e.g. a `Движения.<Register>` movement touch). A register
    /// name is unique within a config root, so this carries its kind alongside.
    pub(super) register_by_name: FxHashMap<NormName, (bsl_metadata::MdoType, MdoFileIds)>,
}

impl ConfigIndex {
    pub fn lookup(&self, kind: bsl_metadata::MdoType, name: &str) -> Option<MdoFileIds> {
        self.by_name.get(&(kind, NormName::intern(name))).copied()
    }

    pub fn lookup_register_by_name(
        &self,
        name: &str,
    ) -> Option<(bsl_metadata::MdoType, MdoFileIds)> {
        self.register_by_name.get(&NormName::intern(name)).copied()
    }

    pub fn len(&self) -> usize {
        self.by_name.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_name.is_empty()
    }
}

/// Build a config root's name lookup from its structure listing. Tracked on the
/// listing input alone, so it re-runs only on a structure change (add/remove/
/// rename), not on a content edit — those flow through [`parse_mdo_query`].
#[salsa::tracked(heap_size = heap_estimate::config_index_heap, returns(ref))]
pub fn config_index(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
) -> Arc<ConfigIndex> {
    let _span = tracing::info_span!("config_index").entered();

    let entries = listing.entries(db);
    let mut by_name: FxHashMap<_, _> =
        FxHashMap::with_capacity_and_hasher(entries.len(), Default::default());
    let mut register_by_name = FxHashMap::default();
    for entry in entries.iter() {
        let ids = MdoFileIds { main: entry.main, predefined: entry.predefined };
        by_name.insert((entry.kind, NormName::intern(&entry.name)), ids);
        if entry.kind.is_register() {
            register_by_name.insert(NormName::intern(&entry.name), (entry.kind, ids));
        }
    }
    Arc::new(ConfigIndex { by_name, register_by_name })
}

/// Whether one config root lists the document journal `name`: `Some(false)` only when that
/// root's list is complete; `None` when the list is incomplete and the name is absent. Reads
/// only the journals family, so a query that names a journal does not depend on any other part
/// of the listing.
pub fn listing_document_journal_exists(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
    name: &str,
) -> Option<bool> {
    if listing
        .document_journals(db)
        .iter()
        .any(|entry| stdx::case::eq_ignore_case(&entry.name, name))
    {
        Some(true)
    } else if *listing.document_journals_incomplete(db) {
        None
    } else {
        Some(false)
    }
}

/// Every common attribute of one config root, read through the versioned VFS. Depends on the
/// listing's `common_attributes` family and on the content of those files only, so editing an
/// object's XML leaves it memoised. A file that does not parse marks the set unreadable.
#[salsa::tracked(heap_size = heap_estimate::common_attribute_set_heap, returns(clone))]
pub fn common_attribute_set(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
) -> Arc<bsl_metadata::CommonAttributeSet> {
    let _span = tracing::info_span!("common_attribute_set").entered();

    let mut set = bsl_metadata::CommonAttributeSet::default();
    for entry in listing.common_attributes(db).iter() {
        let text = db.file_text_ref(entry.main);
        set.push_parsed(bsl_metadata::parse_common_attribute_from_text(text));
    }
    Arc::new(set)
}

/// Resolve a single metadata object within one config root, at per-MDO Salsa
/// granularity. Depends on [`config_index`] (structure) to map the name to its
/// files, then on [`parse_mdo_query`] (content) for that one MDO. A content edit
/// re-parses only the edited MDO and re-runs only this resolution for it; sibling
/// resolutions in the same root stay memoised. An add/remove re-runs
/// `config_index`, so an absent-name miss correctly invalidates when the MDO later
/// appears. Extension overlay across roots is composed by callers, not here.
#[salsa::tracked(heap_size = heap_estimate::shared_mdo_heap, returns(clone))]
pub fn resolve_metadata_object(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
    mdo_type: bsl_metadata::MdoType,
    name: String,
) -> Option<Arc<bsl_metadata::MetadataObject>> {
    let _span = tracing::info_span!("resolve_metadata_object").entered();

    let index = config_index(db, listing);
    let ids = index.lookup(mdo_type, &name)?;
    let files = MdoFiles::new(db, mdo_type, ids.main, ids.predefined, listing);
    let object = parse_mdo_query(db, files)?;
    warn_on_stem_name_divergence(mdo_type.english_name(), &name, &object.name);
    Some(object)
}

/// Semantic counterpart of [`resolve_metadata_object`]: uses [`parse_mdo_semantic_query`]
/// so hot analysis paths never parse or retain inspection-only `ObjectReadProperties`.
#[salsa::tracked(heap_size = heap_estimate::shared_mdo_heap, returns(clone))]
pub fn resolve_metadata_object_semantic(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
    mdo_type: bsl_metadata::MdoType,
    name: String,
) -> Option<Arc<bsl_metadata::MetadataObject>> {
    let _span = tracing::info_span!("resolve_metadata_object_semantic").entered();

    let index = config_index(db, listing);
    let ids = index.lookup(mdo_type, &name)?;
    let files = MdoFiles::new(db, mdo_type, ids.main, ids.predefined, listing);
    let object = parse_mdo_semantic_query(db, files)?;
    warn_on_stem_name_divergence(mdo_type.english_name(), &name, &object.name);
    Some(object)
}

/// Parse one register from its main XML, read through the versioned VFS. The
/// register counterpart of [`parse_mdo_query`]; keyed on the same interned
/// [`MdoFiles`] (registers have no predefined sidecar) but a separate tracked fn,
/// so a register and an object never share a memo. Backdates on an unchanged
/// register.
#[salsa::tracked(lru = 512, heap_size = heap_estimate::register_heap, returns(clone))]
pub fn parse_register_query(
    db: &dyn base_db::SourceDatabase,
    files: MdoFiles<'_>,
) -> Option<Arc<bsl_metadata::Register>> {
    let _span = tracing::info_span!("parse_register").entered();

    let main_text = db.file_text_ref(files.main(db));
    let mut register = bsl_metadata::parse_register_from_text(files.mdo_type(db), main_text)?;
    let mut properties = register.read_properties().clone();
    properties.set_source_origin(&inspection_origin(db, files.main(db)));
    register.set_read_properties(properties);
    let common = common_attribute_set(db, files.listing(db));
    let applied = common.for_object(register.mdo_type(), register.name());
    if !applied.is_empty() {
        register.set_common_attributes(applied);
    }
    Some(Arc::new(register))
}

/// Resolve a single register within one config root, the register counterpart of
/// [`resolve_metadata_object`]. Shares [`config_index`] (the listing carries
/// register entries too) but parses via [`parse_register_query`]. Extension
/// overlay across roots is composed by callers.
#[salsa::tracked(heap_size = heap_estimate::shared_register_heap, returns(clone))]
pub fn resolve_register(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
    mdo_type: bsl_metadata::MdoType,
    name: String,
) -> Option<Arc<bsl_metadata::Register>> {
    let _span = tracing::info_span!("resolve_register").entered();

    let index = config_index(db, listing);
    let ids = index.lookup(mdo_type, &name)?;
    let files = MdoFiles::new(db, mdo_type, ids.main, ids.predefined, listing);
    let register = parse_register_query(db, files)?;
    warn_on_stem_name_divergence(mdo_type.english_name(), &name, register.name());
    Some(register)
}

/// Resolve a register within one config root by NAME alone (its kind is unknown
/// to the caller — e.g. a `Движения.<Register>` movement touch). Shares
/// [`config_index`]'s name-only register map, then parses the one register via
/// [`parse_register_query`]. Same per-MDO granularity and absent-name
/// invalidation as [`resolve_register`]; extension overlay across roots is
/// composed by callers.
#[salsa::tracked(heap_size = heap_estimate::shared_register_heap, returns(clone))]
pub fn resolve_register_by_name(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
    name: String,
) -> Option<Arc<bsl_metadata::Register>> {
    let _span = tracing::info_span!("resolve_register_by_name").entered();

    let index = config_index(db, listing);
    let (kind, ids) = index.lookup_register_by_name(&name)?;
    let files = MdoFiles::new(db, kind, ids.main, ids.predefined, listing);
    let register = parse_register_query(db, files)?;
    warn_on_stem_name_divergence(kind.english_name(), &name, register.name());
    Some(register)
}

/// Semantic counterpart of [`parse_register_query`]: keeps `write_mode` for
/// [`bsl_metadata::Register::recorder_subordination`] while omitting inspection-only
/// `ObjectReadProperties`.
#[salsa::tracked(eviction(policy = sieve, capacity = 8192), heap_size = heap_estimate::register_heap, returns(clone))]
pub fn parse_register_semantic_query(
    db: &dyn base_db::SourceDatabase,
    files: MdoFiles<'_>,
) -> Option<Arc<bsl_metadata::Register>> {
    let _span = tracing::info_span!("parse_register_semantic").entered();

    let main_text = db.file_text_ref(files.main(db));
    let mut register =
        bsl_metadata::parse_register_from_text_semantic(files.mdo_type(db), main_text)?;
    let common = common_attribute_set(db, files.listing(db));
    let applied = common.for_object(register.mdo_type(), register.name());
    if !applied.is_empty() {
        register.set_common_attributes(applied);
    }
    Some(Arc::new(register))
}

#[salsa::tracked(heap_size = heap_estimate::shared_register_heap, returns(clone))]
pub fn resolve_register_semantic(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
    mdo_type: bsl_metadata::MdoType,
    name: String,
) -> Option<Arc<bsl_metadata::Register>> {
    let _span = tracing::info_span!("resolve_register_semantic").entered();

    let index = config_index(db, listing);
    let ids = index.lookup(mdo_type, &name)?;
    let files = MdoFiles::new(db, mdo_type, ids.main, ids.predefined, listing);
    let register = parse_register_semantic_query(db, files)?;
    warn_on_stem_name_divergence(mdo_type.english_name(), &name, register.name());
    Some(register)
}

#[salsa::tracked(heap_size = heap_estimate::shared_register_heap, returns(clone))]
pub fn resolve_register_by_name_semantic(
    db: &dyn base_db::SourceDatabase,
    listing: MetadataListingInput,
    name: String,
) -> Option<Arc<bsl_metadata::Register>> {
    let _span = tracing::info_span!("resolve_register_by_name_semantic").entered();

    let index = config_index(db, listing);
    let (kind, ids) = index.lookup_register_by_name(&name)?;
    let files = MdoFiles::new(db, kind, ids.main, ids.predefined, listing);
    let register = parse_register_semantic_query(db, files)?;
    warn_on_stem_name_divergence(kind.english_name(), &name, register.name());
    Some(register)
}
