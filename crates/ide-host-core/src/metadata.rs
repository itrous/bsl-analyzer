//! Metadata-substrate boot and incremental refresh, shared by every consumer.
//!
//! The metadata substrate is the per-MDO Salsa representation (`set_metadata_listing`
//! plus per-file revisions feeding `parse_mdo_query` / `resolve_metadata_object`). Building
//! and refreshing it is a *policy* about the analysis substrate, not about any one
//! frontend — so it lives here on [`AnalysisHost`], and the LSP server, MCP server, and
//! CLI drive it through the same code. Each frontend owns its own VFS and its own change
//! *trigger* (a push watcher, a pull drift-scan, or a one-shot batch load); only the
//! substrate-mutation policy is shared.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use base_db::{SourceDatabase, SourceRoot, METADATA_SOURCE_ROOT};
use bsl_conventions::DirTree;
use ide_db::metadata::{
    CommonAttributeEntry, CommonModuleEntry, DefinedTypeEntry, DocumentJournalEntry,
    EventSubscriptionEntry, HTTPServiceEntry, IntegrationServiceEntry, MdoEntry,
    MetadataListingData, RoleEntry, ScheduledJobEntry, SubsystemEntry, WebServiceEntry,
};
use vfs::{file_set::FileSet, FileId, Vfs, VfsPath};

use ide::RootDatabaseImpl;

use crate::AnalysisHost;

mod inspection_inputs;
mod owner_sources;

pub(crate) use inspection_inputs::is_ordinary_binary;

/// A lock-flavour-neutral handle to the consumer's VFS. The metadata policy does its
/// expensive discovery and disk reads *outside* this, then acquires a mutable [`Vfs`]
/// only for the short interning critical section. Keeping the lock type behind this
/// trait stops `ide-host-core` from imposing a lock flavour (the LSP uses
/// `parking_lot::RwLock`, the MCP server `tokio::sync::RwLock`) on its consumers.
pub trait VfsWrite {
    fn with_write<R>(&self, f: impl FnOnce(&mut Vfs) -> R) -> R;
}

struct RootStructureListing {
    root: String,
    data: MetadataListingData,
}

/// Canonical-root → walked-root aliases from a workspace config snapshot, so
/// gate checks on reads through canonical paths also see pauses covering the
/// configured symlink spelling.
fn root_walked_aliases(
    snapshot: &ide_db::metadata::WorkspaceConfigsSnapshot,
) -> Vec<(PathBuf, PathBuf)> {
    let mut aliases = Vec::new();
    for (index, (_, configured)) in snapshot.paths.iter().enumerate() {
        let Some(canonical) = snapshot.canonical_paths.get(index) else { continue };
        let walked = snapshot
            .walked_paths
            .get(index)
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(configured);
        for base in [canonical, configured] {
            if base != walked && !aliases.iter().any(|(root, _)| root == base) {
                aliases.push((base.clone(), walked.clone()));
            }
        }
    }
    for (_, owner) in &snapshot.external_owners {
        if let Some(root) = owner.compilation_root() {
            if root.path != root.canonical_path
                && !aliases.iter().any(|(base, _)| base == &root.canonical_path)
            {
                aliases.push((root.canonical_path.clone(), root.path.clone()));
            }
        }
    }
    aliases
}

fn walked_path_for(aliases: &[(PathBuf, PathBuf)], path: &Path) -> PathBuf {
    for (canonical, walked) in aliases {
        if let Ok(relative) = path.strip_prefix(canonical) {
            return if relative.as_os_str().is_empty() {
                walked.clone()
            } else {
                walked.join(relative)
            };
        }
    }
    path.to_path_buf()
}

/// Build the metadata substrate for every config root the database knows about.
/// `alloc_file_id` is idempotent, so it reuses the FileId already interned for a
/// watched path. Runs after the source root is initialised and re-runs on reload.
///
/// Free function over a raw database so a consumer that owns a bare
/// [`RootDatabaseImpl`] (the MCP diagnostics resident) can share the exact policy
/// [`AnalysisHost`] runs, without wrapping its db in an `AnalysisHost`.
pub fn bootstrap_metadata_substrate(db: &mut RootDatabaseImpl, vfs: &impl VfsWrite) {
    let _ = bootstrap_metadata_substrate_inner(db, vfs, false);
}

/// [`bootstrap_metadata_substrate`] that also returns the BLAKE3 digest of every composing
/// metadata file read during bootstrap together with paths whose read failed.
pub fn bootstrap_metadata_substrate_with_hashes(
    db: &mut RootDatabaseImpl,
    vfs: &impl VfsWrite,
) -> (HashMap<PathBuf, [u8; 32]>, HashSet<PathBuf>) {
    bootstrap_metadata_substrate_inner(db, vfs, true)
}

fn bootstrap_metadata_substrate_inner(
    db: &mut RootDatabaseImpl,
    vfs: &impl VfsWrite,
    collect_hashes: bool,
) -> (HashMap<PathBuf, [u8; 32]>, HashSet<PathBuf>) {
    let start = Instant::now();

    let alias_snapshot = db.workspace_configs_snapshot();
    let aliases = root_walked_aliases(&alias_snapshot);
    let _aliases = base_db::with_thread_path_aliases(aliases.clone());
    owner_sources::prepare(db, vfs, None);
    let snapshot = db.workspace_configs_snapshot();
    // Discovery reads through the user's exclusions, so nothing inside them is listed,
    // probed or registered.
    let tree = bsl_metadata::ScopedFs::new(&snapshot.source_exclusions);
    let prepared_roots = snapshot.prepared_roots();
    if prepared_roots.is_empty() {
        db.set_ordinary_form_fingerprints(std::sync::Arc::new(Vec::new()));
        return (HashMap::new(), HashSet::new());
    }

    // One config root's discovered (stat-only) structure, before any file is
    // read or interned.
    struct RootDiscovery {
        root_string: String,
        header: Option<PathBuf>,
        read_metadata: Vec<PathBuf>,
        mdos: Vec<bsl_metadata::DiscoveredMdo>,
        defined_types: Vec<bsl_metadata::DiscoveredDefinedType>,
        common_modules: Vec<bsl_metadata::DiscoveredCommonModule>,
        event_subscriptions: Vec<bsl_metadata::DiscoveredEventSubscription>,
        scheduled_jobs: Vec<bsl_metadata::DiscoveredScheduledJob>,
        roles: Vec<bsl_metadata::DiscoveredRole>,
        http_services: Vec<bsl_metadata::DiscoveredHTTPService>,
        web_services: Vec<bsl_metadata::DiscoveredWebService>,
        integration_services: Vec<bsl_metadata::DiscoveredIntegrationService>,
        subsystems: Vec<bsl_metadata::DiscoveredSubsystem>,
        common_attributes: Vec<bsl_metadata::DiscoveredCommonAttribute>,
        document_journals: Vec<String>,
        document_journals_incomplete: bool,
    }

    // Discover every root's structure WITHOUT the vfs lock — discovery walks
    // and stats the filesystem but never touches the vfs.
    let discovery_start = Instant::now();
    let discoveries: Vec<RootDiscovery> = prepared_roots
        .iter()
        .map(|(kind, root_path, _)| {
            let header = bsl_metadata::source_layout::configuration_descriptor_in(root_path, &tree)
                .map(|desc| desc.path);
            let document_journals_incomplete =
                !matches!(kind, ide_db::metadata::RootKind::External(_)) && header.is_none();
            let mut mdos = bsl_metadata::discover_metadata_structure(root_path, &tree);
            mdos.extend(bsl_metadata::discover_register_structure(root_path, &tree));
            let mut read_metadata =
                bsl_metadata::loader::discover_read_metadata_files(root_path, &tree);
            // An export root lists nothing by collection: its one object is
            // discovered by the kind the project established for the root, and
            // its Forms/Templates/Commands live directly under that object dir.
            if let ide_db::metadata::RootKind::External(external) = kind {
                let external_mdos =
                    bsl_metadata::discover_external_object_structure(root_path, &tree, *external);
                if let Some(obj) = &external_mdos {
                    if let Some(dir) = external_object_dir(&obj.main, &tree) {
                        read_metadata.extend(
                            bsl_metadata::inspection_sources::discover_object_dir(&dir, &tree),
                        );
                    }
                }
                mdos.extend(external_mdos);
            }
            RootDiscovery {
                root_string: root_path.to_string_lossy().to_string(),
                header,
                read_metadata,
                mdos,
                defined_types: bsl_metadata::discover_defined_type_structure(root_path, &tree),
                common_modules: bsl_metadata::discover_common_module_structure(root_path, &tree),
                event_subscriptions: bsl_metadata::discover_event_subscription_structure(
                    root_path, &tree,
                ),
                scheduled_jobs: bsl_metadata::discover_scheduled_job_structure(root_path, &tree),
                roles: bsl_metadata::discover_role_structure(root_path, &tree),
                http_services: bsl_metadata::discover_http_service_structure(root_path, &tree),
                web_services: bsl_metadata::discover_web_service_structure(root_path, &tree),
                integration_services: bsl_metadata::discover_integration_service_structure(
                    root_path, &tree,
                ),
                subsystems: bsl_metadata::discover_subsystem_structure(root_path, &tree),
                common_attributes: bsl_metadata::discover_common_attribute_structure(
                    root_path, &tree,
                ),
                document_journals: bsl_metadata::discover_document_journal_structure(
                    root_path, &tree,
                ),
                document_journals_incomplete,
            }
        })
        .collect();

    let discovery_elapsed = discovery_start.elapsed();

    // Gather every composing file that needs its content revision, then read
    // and hash them in parallel OFF the vfs lock. The text itself is not
    // retained — only `(path, revision)`. (`module_file` is BSL source owned by
    // root(0), read elsewhere — not hashed here.)
    let mut to_read: Vec<PathBuf> = Vec::new();
    for d in &discoveries {
        to_read.extend(d.header.iter().cloned());
        to_read.extend(d.read_metadata.iter().cloned());
        for m in &d.mdos {
            to_read.push(m.main.clone());
            if let Some(p) = &m.predefined {
                to_read.push(p.clone());
            }
        }
        to_read.extend(d.defined_types.iter().map(|t| t.main.clone()));
        to_read.extend(d.common_modules.iter().map(|c| c.main.clone()));
        to_read.extend(d.event_subscriptions.iter().map(|s| s.main.clone()));
        to_read.extend(d.scheduled_jobs.iter().map(|j| j.main.clone()));
        to_read.extend(d.http_services.iter().map(|s| s.main.clone()));
        to_read.extend(d.web_services.iter().map(|s| s.main.clone()));
        to_read.extend(d.integration_services.iter().map(|s| s.main.clone()));
        to_read.extend(d.subsystems.iter().map(|s| s.main.clone()));
        to_read.extend(d.common_attributes.iter().map(|a| a.main.clone()));
        for role in &d.roles {
            to_read.push(role.main.clone());
            if let Some(rights) = &role.rights {
                to_read.push(rights.clone());
            }
        }
    }
    let fingerprint_start = Instant::now();
    inspection_inputs::bootstrap_fingerprints(
        db,
        discoveries.iter().flat_map(|d| d.read_metadata.iter().cloned()),
    );
    let fingerprint_elapsed = fingerprint_start.elapsed();
    let revision_start = Instant::now();
    to_read.retain(|path| !inspection_inputs::is_binary(path));
    let bytes_read = std::sync::atomic::AtomicU64::new(0);
    let (revisions_by_path, unreadable_paths, failed_paths, applied_hashes) = {
        use rayon::prelude::*;
        let reads: Vec<(PathBuf, PathBuf)> = to_read
            .into_iter()
            .map(|path| {
                let walked = walked_path_for(&aliases, &path);
                (path, walked)
            })
            .collect();
        let mut readable = HashMap::new();
        let mut unreadable = HashSet::new();
        let mut failed = HashSet::new();
        let mut hashes = HashMap::new();
        let outcomes: Vec<_> = reads
            .into_par_iter()
            .map(|(path, walked)| {
                if collect_hashes {
                    let mut hasher = blake3::Hasher::new();
                    let res =
                        base_db::read_disk_revision_streaming_aliased(&path, &walked, |event| {
                            match event {
                                None => {
                                    hasher.reset();
                                }
                                Some(chunk) => {
                                    hasher.update(chunk);
                                }
                            }
                        });
                    match res {
                        Ok((base_db::DiskRevisionRead::Valid(rev), bytes)) => {
                            bytes_read
                                .fetch_add(bytes as u64, std::sync::atomic::Ordering::Relaxed);
                            (path, Ok(rev), Some(*hasher.finalize().as_bytes()))
                        }
                        Ok((base_db::DiskRevisionRead::InvalidUtf8, bytes)) => {
                            bytes_read
                                .fetch_add(bytes as u64, std::sync::atomic::Ordering::Relaxed);
                            (
                                path,
                                Err(std::io::Error::new(
                                    std::io::ErrorKind::InvalidData,
                                    "invalid UTF-8",
                                )),
                                Some(*hasher.finalize().as_bytes()),
                            )
                        }
                        Err(err) => (path, Err(err), None),
                    }
                } else {
                    let res =
                        base_db::read_disk_revision_aliased(&path, &walked).map(|(rev, bytes)| {
                            bytes_read
                                .fetch_add(bytes as u64, std::sync::atomic::Ordering::Relaxed);
                            rev
                        });
                    (path, res, None)
                }
            })
            .collect();
        for (path, res, hash) in outcomes {
            if let Some(hash) = hash {
                hashes.insert(path.clone(), hash);
            }
            match res {
                Ok(rev) => {
                    readable.insert(path, rev);
                }
                Err(err) => {
                    if collect_hashes {
                        failed.insert(path.clone());
                    }
                    if err.kind() != std::io::ErrorKind::NotFound {
                        unreadable.insert(path);
                    }
                }
            }
        }
        (readable, unreadable, failed, hashes)
    };

    let revision_elapsed = revision_start.elapsed();

    let mut metadata_file_set = FileSet::new();
    let mut revisions: Vec<(FileId, u64)> = Vec::new();
    let mut unreadable_file_ids: Vec<FileId> = Vec::new();
    let mut listings: Vec<RootStructureListing> = Vec::new();

    // Intern under a single short vfs write: allocate FileIds and grow the
    // metadata file set. This is the only lock-held work; the expensive reads
    // already happened above. A file whose read failed (vanished between
    // discovery and the read pass) is absent from `revisions_by_path`, so
    // `intern_metadata_file` returns `None` and the MDO is dropped.
    vfs.with_write(|vfs| {
        for d in discoveries {
            if let Some(header) = &d.header {
                intern_metadata_file(
                    vfs,
                    header,
                    &revisions_by_path,
                    &mut metadata_file_set,
                    &mut revisions,
                );
            }
            for file in &d.read_metadata {
                intern_metadata_file(
                    vfs,
                    file,
                    &revisions_by_path,
                    &mut metadata_file_set,
                    &mut revisions,
                );
            }
            let mut entries = Vec::with_capacity(d.mdos.len());
            for m in d.mdos {
                let Some(main) = intern_metadata_file(
                    vfs,
                    &m.main,
                    &revisions_by_path,
                    &mut metadata_file_set,
                    &mut revisions,
                ) else {
                    continue;
                };
                let predefined = m.predefined.as_ref().and_then(|p| {
                    intern_metadata_file(
                        vfs,
                        p,
                        &revisions_by_path,
                        &mut metadata_file_set,
                        &mut revisions,
                    )
                });
                entries.push(MdoEntry { kind: m.mdo_type, name: m.name, main, predefined });
            }
            let mut defined_types = Vec::new();
            for t in d.defined_types {
                let Some(main) = intern_metadata_file(
                    vfs,
                    &t.main,
                    &revisions_by_path,
                    &mut metadata_file_set,
                    &mut revisions,
                ) else {
                    continue;
                };
                defined_types.push(DefinedTypeEntry { name: t.name, main });
            }
            let mut common_modules = Vec::new();
            for c in d.common_modules {
                let Some(main) = intern_metadata_file(
                    vfs,
                    &c.main,
                    &revisions_by_path,
                    &mut metadata_file_set,
                    &mut revisions,
                ) else {
                    continue;
                };
                // The module's `Ext/Module.bsl` is BSL source owned by root(0),
                // not a metadata file — look up the analyzer's existing FileId for
                // it (bootstrap runs after the source root is interned) rather than
                // enrolling a duplicate. `None` when the path is absent or unloaded;
                // the reverse lookup then misses, which is correct.
                // Both outcomes are recorded: the readable id backs the ordinary
                // back-link, the unread one lets name resolution refuse to read the
                // shorter list as proof that a method is missing.
                let body = c.module_file.as_ref().map(|p| module_file_id(db, vfs, p, None));
                let module_file = match body {
                    Some(BodyRef::Readable(id)) => Some(id),
                    _ => None,
                };
                let unread_module_file = match body {
                    Some(BodyRef::Unread(id)) => Some(id),
                    _ => None,
                };
                common_modules.push(CommonModuleEntry {
                    name: c.name,
                    main,
                    module_file,
                    unread_module_file,
                });
            }
            let mut event_subscriptions = Vec::new();
            for s in d.event_subscriptions {
                let Some(main) = intern_metadata_file(
                    vfs,
                    &s.main,
                    &revisions_by_path,
                    &mut metadata_file_set,
                    &mut revisions,
                ) else {
                    continue;
                };
                event_subscriptions.push(EventSubscriptionEntry { name: s.name, main });
            }
            let mut scheduled_jobs = Vec::new();
            for j in d.scheduled_jobs {
                let Some(main) = intern_metadata_file(
                    vfs,
                    &j.main,
                    &revisions_by_path,
                    &mut metadata_file_set,
                    &mut revisions,
                ) else {
                    continue;
                };
                scheduled_jobs.push(ScheduledJobEntry { name: j.name, main });
            }
            let mut roles = Vec::new();
            for role in d.roles {
                let Some(main) = intern_metadata_file(
                    vfs,
                    &role.main,
                    &revisions_by_path,
                    &mut metadata_file_set,
                    &mut revisions,
                ) else {
                    continue;
                };
                let rights = role.rights.as_ref().and_then(|p| {
                    intern_metadata_file(
                        vfs,
                        p,
                        &revisions_by_path,
                        &mut metadata_file_set,
                        &mut revisions,
                    )
                });
                roles.push(RoleEntry { name: role.name, main, rights });
            }
            let mut http_services = Vec::new();
            for service in d.http_services {
                let Some(main) = intern_metadata_file(
                    vfs,
                    &service.main,
                    &revisions_by_path,
                    &mut metadata_file_set,
                    &mut revisions,
                ) else {
                    continue;
                };
                let module_file = service
                    .module_file
                    .as_ref()
                    .and_then(|p| module_file_id(db, vfs, p, None).readable());
                http_services.push(HTTPServiceEntry { name: service.name, main, module_file });
            }
            let mut web_services = Vec::new();
            for service in d.web_services {
                let Some(main) = intern_metadata_file(
                    vfs,
                    &service.main,
                    &revisions_by_path,
                    &mut metadata_file_set,
                    &mut revisions,
                ) else {
                    continue;
                };
                let module_file = service
                    .module_file
                    .as_ref()
                    .and_then(|p| module_file_id(db, vfs, p, None).readable());
                web_services.push(WebServiceEntry { name: service.name, main, module_file });
            }
            let mut integration_services = Vec::new();
            for service in d.integration_services {
                let Some(main) = intern_metadata_file(
                    vfs,
                    &service.main,
                    &revisions_by_path,
                    &mut metadata_file_set,
                    &mut revisions,
                ) else {
                    continue;
                };
                let module_file = service
                    .module_file
                    .as_ref()
                    .and_then(|p| module_file_id(db, vfs, p, None).readable());
                integration_services.push(IntegrationServiceEntry {
                    name: service.name,
                    main,
                    module_file,
                });
            }
            let mut subsystems = Vec::new();
            for subsystem in d.subsystems {
                let Some(main) = intern_metadata_file(
                    vfs,
                    &subsystem.main,
                    &revisions_by_path,
                    &mut metadata_file_set,
                    &mut revisions,
                ) else {
                    continue;
                };
                subsystems.push(SubsystemEntry { name: subsystem.name, main });
            }
            let mut common_attributes = Vec::new();
            for attribute in d.common_attributes {
                let Some(main) = intern_metadata_file(
                    vfs,
                    &attribute.main,
                    &revisions_by_path,
                    &mut metadata_file_set,
                    &mut revisions,
                ) else {
                    continue;
                };
                common_attributes.push(CommonAttributeEntry { name: attribute.name, main });
            }
            let document_journals =
                d.document_journals.into_iter().map(|name| DocumentJournalEntry { name }).collect();
            listings.push(RootStructureListing {
                root: d.root_string,
                data: MetadataListingData {
                    common_attributes,
                    document_journals,
                    document_journals_incomplete: d.document_journals_incomplete,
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
                },
            });
        }
        for path in &unreadable_paths {
            let vfs_path = VfsPath::new(path.clone());
            let file_id = vfs.alloc_file_id(vfs_path);
            metadata_file_set.insert(file_id, vfs.file_path(file_id).clone());
            unreadable_file_ids.push(file_id);
        }
    });

    let unique_files_read = revisions_by_path.len();
    drop(revisions_by_path);
    let mdo_count: usize = listings.iter().map(|listing| listing.data.entries.len()).sum();
    let file_count = revisions.len();

    let symlink_aliases =
        collect_metadata_symlink_aliases(&metadata_file_set, &db.ordinary_form_fingerprints());
    db.set_metadata_symlink_aliases(std::sync::Arc::new(symlink_aliases));
    db.set_source_root(METADATA_SOURCE_ROOT, SourceRoot::new_metadata(metadata_file_set));
    for (fid, _) in &revisions {
        db.set_file_source_root(*fid, METADATA_SOURCE_ROOT);
    }
    for (fid, revision) in &revisions {
        db.set_file_revision_from_disk(*fid, *revision);
    }
    for fid in &unreadable_file_ids {
        db.set_file_source_root(*fid, METADATA_SOURCE_ROOT);
        db.set_file_unreadable(*fid);
    }
    for listing in listings {
        db.set_metadata_listing(&listing.root, listing.data);
    }

    tracing::info!(
        mdo_count,
        file_count,
        unique_files_read,
        bytes_read = bytes_read.into_inner(),
        discovery_ms = discovery_elapsed.as_millis() as u64,
        fingerprint_ms = fingerprint_elapsed.as_millis() as u64,
        revisions_ms = revision_elapsed.as_millis() as u64,
        elapsed_ms = start.elapsed().as_millis() as u64,
        "bootstrapped metadata substrate",
    );
    (applied_hashes, failed_paths)
}

/// Incrementally refresh the metadata substrate for the config roots that own
/// any of `changed_paths` (a post-boot metadata batch: content edits, adds,
/// removes, renames). Re-discovers each affected root's structure (stat-only, no
/// content read), then:
/// - reads on disk **only** the changed or brand-new composing files, bumping
///   their revision so `parse_mdo_query` re-parses just those MDOs; unchanged
///   MDOs keep their revision and stay memoised;
/// - augments root(1) with any new composing files (removed files linger
///   harmlessly — nothing in a listing references them);
/// - re-sets a root's structure listing **only** when its entries actually
///   changed (add / remove / rename), so a pure content edit does not churn
///   `config_index`.
///
/// Vanished mains drop out of the re-discovered structure (and so out of the
/// listing), tombstoning them: `resolve_metadata_object` then returns `None`.
/// Runs after the boot bootstrap (root(1) already exists). Returns whether any
/// substrate input actually changed, so callers can gate a diagnostics refresh.
pub fn refresh_metadata_substrate(
    db: &mut RootDatabaseImpl,
    vfs: &impl VfsWrite,
    changed_paths: &[PathBuf],
) -> bool {
    if changed_paths.is_empty() {
        return false;
    }

    let alias_snapshot = db.workspace_configs_snapshot();
    let aliases = root_walked_aliases(&alias_snapshot);
    let _aliases = base_db::with_thread_path_aliases(aliases);
    let owner_sources_changed = owner_sources::prepare(db, vfs, Some(changed_paths));
    let snapshot = db.workspace_configs_snapshot();
    // Discovery reads through the user's exclusions, so nothing inside them is listed,
    // probed or registered.
    let tree = bsl_metadata::ScopedFs::new(&snapshot.source_exclusions);
    let existing_symlink_aliases = db.metadata_symlink_aliases();
    let expanded_changed =
        expand_changed_via_symlink_aliases(changed_paths, &existing_symlink_aliases);
    let effective_changed = expanded_changed.as_deref().unwrap_or(changed_paths);
    let prepared_roots = snapshot.prepared_roots();
    let mut affected: Vec<(PathBuf, ide_db::metadata::RootKind)> = Vec::new();
    for (kind, root, _) in &prepared_roots {
        if !affected.iter().any(|(r, _)| r == root)
            && effective_changed.iter().any(|p| p.starts_with(root))
        {
            affected.push((root.clone(), *kind));
        }
    }
    if affected.is_empty() {
        return owner_sources_changed;
    }

    refresh_metadata_roots(db, vfs, effective_changed, &affected, &tree, None, None)
        || owner_sources_changed
}

pub(crate) fn refresh_metadata_roots(
    db: &mut RootDatabaseImpl,
    vfs: &impl VfsWrite,
    changed_paths: &[PathBuf],
    affected: &[(PathBuf, ide_db::metadata::RootKind)],
    tree: &dyn DirTree,
    body_aliases: Option<&HashMap<PathBuf, PathBuf>>,
    prepared_binaries: Option<&HashSet<PathBuf>>,
) -> bool {
    let existing_symlink_aliases = db.metadata_symlink_aliases();
    let expanded_changed =
        expand_changed_via_symlink_aliases(changed_paths, &existing_symlink_aliases);
    let changed_paths = expanded_changed.as_deref().unwrap_or(changed_paths);
    let changed_set: HashSet<&Path> = changed_paths.iter().map(|p| p.as_path()).collect();
    let fingerprints_changed = inspection_inputs::refresh_fingerprints_for_roots(
        db,
        affected,
        tree,
        changed_paths,
        prepared_binaries,
    );

    let mut metadata_file_set = {
        let db = &*db;
        db.source_root_input(METADATA_SOURCE_ROOT).root(db).file_set().clone()
    };
    let files_before = metadata_file_set.len();

    let mut new_file_ids: Vec<FileId> = Vec::new();
    let mut unread_headers: Vec<FileId> = Vec::new();
    let mut read_structure_changed = false;
    let mut revisions: Vec<(FileId, u64)> = Vec::new();
    let mut listings: Vec<RootStructureListing> = Vec::new();

    // A worktree installed every composing revision through its own pinned
    // directory handles before discovery. Reopening here could observe a
    // second generation and would hash every changed XML twice.
    let is_prepared = db.disk_file_opener().is_some();
    let prepared: &RootDatabaseImpl = &*db;
    let all_roots: Vec<PathBuf> = db
        .workspace_configs_snapshot()
        .prepared_roots()
        .into_iter()
        .map(|(_, path, _)| path)
        .collect();
    let nearest_owner = |path: &Path| -> Option<&Path> {
        all_roots
            .iter()
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.components().count())
            .map(PathBuf::as_path)
    };

    // Resolve vanished files, directory replacements, and genuine format switches
    // OUTSIDE the VFS write lock in O(N * depth + M) without O(N*M) scans or O(N^2) FileSet::remove.
    let mut exact_vanished: HashSet<FileId> = HashSet::new();
    let mut dir_prefixes: HashSet<&Path> = HashSet::new();
    let mut descriptor_touched_roots: HashSet<PathBuf> = HashSet::new();
    let mut config_dir_touched_roots: HashSet<&Path> = HashSet::new();
    for path in changed_paths {
        if let Some((_, root)) = bsl_metadata::source_layout::descriptor_root_of(path) {
            descriptor_touched_roots.insert(root);
        }
        if path.file_name().and_then(|n| n.to_str()).and_then(bsl_conventions::conventional_of)
            == Some(bsl_conventions::ConventionalName::Configuration)
        {
            if let Some(parent) = path.parent() {
                config_dir_touched_roots.insert(parent);
            }
        }
        let exact_id = metadata_file_set.file_for_path(&VfsPath::new(path.clone())).copied();
        match tree.kind_of(path) {
            Some(bsl_conventions::EntryKind::File) => {
                // Not an enrolled file itself: it may have replaced a directory
                // that previously held enrolled metadata descendants.
                if exact_id.is_none() {
                    dir_prefixes.insert(path.as_path());
                }
            }
            _ => {
                // Absent, directory, or special entry: evict an enrolled file at
                // this exact path (including file->dir replacement) and treat as a
                // potential removed/replaced ancestor directory.
                if let Some(id) = exact_id {
                    exact_vanished.insert(id);
                }
                dir_prefixes.insert(path.as_path());
            }
        }
    }
    let mut refreshed_under_dirs: Vec<PathBuf> = Vec::new();
    if !dir_prefixes.is_empty() {
        for id in metadata_file_set.iter() {
            let Some(path) = metadata_file_set.path_for_file(&id).map(|p| p.as_path()) else {
                continue;
            };
            if path.ancestors().skip(1).any(|anc| dir_prefixes.contains(anc)) {
                if tree.kind_of(path) != Some(bsl_conventions::EntryKind::File) {
                    exact_vanished.insert(id);
                } else {
                    // Directory was replaced/recreated before events drained: force
                    // a disk revision check on surviving descendants too.
                    refreshed_under_dirs.push(path.to_path_buf());
                }
            }
        }
    }

    // Detect roots whose active storage format (Designer vs EDT vs none) actually
    // changed, comparing prior enrolled descriptor against the current disk marker.
    // An ordinary edit to Configuration.xml/Configuration.mdo keeps the same format
    // and never evicts or re-reads the rest of the root's metadata files.
    let enrolled_format = |root: &Path| -> Option<bsl_metadata::SourceFormat> {
        bsl_metadata::source_layout::header_candidates_with_format(root).into_iter().find_map(
            |(expected_fmt, cand, _)| {
                let present = metadata_file_set.file_for_path(&VfsPath::new(cand)).is_some()
                    || metadata_file_set.iter().any(|id| {
                        metadata_file_set.path_for_file(&id).is_some_and(|p| {
                            bsl_metadata::source_layout::descriptor_root_of(p.as_path())
                                .is_some_and(|(fmt, r)| r == root && fmt == expected_fmt)
                        })
                    });
                present.then_some(expected_fmt)
            },
        )
    };
    let format_switched_roots: HashSet<&Path> = if is_prepared {
        HashSet::new()
    } else {
        affected
            .iter()
            .map(|(root, _)| root.as_path())
            .filter(|root| {
                let marker_touched = descriptor_touched_roots.contains(*root)
                    || config_dir_touched_roots.contains(*root)
                    || root.ancestors().any(|anc| dir_prefixes.contains(anc));
                if !marker_touched {
                    return false;
                }
                let new_fmt = bsl_metadata::source_layout::configuration_descriptor_in(root, tree)
                    .map(|d| d.format);
                enrolled_format(root) != new_fmt
            })
            .collect()
    };

    // Evict vanished entries and entries belonging DIRECTLY (by nearest owner, never
    // nested child roots) to a format-switched root in a single O(N) FileSet rebuild.
    let mut marker_evicted: Vec<FileId> = Vec::new();
    if !exact_vanished.is_empty() || !format_switched_roots.is_empty() {
        let mut rebuilt = FileSet::new();
        for id in metadata_file_set.iter() {
            let Some(vfs_path) = metadata_file_set.path_for_file(&id) else {
                continue;
            };
            if exact_vanished.contains(&id) {
                read_structure_changed = true;
                unread_headers.push(id);
                continue;
            }
            if !format_switched_roots.is_empty()
                && nearest_owner(vfs_path.as_path())
                    .is_some_and(|owner| format_switched_roots.contains(owner))
            {
                read_structure_changed = true;
                marker_evicted.push(id);
                continue;
            }
            rebuilt.insert(id, vfs_path.clone());
        }
        metadata_file_set = rebuilt;
    }

    let mut effective_changed = changed_set;
    for path in &refreshed_under_dirs {
        effective_changed.insert(path.as_path());
    }
    let changed_set = effective_changed;

    vfs.with_write(|vfs| {
        for (root, kind) in affected {
            let mut read_files = bsl_metadata::loader::discover_read_metadata_files(root, tree);
            if let ide_db::metadata::RootKind::External(external) = kind {
                if let Some(obj) =
                    bsl_metadata::discover_external_object_structure(root, tree, *external)
                {
                    if let Some(dir) = external_object_dir(&obj.main, tree) {
                        read_files.extend(bsl_metadata::inspection_sources::discover_object_dir(
                            &dir, tree,
                        ));
                    }
                }
            }
            for path in read_files {
                if inspection_inputs::is_binary(&path)
                    || bsl_metadata::source_layout::is_binary_metadata_path(&path)
                {
                    continue;
                }
                enroll_refresh(
                    prepared,
                    vfs,
                    &path,
                    &changed_set,
                    &mut metadata_file_set,
                    &mut new_file_ids,
                    &mut revisions,
                    &mut unread_headers,
                );
            }
            let header = bsl_metadata::source_layout::configuration_descriptor_in(root, tree)
                .map(|desc| desc.path);
            let document_journals_incomplete =
                !matches!(kind, ide_db::metadata::RootKind::External(_)) && header.is_none();
            let marker_event_in_root = format_switched_roots.contains(root.as_path());
            if let Some(header) = header {
                let mut header_changed = changed_set.clone();
                if marker_event_in_root {
                    header_changed.insert(header.as_path());
                }
                if enroll_refresh(
                    prepared,
                    vfs,
                    &header,
                    &header_changed,
                    &mut metadata_file_set,
                    &mut new_file_ids,
                    &mut revisions,
                    &mut unread_headers,
                )
                .is_none()
                    && is_prepared
                {
                    if let Some(id) = vfs.file_id(&VfsPath::new(header)) {
                        unread_headers.push(id);
                    }
                }
            }
            let mut discovered = bsl_metadata::discover_metadata_structure(root, tree);
            discovered.extend(bsl_metadata::discover_register_structure(root, tree));
            if let ide_db::metadata::RootKind::External(external) = kind {
                discovered.extend(bsl_metadata::discover_external_object_structure(
                    root, tree, *external,
                ));
            }
            let mut entries = Vec::with_capacity(discovered.len());
            for d in discovered {
                let Some(main) = enroll_refresh(
                    prepared,
                    vfs,
                    &d.main,
                    &changed_set,
                    &mut metadata_file_set,
                    &mut new_file_ids,
                    &mut revisions,
                    &mut unread_headers,
                ) else {
                    continue;
                };
                let predefined = d.predefined.as_ref().and_then(|p| {
                    enroll_refresh(
                        prepared,
                        vfs,
                        p,
                        &changed_set,
                        &mut metadata_file_set,
                        &mut new_file_ids,
                        &mut revisions,
                        &mut unread_headers,
                    )
                });
                entries.push(MdoEntry { kind: d.mdo_type, name: d.name, main, predefined });
            }
            let mut defined_types = Vec::new();
            for d in bsl_metadata::discover_defined_type_structure(root, tree) {
                let Some(main) = enroll_refresh(
                    prepared,
                    vfs,
                    &d.main,
                    &changed_set,
                    &mut metadata_file_set,
                    &mut new_file_ids,
                    &mut revisions,
                    &mut unread_headers,
                ) else {
                    continue;
                };
                defined_types.push(DefinedTypeEntry { name: d.name, main });
            }
            let mut common_modules = Vec::new();
            for d in bsl_metadata::discover_common_module_structure(root, tree) {
                let Some(main) = enroll_refresh(
                    prepared,
                    vfs,
                    &d.main,
                    &changed_set,
                    &mut metadata_file_set,
                    &mut new_file_ids,
                    &mut revisions,
                    &mut unread_headers,
                ) else {
                    continue;
                };
                // The module's `Ext/Module.bsl` is BSL source owned by root(0),
                // not a metadata file — reuse the analyzer's existing FileId for
                // it rather than enrolling a duplicate (see `bootstrap_metadata_substrate`).
                // Both outcomes are recorded: the readable id backs the ordinary
                // back-link, the unread one lets name resolution refuse to read the
                // shorter list as proof that a method is missing.
                let body = d.module_file.as_ref().map(|p| module_file_id(db, vfs, p, body_aliases));
                let module_file = match body {
                    Some(BodyRef::Readable(id)) => Some(id),
                    _ => None,
                };
                let unread_module_file = match body {
                    Some(BodyRef::Unread(id)) => Some(id),
                    _ => None,
                };
                common_modules.push(CommonModuleEntry {
                    name: d.name,
                    main,
                    module_file,
                    unread_module_file,
                });
            }
            let mut event_subscriptions = Vec::new();
            for d in bsl_metadata::discover_event_subscription_structure(root, tree) {
                let Some(main) = enroll_refresh(
                    prepared,
                    vfs,
                    &d.main,
                    &changed_set,
                    &mut metadata_file_set,
                    &mut new_file_ids,
                    &mut revisions,
                    &mut unread_headers,
                ) else {
                    continue;
                };
                event_subscriptions.push(EventSubscriptionEntry { name: d.name, main });
            }
            let mut scheduled_jobs = Vec::new();
            for d in bsl_metadata::discover_scheduled_job_structure(root, tree) {
                let Some(main) = enroll_refresh(
                    prepared,
                    vfs,
                    &d.main,
                    &changed_set,
                    &mut metadata_file_set,
                    &mut new_file_ids,
                    &mut revisions,
                    &mut unread_headers,
                ) else {
                    continue;
                };
                scheduled_jobs.push(ScheduledJobEntry { name: d.name, main });
            }
            let mut roles = Vec::new();
            for d in bsl_metadata::discover_role_structure(root, tree) {
                let Some(main) = enroll_refresh(
                    prepared,
                    vfs,
                    &d.main,
                    &changed_set,
                    &mut metadata_file_set,
                    &mut new_file_ids,
                    &mut revisions,
                    &mut unread_headers,
                ) else {
                    continue;
                };
                let rights = d.rights.as_ref().and_then(|p| {
                    enroll_refresh(
                        prepared,
                        vfs,
                        p,
                        &changed_set,
                        &mut metadata_file_set,
                        &mut new_file_ids,
                        &mut revisions,
                        &mut unread_headers,
                    )
                });
                roles.push(RoleEntry { name: d.name, main, rights });
            }
            let mut http_services = Vec::new();
            for d in bsl_metadata::discover_http_service_structure(root, tree) {
                let Some(main) = enroll_refresh(
                    prepared,
                    vfs,
                    &d.main,
                    &changed_set,
                    &mut metadata_file_set,
                    &mut new_file_ids,
                    &mut revisions,
                    &mut unread_headers,
                ) else {
                    continue;
                };
                let module_file = d
                    .module_file
                    .as_ref()
                    .and_then(|p| module_file_id(db, vfs, p, body_aliases).readable());
                http_services.push(HTTPServiceEntry { name: d.name, main, module_file });
            }
            let mut web_services = Vec::new();
            for d in bsl_metadata::discover_web_service_structure(root, tree) {
                let Some(main) = enroll_refresh(
                    prepared,
                    vfs,
                    &d.main,
                    &changed_set,
                    &mut metadata_file_set,
                    &mut new_file_ids,
                    &mut revisions,
                    &mut unread_headers,
                ) else {
                    continue;
                };
                let module_file = d
                    .module_file
                    .as_ref()
                    .and_then(|p| module_file_id(db, vfs, p, body_aliases).readable());
                web_services.push(WebServiceEntry { name: d.name, main, module_file });
            }
            let mut integration_services = Vec::new();
            for d in bsl_metadata::discover_integration_service_structure(root, tree) {
                let Some(main) = enroll_refresh(
                    prepared,
                    vfs,
                    &d.main,
                    &changed_set,
                    &mut metadata_file_set,
                    &mut new_file_ids,
                    &mut revisions,
                    &mut unread_headers,
                ) else {
                    continue;
                };
                let module_file = d
                    .module_file
                    .as_ref()
                    .and_then(|p| module_file_id(db, vfs, p, body_aliases).readable());
                integration_services.push(IntegrationServiceEntry {
                    name: d.name,
                    main,
                    module_file,
                });
            }
            let mut subsystems = Vec::new();
            for d in bsl_metadata::discover_subsystem_structure(root, tree) {
                let Some(main) = enroll_refresh(
                    prepared,
                    vfs,
                    &d.main,
                    &changed_set,
                    &mut metadata_file_set,
                    &mut new_file_ids,
                    &mut revisions,
                    &mut unread_headers,
                ) else {
                    continue;
                };
                subsystems.push(SubsystemEntry { name: d.name, main });
            }
            let mut common_attributes = Vec::new();
            for d in bsl_metadata::discover_common_attribute_structure(root, tree) {
                let Some(main) = enroll_refresh(
                    prepared,
                    vfs,
                    &d.main,
                    &changed_set,
                    &mut metadata_file_set,
                    &mut new_file_ids,
                    &mut revisions,
                    &mut unread_headers,
                ) else {
                    continue;
                };
                common_attributes.push(CommonAttributeEntry { name: d.name, main });
            }
            let document_journals = bsl_metadata::discover_document_journal_structure(root, tree)
                .into_iter()
                .map(|name| DocumentJournalEntry { name })
                .collect();
            listings.push(RootStructureListing {
                root: root.to_string_lossy().to_string(),
                data: MetadataListingData {
                    common_attributes,
                    document_journals,
                    document_journals_incomplete,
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
                },
            });
        }
    });

    for id in marker_evicted {
        if metadata_file_set.path_for_file(&id).is_none() {
            unread_headers.push(id);
        }
    }

    let reread = revisions.len();
    let added = new_file_ids.len();

    let mut changed = fingerprints_changed;
    for id in unread_headers {
        db.set_file_unreadable(id);
        changed = true;
    }
    let file_set_changed = metadata_file_set.len() != files_before || read_structure_changed;
    let binaries = db.ordinary_form_fingerprints();
    if file_set_changed
        || fingerprints_changed
        || (!is_prepared
            && symlink_aliases_may_have_changed(
                &changed_set,
                &dir_prefixes,
                &metadata_file_set,
                &binaries,
                &existing_symlink_aliases,
                tree,
            ))
    {
        let new_aliases = collect_metadata_symlink_aliases(&metadata_file_set, &binaries);
        if *db.metadata_symlink_aliases() != new_aliases {
            db.set_metadata_symlink_aliases(std::sync::Arc::new(new_aliases));
            changed = true;
        }
    }
    if file_set_changed {
        db.set_source_root(METADATA_SOURCE_ROOT, SourceRoot::new_metadata(metadata_file_set));
        changed = true;
    }
    for fid in &new_file_ids {
        db.set_file_source_root(*fid, METADATA_SOURCE_ROOT);
    }
    for (fid, revision) in &revisions {
        db.set_file_revision_from_disk(*fid, *revision);
        changed = true;
    }
    for listing in listings {
        let data = &listing.data;
        let structure_changed = match db.metadata_listing(&listing.root) {
            Some(input) => {
                input.entries(db).as_ref() != &data.entries
                    || input.defined_types(db).as_ref() != &data.defined_types
                    || input.common_modules(db).as_ref() != &data.common_modules
                    || input.event_subscriptions(db).as_ref() != &data.event_subscriptions
                    || input.scheduled_jobs(db).as_ref() != &data.scheduled_jobs
                    || input.roles(db).as_ref() != &data.roles
                    || input.http_services(db).as_ref() != &data.http_services
                    || input.web_services(db).as_ref() != &data.web_services
                    || input.integration_services(db).as_ref() != &data.integration_services
                    || input.subsystems(db).as_ref() != &data.subsystems
                    || input.common_attributes(db).as_ref() != &data.common_attributes
                    || input.document_journals(db).as_ref() != &data.document_journals
                    || *input.document_journals_incomplete(db) != data.document_journals_incomplete
            }
            None => true,
        };
        if structure_changed {
            db.set_metadata_listing(&listing.root, listing.data);
            changed = true;
        }
    }

    tracing::debug!(
        roots = affected.len(),
        reread,
        added,
        changed,
        "refreshed metadata substrate incrementally",
    );
    changed
}

impl AnalysisHost {
    /// Build the metadata substrate for every config root the database knows about.
    /// Thin wrapper over the free [`bootstrap_metadata_substrate`]; the LSP and CLI
    /// drive the shared policy through this, supplying only their VFS.
    pub fn bootstrap_metadata_substrate(&mut self, vfs: &impl VfsWrite) {
        bootstrap_metadata_substrate(self.raw_database_mut(), vfs);
    }

    /// Incrementally refresh the metadata substrate for the config roots owning any
    /// of `changed_paths`. Thin wrapper over the free [`refresh_metadata_substrate`];
    /// returns whether any substrate input actually changed.
    pub fn refresh_metadata_substrate(
        &mut self,
        vfs: &impl VfsWrite,
        changed_paths: &[PathBuf],
    ) -> bool {
        refresh_metadata_substrate(self.raw_database_mut(), vfs, changed_paths)
    }
}

/// What the substrate found behind a module's declared body path.
///
/// Three outcomes, not two: a body can be absent, present and readable, or present
/// and unreadable. The last one used to be indistinguishable from the second and had
/// to be supplied as a side-channel set of paths; it is now a property of the file in
/// the database, asked by id.
enum BodyRef {
    Readable(FileId),
    Unread(FileId),
    Absent,
}

impl BodyRef {
    /// The id a consumer of the back-link may use — that is, one whose text stands
    /// for the module's API. An unread body deliberately answers `None`: handing its
    /// id to a module-level consumer would let it read an empty text and conclude
    /// the module has no API.
    fn readable(self) -> Option<FileId> {
        match self {
            BodyRef::Readable(id) => Some(id),
            BodyRef::Unread(_) | BodyRef::Absent => None,
        }
    }
}

/// Resolve a module's `Ext/Module.bsl` path to the FileId already interned for it,
/// so the metadata reverse index points at the consumer's own source id.
///
/// A consumer may seed its VFS with *canonicalised* file paths (the MCP resident
/// interns the `canonicalize`d paths its `.bsl` enumeration produced). The caller here
/// composes `root.join(relative)`, which does NOT resolve a symlink *inside* the tree
/// (e.g. a symlinked `CommonModules` directory). So a direct lookup can miss even
/// though the file is interned under its real path — retry once with the path
/// canonicalised. The syscall stays off the common case: it runs only on a miss, so
/// an already-canonical VFS (the LSP) never pays for it and its behaviour is unchanged.
///
/// Readability is asked of the database by id, so the spelling the caller composed and
/// the spelling the host interned no longer have to agree for the answer to be right.
fn module_file_id(
    db: &RootDatabaseImpl,
    vfs: &Vfs,
    path: &Path,
    body_aliases: Option<&HashMap<PathBuf, PathBuf>>,
) -> BodyRef {
    let interned = if let Some(aliases) = body_aliases {
        // Use the physical identity established by the guarded walk. Resolving a
        // live link again could join an already published body from another root.
        let path = aliases.get(path).map_or(path, PathBuf::as_path);
        db.source_root_input(base_db::BSL_SOURCE_ROOT)
            .root(db)
            .file_set()
            .file_for_path(&VfsPath::from(path))
            .copied()
    } else {
        match vfs.file_id(&VfsPath::new(path.to_path_buf())) {
            Some(id) => Some(id),
            None => {
                // A consumer may seed its VFS with canonicalised paths while the caller
                // here composes `root.join(relative)`, which does not resolve a symlink
                // inside the tree. Retry once resolved; the syscall runs only on a miss.
                path.canonicalize().ok().and_then(|c| vfs.file_id(&VfsPath::new(c)))
            }
        }
    };
    let Some(id) = interned else { return BodyRef::Absent };
    if db.file_is_unread(id) {
        BodyRef::Unread(id)
    } else {
        BodyRef::Readable(id)
    }
}

/// Intern a metadata composing file (already read and hashed in the parallel pass)
/// to a stable [`FileId`] and add it to the metadata file set, recording its
/// pre-computed content revision. Returns `None` when the file is absent from
/// `revisions_by_path` — it could not be read (discovered then vanished) — so the
/// caller drops it from the MDO. `alloc_file_id` is idempotent: an already-watched
/// path keeps its id. This runs under the vfs lock and does no I/O.
fn intern_metadata_file(
    vfs: &mut Vfs,
    path: &Path,
    revisions_by_path: &HashMap<PathBuf, u64>,
    file_set: &mut FileSet,
    revisions: &mut Vec<(FileId, u64)>,
) -> Option<FileId> {
    let revision = *revisions_by_path.get(path)?;
    let vfs_path = VfsPath::new(path.to_path_buf());
    let file_id = vfs.alloc_file_id(vfs_path);
    file_set.insert(file_id, vfs.file_path(file_id).clone());
    revisions.push((file_id, revision));
    Some(file_id)
}

/// Whether `path` is in the caller's `changed` set. The set may hold *canonicalised*
/// paths (a consumer that derives its change list from a `canonicalize`d disk scan),
/// while `path` is a discovery join (`root` + relative) that does NOT resolve a symlink
/// *inside* the tree. So on a direct miss, retry against the canonicalised path — else a
/// changed file under a symlinked subdirectory would keep its stale revision and never
/// re-parse. The syscall runs only on a miss, so an already-canonical caller (the LSP)
/// never pays it.
fn is_changed(changed: &HashSet<&Path>, path: &Path) -> bool {
    if changed.contains(path) {
        return true;
    }
    matches!(path.canonicalize(), Ok(canonical) if changed.contains(canonical.as_path()))
}

/// Enroll a composing file during an incremental refresh: intern it, ensure it is
/// in the metadata file set, and (re)read its revision only if it changed or is
/// brand-new — an unchanged, already-enrolled file keeps its boot revision and is
/// not read. A newly added file is recorded in `new_file_ids` so the caller maps
/// its source root. Returns `None` only when a changed/new file cannot be read
/// (vanished), so the caller drops that MDO.
#[allow(clippy::too_many_arguments, reason = "the refresh inputs plus the revisions it updates")]
fn enroll_refresh(
    db: &RootDatabaseImpl,
    vfs: &mut Vfs,
    path: &Path,
    changed: &HashSet<&Path>,
    file_set: &mut FileSet,
    new_file_ids: &mut Vec<FileId>,
    revisions: &mut Vec<(FileId, u64)>,
    unread_files: &mut Vec<FileId>,
) -> Option<FileId> {
    let vfs_path = VfsPath::new(path.to_path_buf());
    if db.disk_file_opener().is_some() {
        return file_set.file_for_path(&vfs_path).copied().filter(|id| !db.file_is_unread(*id));
    }
    let existing = file_set.file_for_path(&vfs_path).copied();
    let is_new = existing.is_none();

    if is_changed(changed, path) || is_new {
        match base_db::read_disk_revision(path) {
            Ok((revision, _)) => {
                let file_id = vfs.alloc_file_id(vfs_path);
                file_set.insert(file_id, vfs.file_path(file_id).clone());
                if is_new {
                    new_file_ids.push(file_id);
                }
                revisions.push((file_id, revision));
                Some(file_id)
            }
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                // Keep/enroll the unreadable file in `METADATA_SOURCE_ROOT` marked unread
                // so snapshot-only queries distinguish an unreadable file from an absent one.
                let file_id = vfs.alloc_file_id(vfs_path);
                file_set.insert(file_id, vfs.file_path(file_id).clone());
                if is_new {
                    new_file_ids.push(file_id);
                }
                unread_files.push(file_id);
                None
            }
            Err(_) => {
                if let Some(id) = existing.or_else(|| vfs.file_id(&vfs_path)) {
                    unread_files.push(id);
                }
                None
            }
        }
    } else {
        existing.filter(|id| !db.file_is_unread(*id))
    }
}

/// Capture `(canonical_path, logical_symlink_path)` pairs for symlinked directories and
/// metadata files at snapshot build/refresh time so frozen snapshots never consult live
/// symlinks on disk and physical-path edits/deletions still locate the enrolled logical path
/// even after the target disappears.
fn collect_metadata_symlink_aliases(
    file_set: &FileSet,
    binaries: &[ide_db::metadata::inspection::OrdinaryFormFingerprint],
) -> Vec<ide_db::metadata::inspection::MetadataSymlinkAlias> {
    let mut entries = HashSet::new();
    let mut collect_ancestors = |path: &Path| {
        let mut cur = Some(path);
        while let Some(entry) = cur {
            if !entries.insert(entry.to_path_buf()) {
                break;
            }
            cur = entry.parent();
        }
    };
    for id in file_set.iter() {
        if let Some(p) = file_set.path_for_file(&id).map(VfsPath::as_path) {
            collect_ancestors(p);
        }
    }
    for (p, _) in binaries {
        collect_ancestors(p);
    }
    let mut aliases = Vec::new();
    for entry in entries {
        if let Some(canon) = live_symlink_target(&entry) {
            aliases.push((canon, entry));
        }
    }
    sort_dedup_symlink_aliases(&mut aliases);
    aliases
}

pub(crate) fn sort_dedup_symlink_aliases(
    aliases: &mut Vec<ide_db::metadata::inspection::MetadataSymlinkAlias>,
) {
    aliases.sort_by(|a, b| {
        b.0.components()
            .count()
            .cmp(&a.0.components().count())
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.1.cmp(&b.1))
    });
    aliases.dedup();
}

fn live_symlink_target(path: &Path) -> Option<PathBuf> {
    if !std::fs::symlink_metadata(path).is_ok_and(|meta| is_link_metadata(&meta)) {
        return None;
    }
    path.canonicalize().ok().filter(|canon| canon != path)
}

/// Fast guard for refreshes whose enrolled file set did not change: probe only
/// ancestors of touched enrolled metadata files/binaries (including survivors under
/// `dir_prefixes`) and previously recorded aliases instead of `lstat`ing every
/// metadata file or touching excluded directories.
fn symlink_aliases_may_have_changed<'a>(
    changed_set: &HashSet<&'a Path>,
    dir_prefixes: &HashSet<&'a Path>,
    metadata_file_set: &FileSet,
    binaries: &'a [ide_db::metadata::inspection::OrdinaryFormFingerprint],
    existing: &[ide_db::metadata::inspection::MetadataSymlinkAlias],
    tree: &dyn DirTree,
) -> bool {
    let existing_by_logical: HashMap<&Path, &Path> =
        existing.iter().map(|(canon, logical)| (logical.as_path(), canon.as_path())).collect();
    let mut checked: HashSet<&'a Path> = HashSet::new();
    let mut probe_ancestors = |path: &'a Path| -> bool {
        for entry in path.ancestors() {
            if !checked.insert(entry) {
                break;
            }
            let expected = existing_by_logical.get(entry).copied();
            if live_symlink_target(entry).as_deref() != expected {
                return true;
            }
        }
        false
    };
    for &path in changed_set {
        if metadata_file_set.file_for_path(&VfsPath::new(path.to_path_buf())).is_some()
            && probe_ancestors(path)
        {
            return true;
        }
    }
    for &dir in dir_prefixes {
        if !tree.is_excluded(dir) && probe_ancestors(dir) {
            return true;
        }
    }
    for (path, _) in binaries {
        let touched = changed_set.contains(path.as_path())
            || (!dir_prefixes.is_empty()
                && path.ancestors().skip(1).any(|anc| dir_prefixes.contains(anc)));
        if touched && probe_ancestors(path) {
            return true;
        }
    }
    for (canon, logical) in existing {
        if checked.contains(logical.as_path()) {
            continue;
        }
        if live_symlink_target(logical).as_deref() != Some(canon.as_path()) {
            return true;
        }
    }
    false
}

fn is_link_metadata(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // NTFS directory junctions are reparse points that `FileType::is_symlink` does not report.
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.is_dir() && (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Expand `changed_paths` with their logical symlinked spellings using previously
/// captured `aliases`, so deleting or touching a file via its physical canonical path
/// evicts/refreshes the logical entry in `METADATA_SOURCE_ROOT`.
fn expand_changed_via_symlink_aliases(
    changed_paths: &[PathBuf],
    aliases: &[ide_db::metadata::inspection::MetadataSymlinkAlias],
) -> Option<Vec<PathBuf>> {
    if aliases.is_empty() || changed_paths.is_empty() {
        return None;
    }
    let mut by_canon: HashMap<&Path, Vec<&Path>> = HashMap::new();
    for (canon, logical) in aliases {
        by_canon.entry(canon.as_path()).or_default().push(logical.as_path());
    }
    let mut expanded: Option<Vec<PathBuf>> = None;
    for path in changed_paths {
        for ancestor in path.ancestors() {
            let Some(logicals) = by_canon.get(ancestor) else { continue };
            let rel = path.strip_prefix(ancestor).expect("ancestor is a prefix of path");
            for logical in logicals {
                let mapped = if rel.as_os_str().is_empty() {
                    logical.to_path_buf()
                } else {
                    logical.join(rel)
                };
                expanded.get_or_insert_with(|| changed_paths.to_vec()).push(mapped);
            }
        }
    }
    expanded
}

pub(super) fn external_object_dir(
    main: &Path,
    tree: &dyn bsl_conventions::DirTree,
) -> Option<PathBuf> {
    if bsl_conventions::has_extension(main, bsl_conventions::MDO_EXTENSION) {
        main.parent().map(Path::to_path_buf)
    } else if let (Some(parent), Some(stem)) =
        (main.parent(), main.file_stem().and_then(|s| s.to_str()))
    {
        bsl_conventions::find_stored_child_exact_in(tree, parent, stem)
            .or_else(|| Some(main.with_extension("")))
    } else {
        Some(main.with_extension(""))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::Arc;

    use ide_db::metadata::resolve_metadata_object;

    /// A caller-owned VFS for tests: a single-threaded `RefCell` is enough since the
    /// host's metadata policy acquires the write only for the interning critical
    /// section and never holds it across a yield.
    struct TestVfs(RefCell<Vfs>);
    impl VfsWrite for TestVfs {
        fn with_write<R>(&self, f: impl FnOnce(&mut Vfs) -> R) -> R {
            f(&mut self.0.borrow_mut())
        }
    }

    fn catalog_xml(name: &str, uuid: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Catalog uuid="{uuid}">
        <Properties><Name>{name}</Name><CodeLength>9</CodeLength></Properties>
    </Catalog>
</MetaDataObject>"#
        )
    }

    #[test]
    fn configuration_header_uses_prepared_inputs_in_empty_roots_and_invalidates_per_root() {
        use crate::workspace::{EditorView, WorkspaceSnapshot};
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().join("base");
        let other = dir.path().join("other");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let header = |name: &str, compatibility: &str, modality: &str| {
            format!("<MetaDataObject><Configuration><Properties><Name>{name}</Name><CompatibilityMode>{compatibility}</CompatibilityMode><ModalityUseMode>{modality}</ModalityUseMode></Properties></Configuration></MetaDataObject>")
        };
        std::fs::write(root.join("CONFIGURATION.XML"), header("Base", "Version8_2_16", "Use"))
            .unwrap();
        std::fs::write(
            other.join("Configuration.xml"),
            header("Other", "Version8_3_27", "DontUse"),
        )
        .unwrap();
        let mut host = AnalysisHost::default();
        host.raw_database_mut().set_all_config_paths(
            vec![(None, root.clone()), (Some("Other".into()), other.clone())],
            None,
        );
        let vfs = TestVfs(RefCell::new(Vfs::default()));
        host.bootstrap_metadata_substrate(&vfs);
        let snapshot = WorkspaceSnapshot::capture(host.raw_database(), 1);
        let mut view = EditorView::new(snapshot.clone());
        for file in snapshot.files.iter().filter(|file| file.root_id == METADATA_SOURCE_ROOT) {
            let text = std::fs::read_to_string(&file.path).unwrap();
            SourceDatabase::set_file_text(view.database_mut(), file.file_id, &text);
        }
        let input = snapshot
            .files
            .iter()
            .find(|file| file.path.ends_with("CONFIGURATION.XML"))
            .unwrap()
            .file_id;
        std::fs::rename(root.join("CONFIGURATION.XML"), root.join("hidden.xml")).unwrap();
        let value = view.database().configuration_for_root(&root);
        assert_eq!(value.name(), "Base");
        assert_eq!(value.compatibility_mode(), Some("Version8_2_16"));
        assert_eq!(value.modality_use_mode(), Some("Use"));
        assert!(value.metadata_objects().is_empty());
        SourceDatabase::set_file_text(
            view.database_mut(),
            input,
            &header("Base", "Version8_3_27", "DontUse"),
        );
        let updated = view.database().configuration_for_root(&root);
        assert_eq!(updated.compatibility_mode(), Some("Version8_3_27"));
        assert_eq!(updated.modality_use_mode(), Some("DontUse"));
        let independent = view.database().configuration_for_root(&other);
        assert_eq!(independent.name(), "Other");
        assert_eq!(independent.compatibility_mode(), Some("Version8_3_27"));
    }

    #[test]
    fn a_source_only_root_keeps_journals_unknown() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().join("sources");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("Test.bsl"), "Процедура Тест() КонецПроцедуры").unwrap();
        let mut host = AnalysisHost::default();
        host.raw_database_mut().set_all_config_paths(vec![(None, root.clone())], None);
        let vfs = TestVfs(RefCell::new(Vfs::default()));
        host.bootstrap_metadata_substrate(&vfs);

        assert_eq!(
            host.raw_database().document_journal_exists_across_designer_roots("Продажи"),
            None
        );
        let config = host.raw_database().configuration_for_root(&root);
        assert_eq!(config.has_document_journal("Продажи"), None);
    }

    #[test]
    fn prepared_exchange_content_refreshes_and_distinguishes_deleted_from_empty() {
        use bsl_metadata::MdoType;
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let main = root.join("ExchangePlans/Sync.xml");
        let content = root.join("ExchangePlans/Sync/Ext/Content.xml");
        std::fs::create_dir_all(content.parent().unwrap()).unwrap();
        std::fs::write(&main,"<MetaDataObject><ExchangePlan><Properties><Name>Sync</Name></Properties></ExchangePlan></MetaDataObject>").unwrap();
        std::fs::write(&content,"<ExchangePlanContent><Item><Metadata>Catalog.Items</Metadata><AutoRecord>Allow</AutoRecord></Item></ExchangePlanContent>").unwrap();
        let mut host = AnalysisHost::default();
        host.raw_database_mut().set_all_config_paths(vec![(None, root.to_path_buf())], None);
        host.raw_database_mut().use_prepared_metadata_inputs();
        let vfs = TestVfs(RefCell::new(Vfs::default()));
        host.bootstrap_metadata_substrate(&vfs);
        let value = host
            .raw_database()
            .resolve_metadata_object_across_roots(MdoType::ExchangePlan, "Sync")
            .unwrap();
        assert_eq!(
            value.read_properties.exchange_plan_content.as_ref().unwrap()[0].auto_record.as_deref(),
            Some("Allow")
        );
        assert!(value.read_properties.exchange_plan_content_complete);
        std::fs::write(&content, "<ExchangePlanContent/>").unwrap();
        assert!(host.refresh_metadata_substrate(&vfs, std::slice::from_ref(&content)));
        let value = host
            .raw_database()
            .resolve_metadata_object_across_roots(MdoType::ExchangePlan, "Sync")
            .unwrap();
        assert_eq!(value.read_properties.exchange_plan_content, Some(vec![]));
        std::fs::remove_file(&content).unwrap();
        assert!(host.refresh_metadata_substrate(&vfs, std::slice::from_ref(&content)));
        let value = host
            .raw_database()
            .resolve_metadata_object_across_roots(MdoType::ExchangePlan, "Sync")
            .unwrap();
        assert!(value.read_properties.exchange_plan_content.is_none());
        assert!(!value.read_properties.exchange_plan_content_complete);
    }

    #[test]
    fn prepared_functional_options_keep_roots_separate_and_refresh_deletions() {
        use bsl_metadata::read_object::ReadObjectKind;
        let dir = stdx::test_temp::tempdir().unwrap();
        let base = dir.path().join("base");
        let other = dir.path().join("other");
        let xml = |location: &str| {
            format!("<MetaDataObject><FunctionalOption><Properties><Name>Feature</Name><Synonym/><Location>{location}</Location><PrivilegedGetMode>true</PrivilegedGetMode><Content/></Properties></FunctionalOption></MetaDataObject>")
        };
        for (root, location) in [(&base, "Constant.Base"), (&other, "Constant.Other")] {
            std::fs::create_dir_all(root.join("FunctionalOptions")).unwrap();
            std::fs::write(root.join("FunctionalOptions/Feature.xml"), xml(location)).unwrap();
        }
        let mut host = AnalysisHost::default();
        host.raw_database_mut().set_all_config_paths(
            vec![(None, base.clone()), (Some("Other".into()), other.clone())],
            None,
        );
        host.raw_database_mut().use_prepared_metadata_inputs();
        let vfs = TestVfs(RefCell::new(Vfs::default()));
        host.bootstrap_metadata_substrate(&vfs);
        let base_config = host.raw_database().configuration_for_root(&base);
        let other_config = host.raw_database().configuration_for_root(&other);
        assert_eq!(
            base_config
                .find_read_object(ReadObjectKind::FunctionalOption, "Feature")
                .unwrap()
                .location
                .as_deref(),
            Some("Constant.Base")
        );
        assert_eq!(
            other_config
                .find_read_object(ReadObjectKind::FunctionalOption, "Feature")
                .unwrap()
                .location
                .as_deref(),
            Some("Constant.Other")
        );
        let path = base.join("FunctionalOptions/Feature.xml");
        std::fs::write(&path, xml("Constant.Updated")).unwrap();
        assert!(host.refresh_metadata_substrate(&vfs, std::slice::from_ref(&path)));
        let updated = host.raw_database().configuration_for_root(&base);
        assert_eq!(
            updated
                .find_read_object(ReadObjectKind::FunctionalOption, "Feature")
                .unwrap()
                .location
                .as_deref(),
            Some("Constant.Updated")
        );
        std::fs::remove_file(&path).unwrap();
        assert!(host.refresh_metadata_substrate(&vfs, std::slice::from_ref(&path)));
        assert!(host.raw_database().configuration_for_root(&base).read_objects().is_empty());
        assert_eq!(host.raw_database().configuration_for_root(&other).read_objects().len(), 1);
    }

    #[test]
    fn prepared_nested_subsystems_keep_scope_and_adopted_overlay_origins() {
        let directory = stdx::test_temp::tempdir().unwrap();
        let base = directory.path().join("base");
        let extension = directory.path().join("extension");
        let base_uuid = "00000000-0000-0000-0000-000000000001";
        let write = |root: &Path,
                     parent: &str,
                     uuid: &str,
                     ownership: &str,
                     reference: &str,
                     picture: &str| {
            let path = root.join("Subsystems").join(parent).join("Subsystems/Rules.xml");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path,format!("<MetaDataObject><Subsystem uuid=\"{uuid}\"><Properties><Name>Rules</Name>{ownership}<Content><Item>{reference}</Item></Content><Picture>{picture}</Picture></Properties></Subsystem></MetaDataObject>")).unwrap();
        };
        write(&base, "Operations", base_uuid, "", "Catalog.Base", "CommonPicture.Base");
        write(
            &base,
            "Other",
            "00000000-0000-0000-0000-000000000003",
            "",
            "Catalog.Other",
            "CommonPicture.Other",
        );
        write(&extension,"Operations","00000000-0000-0000-0000-000000000002",&format!("<ObjectBelonging>Adopted</ObjectBelonging><ExtendedConfigurationObject>{base_uuid}</ExtendedConfigurationObject>"),"CommonCommand.Extension","CommonPicture.Extension");
        let mut host = AnalysisHost::default();
        host.raw_database_mut().set_all_config_paths(
            vec![(None, base.clone()), (Some("Extension".into()), extension.clone())],
            None,
        );
        host.raw_database_mut().use_prepared_metadata_inputs();
        let vfs = TestVfs(RefCell::new(Vfs::default()));
        host.bootstrap_metadata_substrate(&vfs);
        let value = host
            .raw_database()
            .resolve_subsystem_across_roots("Operations.Subsystem.Rules")
            .unwrap();
        assert_eq!(value.parent.as_deref(), Some("Operations"));
        assert_eq!(value.picture.as_deref(), Some("CommonPicture.Extension"));
        assert_eq!(
            value.content_refs,
            Some(vec!["Catalog.Base".into(), "CommonCommand.Extension".into()])
        );
        assert_eq!(
            value.source_roots,
            [base.to_string_lossy().to_string(), extension.to_string_lossy().to_string()]
        );
        let other =
            host.raw_database().resolve_subsystem_across_roots("Other.Subsystem.Rules").unwrap();
        assert_eq!(other.picture.as_deref(), Some("CommonPicture.Other"));
        assert!(host.raw_database().resolve_subsystem_across_roots("Rules").is_none());
        assert!(host
            .raw_database()
            .resolve_subsystem_across_roots("Operations.Subsystem.Missing")
            .is_none());
    }

    #[test]
    fn editor_view_builds_configuration_from_owner_inputs_and_refreshes_xml() {
        use crate::workspace::{EditorView, WorkspaceSnapshot};
        use bsl_metadata::{AttributeType, MdoType};

        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().join("workspace");
        let catalog_path = root.join("Catalogs/Товары.xml");
        std::fs::create_dir_all(catalog_path.parent().unwrap()).unwrap();
        std::fs::write(
            &catalog_path,
            catalog_xml("Товары", "00000000-0000-0000-0000-000000000072"),
        )
        .unwrap();

        let mut host = AnalysisHost::default();
        host.raw_database_mut().set_all_config_paths(vec![(None, root.clone())], None);
        let owner_vfs = TestVfs(RefCell::new(Vfs::new()));
        host.bootstrap_metadata_substrate(&owner_vfs);
        let snapshot = WorkspaceSnapshot::capture(host.raw_database(), 1);
        let listing = snapshot.metadata.iter().find(|(path, _)| path == &root).unwrap();
        let catalog_id =
            listing.1.entries.iter().find(|entry| entry.name == "Товары").unwrap().main;

        let mut view = EditorView::new(snapshot.clone());
        // Turn the accepted file revisions into in-memory source inputs before
        // hiding the directory tree. The view may parse them, but cannot discover
        // additional metadata by looking at the original paths.
        for file in snapshot.files.iter().filter(|file| file.root_id == METADATA_SOURCE_ROOT) {
            let text = std::fs::read_to_string(&file.path).unwrap();
            SourceDatabase::set_file_text(view.database_mut(), file.file_id, &text);
        }

        let moved_catalogs = root.join("Catalogs.hidden");
        std::fs::rename(root.join("Catalogs"), &moved_catalogs).unwrap();
        let configuration = view.database().configuration_for_root(&root);
        assert_eq!(configuration.name(), "Configuration");
        let object = configuration.find_metadata_object(MdoType::Catalog, "Товары").unwrap();
        assert!(object.attributes.iter().any(|attribute| {
            attribute.name == "Код"
                && attribute.attr_type == AttributeType::String { length: Some(9) }
        }));

        let refreshed_xml = catalog_xml("Товары", "00000000-0000-0000-0000-000000000072")
            .replace("<CodeLength>9</CodeLength>", "<CodeLength>5</CodeLength>");
        SourceDatabase::set_file_text(view.database_mut(), catalog_id, &refreshed_xml);
        let refreshed = view.database().configuration_for_root(&root);
        let object = refreshed.find_metadata_object(MdoType::Catalog, "Товары").unwrap();
        assert!(object.attributes.iter().any(|attribute| {
            attribute.name == "Код"
                && attribute.attr_type == AttributeType::String { length: Some(5) }
        }));
    }

    #[test]
    fn bootstrap_and_refresh_never_register_metadata_inside_source_exclusions() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let catalogs = root.join("Catalogs");
        let common = root.join("CommonModules/Hidden");
        std::fs::create_dir_all(&catalogs).unwrap();
        std::fs::create_dir_all(common.join("Ext")).unwrap();
        let catalog = catalogs.join("Allowed.xml");
        let hidden_xml = root.join("CommonModules/Hidden.xml");
        let hidden_module = common.join("Ext/Module.bsl");
        std::fs::write(&catalog, catalog_xml("Allowed", "00000000-0000-0000-0000-000000000051"))
            .unwrap();
        std::fs::write(
            &hidden_xml,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <CommonModule uuid="00000000-0000-0000-0000-000000000052">
        <Properties><Name>Hidden</Name><Server>true</Server></Properties>
    </CommonModule>
</MetaDataObject>"#,
        )
        .unwrap();
        std::fs::write(&hidden_module, "Процедура Скрытая()\nКонецПроцедуры").unwrap();

        let mut host = AnalysisHost::default();
        host.raw_database_mut().set_all_config_paths(vec![(None, root.clone())], None);
        let mut snapshot =
            ide_db::metadata::WorkspaceConfigsSnapshot::from_paths(vec![(None, root.clone())]);
        snapshot.source_exclusions =
            project_model::ExcludedPaths::new([root.join("CommonModules")]);
        host.raw_database_mut().set_workspace_configs_snapshot(snapshot);
        let vfs = TestVfs(RefCell::new(Vfs::default()));
        host.bootstrap_metadata_substrate(&vfs);

        let root_key = root.to_string_lossy().to_string();
        let listing = host.raw_database().metadata_listing(&root_key).unwrap();
        assert!(
            resolve_metadata_object(
                host.raw_database(),
                listing,
                bsl_metadata::MdoType::Catalog,
                "Allowed".to_owned(),
            )
            .is_some(),
            "allowed metadata did not reach the substrate"
        );
        assert!(listing.common_modules(host.raw_database()).is_empty());
        vfs.with_write(|vfs| {
            assert!(vfs.file_id(&VfsPath::new(catalog.clone())).is_some());
            assert!(vfs.file_id(&VfsPath::new(hidden_xml.clone())).is_none());
            assert!(vfs.file_id(&VfsPath::new(hidden_module.clone())).is_none());
        });

        std::fs::write(&hidden_module, "Процедура Новая()\nКонецПроцедуры").unwrap();
        assert!(
            !host.refresh_metadata_substrate(&vfs, &[hidden_xml.clone(), hidden_module.clone()],)
        );
        vfs.with_write(|vfs| {
            assert!(vfs.file_id(&VfsPath::new(hidden_xml.clone())).is_none());
            assert!(vfs.file_id(&VfsPath::new(hidden_module.clone())).is_none());
        });

        host.raw_database_mut().set_workspace_configs_snapshot(
            ide_db::metadata::WorkspaceConfigsSnapshot::from_paths(vec![(None, root)]),
        );
        host.bootstrap_metadata_substrate(&vfs);
        let listing = host.raw_database().metadata_listing(&root_key).unwrap();
        assert_eq!(listing.common_modules(host.raw_database()).len(), 1);
        vfs.with_write(|vfs| {
            assert!(vfs.file_id(&VfsPath::new(hidden_xml)).is_some());
        });
    }

    /// The shared policy works on a bare `AnalysisHost` with a caller-owned VFS — the
    /// reuse contract for the MCP server and CLI. Mirrors the LSP-side incremental test:
    /// a content edit re-parses only the touched MDO, a structural add resolves and
    /// invalidates the prior absent-key miss, and a removal tombstones the object.
    #[test]
    fn refresh_is_incremental_and_tracks_structure_on_bare_host() {
        let cat = bsl_metadata::MdoType::Catalog;
        let root = stdx::test_temp::unique_dir("ihc_refresh_meta");
        let catalogs = root.join("Catalogs");
        std::fs::create_dir_all(&catalogs).unwrap();
        let write = |name: &str, uuid: &str| {
            std::fs::write(catalogs.join(format!("{name}.xml")), catalog_xml(name, uuid)).unwrap()
        };
        write("Справочник1", "00000000-0000-0000-0000-000000000001");
        write("Товары", "00000000-0000-0000-0000-000000000002");

        let mut host = AnalysisHost::default();
        host.raw_database_mut().set_all_config_paths(vec![(None, root.clone())], None);
        let vfs = TestVfs(RefCell::new(Vfs::default()));
        host.bootstrap_metadata_substrate(&vfs);

        let root_key = root.to_string_lossy().to_string();
        let resolve = |host: &AnalysisHost, name: &str| {
            let db = host.raw_database();
            let listing = db.metadata_listing(&root_key).unwrap();
            resolve_metadata_object(db, listing, cat, name.to_string())
        };

        let c1 = resolve(&host, "Справочник1").expect("Справочник1");
        let tovary = resolve(&host, "Товары").expect("Товары");

        // CONTENT edit to Товары: re-read only it.
        write("Товары", "00000000-0000-0000-0000-0000000000ff");
        assert!(host.refresh_metadata_substrate(&vfs, &[catalogs.join("Товары.xml")]));
        assert!(
            Arc::ptr_eq(&c1, &resolve(&host, "Справочник1").unwrap()),
            "a content edit to Товары must not re-resolve the sibling"
        );
        assert!(
            !Arc::ptr_eq(&tovary, &resolve(&host, "Товары").unwrap()),
            "Товары re-parses after its content changed"
        );
        let c1 = resolve(&host, "Справочник1").unwrap();

        // STRUCTURE add: a brand-new catalog appears and resolves.
        assert!(resolve(&host, "Услуги").is_none(), "Услуги absent before the add");
        write("Услуги", "00000000-0000-0000-0000-000000000003");
        assert!(host.refresh_metadata_substrate(&vfs, &[catalogs.join("Услуги.xml")]));
        assert_eq!(resolve(&host, "Услуги").expect("Услуги after add").name, "Услуги");
        assert!(
            Arc::ptr_eq(&c1, &resolve(&host, "Справочник1").unwrap()),
            "a structure add must not re-resolve an untouched sibling"
        );

        // STRUCTURE remove: deleting a catalog tombstones it.
        std::fs::remove_file(catalogs.join("Товары.xml")).unwrap();
        assert!(host.refresh_metadata_substrate(&vfs, &[catalogs.join("Товары.xml")]));
        assert!(resolve(&host, "Товары").is_none(), "removed catalog resolves to None");

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn refresh_role_rights_is_incremental_and_tracks_structure_on_bare_host() {
        use base_db::{SourceDatabase, SourceRoot};
        use ide_db::metadata::{resolve_role, RoleEntry};

        fn role_xml(name: &str) -> String {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Role uuid="00000000-0000-0000-0000-000000000081">
        <Properties>
            <Name>{name}</Name>
            <Synonym/>
            <Comment/>
        </Properties>
    </Role>
</MetaDataObject>"#
            )
        }

        fn rights_xml(set_for_new_objects: bool, object_name: &str, condition: &str) -> String {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<Rights xmlns="http://v8.1c.ru/8.2/roles" version="2.10">
    <setForNewObjects>{set_for_new_objects}</setForNewObjects>
    <setForAttributesByDefault>false</setForAttributesByDefault>
    <independentRightsOfChildObjects>false</independentRightsOfChildObjects>
    <object>
        <name>{object_name}</name>
        <right>
            <name>Read</name>
            <value>true</value>
            <restrictionByCondition>
                <condition>{condition}</condition>
            </restrictionByCondition>
        </right>
    </object>
</Rights>"#
            )
        }

        let root = stdx::test_temp::unique_dir("ihc_role_refresh");
        let roles = root.join("Roles");
        std::fs::create_dir_all(roles.join("ТестоваяРоль/Ext")).unwrap();
        std::fs::write(roles.join("ТестоваяРоль.xml"), role_xml("ТестоваяРоль")).unwrap();
        let rights_path = roles.join("ТестоваяРоль/Ext/Rights.xml");
        std::fs::write(
            &rights_path,
            rights_xml(
                false,
                "Catalog.Контрагенты",
                "Контрагенты.Ссылка В (ВЫБРАТЬ Ссылка ИЗ Справочник.Организации)",
            ),
        )
        .unwrap();
        let _: Option<RoleEntry> = None;

        let mut host = AnalysisHost::default();
        host.raw_database_mut().set_all_config_paths(vec![(None, root.clone())], None);
        let vfs = TestVfs(RefCell::new(Vfs::default()));
        host.bootstrap_metadata_substrate(&vfs);

        let consumer_path = root.join("RoleConsumer.bsl");
        let consumer_vfs_path = VfsPath::new(consumer_path.to_string_lossy().as_ref());
        let consumer_file = vfs.with_write(|vfs| vfs.alloc_file_id(consumer_vfs_path.clone()));
        let mut file_set = FileSet::new();
        file_set.insert(consumer_file, consumer_vfs_path);
        let db = host.raw_database_mut();
        db.set_source_root(base_db::BSL_SOURCE_ROOT, SourceRoot::new_local(file_set));
        db.set_file_source_root(consumer_file, base_db::BSL_SOURCE_ROOT);
        db.set_file_text(consumer_file, "Процедура Т() КонецПроцедуры");

        let db = host.raw_database();
        let root_key = root.to_string_lossy().to_string();
        let listing = db.metadata_listing(&root_key).expect("listing set for the config root");
        let resolved_before = resolve_role(db, listing, "ТестоваяРоль".to_string())
            .expect("role resolves through the bootstrapped listing");
        assert!(!resolved_before.data().set_for_new_objects());
        assert_eq!(resolved_before.data().objects().len(), 1);
        assert_eq!(resolved_before.data().objects()[0].name, "Контрагенты");

        std::fs::write(
            &rights_path,
            rights_xml(
                true,
                "Catalog.Контрагенты",
                "Контрагенты.Ссылка В (ВЫБРАТЬ Ссылка ИЗ Справочник.ФизическиеЛица)",
            ),
        )
        .unwrap();
        assert!(host.refresh_metadata_substrate(&vfs, std::slice::from_ref(&rights_path)));

        let resolved_after = resolve_role(
            host.raw_database(),
            host.raw_database()
                .metadata_listing(&root_key)
                .expect("listing stays available after refresh"),
            "ТестоваяРоль".to_string(),
        )
        .expect("role re-resolves after the rights edit");
        assert!(resolved_after.data().set_for_new_objects());
        assert_eq!(
            resolved_after.data().objects()[0].restrictions,
            vec!["Контрагенты.Ссылка В (ВЫБРАТЬ Ссылка ИЗ Справочник.ФизическиеЛица)".to_string()]
        );

        std::fs::remove_dir_all(&root).ok();
    }

    /// Wave 2e: the host bootstrap and incremental refresh must track recursively
    /// discovered subsystem XML (a nested child under
    /// `Subsystems/<Name>/Subsystems/`) through the metadata substrate — adding a
    /// new subsystem file surfaces it, removing one tombstones it, and an
    /// untouched sibling is not churned. Red until the substrate carries a
    /// `subsystems` listing field and `bootstrap`/`refresh` discover subsystems.
    #[test]
    fn refresh_subsystem_structure_tracks_recursive_add_and_remove_on_bare_host() {
        fn subsystem_xml(name: &str) -> String {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns:xr="http://v8.1c.ru/8.3/xcf/readable" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
    <Subsystem uuid="00000000-0000-0000-0000-000000000093">
        <Properties>
            <Name>{name}</Name>
        </Properties>
    </Subsystem>
</MetaDataObject>"#
            )
        }

        let root = stdx::test_temp::unique_dir("ihc_subsystem_refresh");
        let subsystems = root.join("Subsystems");
        let nested = subsystems.join("Корневая/Subsystems");
        std::fs::create_dir_all(&nested).unwrap();
        let root_xml = subsystems.join("Корневая.xml");
        let child_xml = nested.join("Дочерняя.xml");
        std::fs::write(&root_xml, subsystem_xml("Корневая")).unwrap();
        std::fs::write(&child_xml, subsystem_xml("Дочерняя")).unwrap();

        let mut host = AnalysisHost::default();
        host.raw_database_mut().set_all_config_paths(vec![(None, root.clone())], None);
        let vfs = TestVfs(RefCell::new(Vfs::default()));
        host.bootstrap_metadata_substrate(&vfs);

        let root_key = root.to_string_lossy().to_string();
        let subsystem_names = |host: &AnalysisHost| -> Vec<String> {
            let db = host.raw_database();
            let listing = db.metadata_listing(&root_key).expect("listing set for the config root");
            listing.subsystems(db).iter().map(|entry| entry.name.clone()).collect()
        };

        let after_bootstrap = subsystem_names(&host);
        assert!(
            after_bootstrap.iter().any(|n| n == "Корневая"),
            "root subsystem discovered by the bootstrap"
        );
        assert!(
            after_bootstrap.iter().any(|n| n == "Дочерняя"),
            "nested child subsystem discovered through recursive structure walk"
        );

        let new_xml = subsystems.join("Новая.xml");
        std::fs::write(&new_xml, subsystem_xml("Новая")).unwrap();
        assert!(
            host.refresh_metadata_substrate(&vfs, std::slice::from_ref(&new_xml)),
            "refresh must pick up the new subsystem XML"
        );
        let after_add = subsystem_names(&host);
        assert!(
            after_add.iter().any(|n| n == "Новая"),
            "newly added subsystem appears in the substrate after refresh"
        );

        std::fs::remove_file(&child_xml).unwrap();
        assert!(
            host.refresh_metadata_substrate(&vfs, std::slice::from_ref(&child_xml)),
            "refresh must pick up the removed subsystem XML"
        );
        let after_remove = subsystem_names(&host);
        assert!(
            !after_remove.iter().any(|n| n == "Дочерняя"),
            "removed nested subsystem disappears from the substrate"
        );
        assert!(
            after_remove.iter().any(|n| n == "Корневая"),
            "untouched parent subsystem stays after the child removal"
        );

        std::fs::remove_dir_all(&root).ok();
    }
    /// The bootstrapped substrate attaches common attributes to the objects their
    /// composition names, and an edit of a common attribute's `Content` re-derives the
    /// objects it reaches without touching their own XML.
    #[test]
    fn bootstrap_and_refresh_track_common_attribute_composition() {
        let fixture = PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../bsl-metadata/fixtures/common_attributes"
        ));
        let root = stdx::test_temp::unique_dir("ihc_common_attributes");
        for dir in ["Catalogs", "CommonAttributes"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            for entry in std::fs::read_dir(fixture.join(dir)).unwrap() {
                let entry = entry.unwrap();
                std::fs::copy(entry.path(), root.join(dir).join(entry.file_name())).unwrap();
            }
        }

        let mut host = AnalysisHost::default();
        host.raw_database_mut().set_all_config_paths(vec![(None, root.clone())], None);
        let vfs = TestVfs(RefCell::new(Vfs::default()));
        host.bootstrap_metadata_substrate(&vfs);

        let root_key = root.to_string_lossy().to_string();
        let common_names = |host: &AnalysisHost, name: &str| -> Vec<String> {
            let db = host.raw_database();
            let listing = db.metadata_listing(&root_key).expect("listing set for the config root");
            let object = resolve_metadata_object(
                db,
                listing,
                bsl_metadata::MdoType::Catalog,
                name.to_string(),
            )
            .expect("catalog resolves through the bootstrapped listing");
            let mut names: Vec<String> =
                object.common_attributes.iter().map(|f| f.name.clone()).collect();
            names.sort();
            names
        };

        assert_eq!(
            common_names(&host, "Справочник1"),
            ["ОбластьДанныхОсновныеДанные", "ОбщийКомментарий", "Организация"]
        );
        assert_eq!(common_names(&host, "СправочникБезРазделения"), ["ОбщийКомментарий"]);

        let organisation = root.join("CommonAttributes").join("Организация.xml");
        let text = std::fs::read_to_string(&organisation).unwrap();
        // Flip the setting that follows this object's reference; the search is positional
        // so the checkout's line endings do not matter.
        let anchor = text.find("Catalog.СправочникБезРазделения").unwrap();
        let setting = anchor + text[anchor..].find("<xr:Use>DontUse</xr:Use>").unwrap();
        let edited = format!(
            "{}<xr:Use>Use</xr:Use>{}",
            &text[..setting],
            &text[setting + "<xr:Use>DontUse</xr:Use>".len()..]
        );
        assert_ne!(edited, text, "the fixture still carries the setting this test flips");
        std::fs::write(&organisation, edited).unwrap();
        assert!(host.refresh_metadata_substrate(&vfs, std::slice::from_ref(&organisation)));

        assert_eq!(
            common_names(&host, "СправочникБезРазделения"),
            ["ОбщийКомментарий", "Организация"]
        );

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn refresh_after_edt_directory_delete_evicts_and_marks_unread() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().join("src");
        let cfg_mdo = root.join("Configuration/Configuration.mdo");
        let cat_dir = root.join("Catalogs/Items");
        let cat_mdo = cat_dir.join("Items.mdo");
        std::fs::create_dir_all(cfg_mdo.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&cat_dir).unwrap();
        std::fs::write(
            &cfg_mdo,
            r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000001"><name>Demo</name></mdclass:Configuration>"#,
        )
        .unwrap();
        std::fs::write(
            &cat_mdo,
            r#"<mdclass:Catalog xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000002"><name>Items</name></mdclass:Catalog>"#,
        )
        .unwrap();

        let mut host = AnalysisHost::default();
        host.raw_database_mut().set_all_config_paths(vec![(None, root.clone())], None);
        let vfs = TestVfs(RefCell::new(Vfs::default()));
        host.bootstrap_metadata_substrate(&vfs);

        let cat_file_id = vfs
            .0
            .borrow()
            .file_id(&VfsPath::new(cat_mdo.clone()))
            .expect("EDT Catalog .mdo interned");
        assert!(
            host.raw_database()
                .source_root_input(METADATA_SOURCE_ROOT)
                .root(host.raw_database())
                .file_set()
                .path_for_file(&cat_file_id)
                .is_some(),
            "EDT Catalog .mdo present in METADATA_SOURCE_ROOT before deletion"
        );
        assert!(!host.raw_database().file_is_unread(cat_file_id));

        // Delete the whole Catalogs/Items directory and replace it with a regular file
        // before refresh runs — enrolled descendant Items.mdo must still be evicted.
        std::fs::remove_dir_all(&cat_dir).unwrap();
        std::fs::write(&cat_dir, "not a dir anymore").unwrap();
        assert!(host.refresh_metadata_substrate(&vfs, std::slice::from_ref(&cat_dir)));

        assert!(
            host.raw_database()
                .source_root_input(METADATA_SOURCE_ROOT)
                .root(host.raw_database())
                .file_set()
                .path_for_file(&cat_file_id)
                .is_none(),
            "deleted EDT directory descendant must be evicted from METADATA_SOURCE_ROOT"
        );
        assert!(
            host.raw_database().file_is_unread(cat_file_id),
            "evicted EDT metadata FileId must be marked unread"
        );
    }

    #[test]
    fn edt_form_json_becoming_unreadable_reports_unreadable_without_panicking() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        std::fs::create_dir_all(root.join("Configuration")).unwrap();
        std::fs::write(
            root.join("Configuration/Configuration.mdo"),
            r#"<m:Configuration xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>C</name></m:Configuration>"#,
        )
        .unwrap();
        let form_dir = root.join("CommonForms/F");
        std::fs::create_dir_all(&form_dir).unwrap();
        let oform = form_dir.join("Form.oform");
        let json = form_dir.join("Form.json");
        let module = form_dir.join("Module.bsl");
        std::fs::write(&oform, b"bin").unwrap();
        std::fs::write(&json, r#"{"schema":2,"form":{"boundHandlers":["H"]}}"#).unwrap();
        std::fs::write(&module, "Процедура H() КонецПроцедуры").unwrap();

        let mut host = AnalysisHost::default();
        host.raw_database_mut().set_all_config_paths(vec![(None, root.clone())], None);
        let vfs = TestVfs(RefCell::new(Vfs::default()));
        host.bootstrap_metadata_substrate(&vfs);

        let vfs_path = VfsPath::new(module.to_string_lossy().as_ref());
        let consumer_file = vfs.with_write(|vfs| vfs.alloc_file_id(vfs_path.clone()));
        let mut file_set = FileSet::new();
        file_set.insert(consumer_file, vfs_path);
        let db = host.raw_database_mut();
        db.set_source_root(base_db::BSL_SOURCE_ROOT, SourceRoot::new_local(file_set));
        db.set_file_source_root(consumer_file, base_db::BSL_SOURCE_ROOT);
        db.set_file_text(consumer_file, "Процедура H() КонецПроцедуры");
        db.set_workspace_load_complete(true);

        // ReferenceSnapshot batch must not mix in a Form.form written to disk after capture.
        let snap = db.reference_snapshot();
        let batch = snap.open_batch();
        let late_form = form_dir.join("Form.form");
        std::fs::write(
            &late_form,
            r#"<f:Form xmlns:f="http://g5.1c.ru/v8/dt/form"><handlers><name>Later</name></handlers></f:Form>"#,
        )
        .unwrap();
        let batch_meta =
            ide_db::module_metadata_query(&batch, base_db::FileIdInput::new(&batch, consumer_file));
        let batch_form = batch_meta.form.as_ref().expect("ordinary form from snapshot");
        assert!(
            batch_form.is_ordinary()
                && batch_form.is_handler("H")
                && !batch_form.is_handler("Later")
        );
        std::fs::remove_file(&late_form).unwrap();

        // Overwrite Form.json with invalid UTF-8 bytes BEFORE refresh: reading must degrade
        // cleanly to Unreadable without panicking in base-db.
        std::fs::write(&json, [0xff]).unwrap();
        let pre_refresh = ide_db::module_metadata_query(
            host.raw_database(),
            base_db::FileIdInput::new(host.raw_database(), consumer_file),
        );
        assert_eq!(
            pre_refresh.form.as_ref().unwrap().ordinary_dialog_rejection(),
            Some(bsl_metadata::OrdinaryDialogRejection::Unreadable)
        );

        // After refresh, it must also stay Unreadable without panicking.
        host.refresh_metadata_substrate(&vfs, std::slice::from_ref(&json));
        host.raw_database_mut().bump_config_for_path(&json);
        let meta = ide_db::module_metadata_query(
            host.raw_database(),
            base_db::FileIdInput::new(host.raw_database(), consumer_file),
        );
        let form = meta.form.as_ref().expect("ordinary form fallback must still load");
        assert_eq!(
            form.ordinary_dialog_rejection(),
            Some(bsl_metadata::OrdinaryDialogRejection::Unreadable)
        );

        // Restoring valid UTF-8 must clear the unreadable mark and reload the sidecar.
        std::fs::write(&json, r#"{"schema":2,"form":{"boundHandlers":["H"]}}"#).unwrap();
        host.refresh_metadata_substrate(&vfs, std::slice::from_ref(&json));
        host.raw_database_mut().bump_config_for_path(&json);
        let recovered = ide_db::module_metadata_query(
            host.raw_database(),
            base_db::FileIdInput::new(host.raw_database(), consumer_file),
        );
        let recovered_form = recovered.form.as_ref().expect("recovered ordinary form");
        assert_eq!(recovered_form.ordinary_dialog_rejection(), None);
        assert!(recovered_form.event_handlers().iter().any(|h| h.handler_name == "H"));

        // Replacing the whole form directory with a fresher Form.oform must refresh fingerprints
        // even when only the directory path is reported as changed.
        use std::time::{Duration, UNIX_EPOCH};
        let set_mtime = |p: &Path, secs: u64| {
            std::fs::File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(secs))
                .unwrap();
        };
        set_mtime(&oform, 100);
        set_mtime(&json, 200);
        host.refresh_metadata_substrate(&vfs, &[oform.clone(), json.clone()]);
        host.raw_database_mut().bump_config_for_path(&oform);
        let fresh = ide_db::module_metadata_query(
            host.raw_database(),
            base_db::FileIdInput::new(host.raw_database(), consumer_file),
        );
        assert_eq!(fresh.form.as_ref().unwrap().ordinary_dialog_rejection(), None);

        let old_dir = root.join("old");
        std::fs::rename(&form_dir, &old_dir).unwrap();
        std::fs::create_dir_all(&form_dir).unwrap();
        std::fs::write(&oform, b"bin").unwrap();
        std::fs::write(&json, r#"{"schema":2,"form":{"boundHandlers":["H"]}}"#).unwrap();
        std::fs::write(&module, "Процедура H() КонецПроцедуры").unwrap();
        set_mtime(&oform, 300);
        set_mtime(&json, 200);
        host.refresh_metadata_substrate(&vfs, std::slice::from_ref(&form_dir));
        host.raw_database_mut().bump_config_for_path(&form_dir);
        let replaced = ide_db::module_metadata_query(
            host.raw_database(),
            base_db::FileIdInput::new(host.raw_database(), consumer_file),
        );
        assert_eq!(
            replaced.form.as_ref().unwrap().ordinary_dialog_rejection(),
            Some(bsl_metadata::OrdinaryDialogRejection::Stale)
        );

        // An owner `.mdo` becoming invalid UTF-8 on refresh must be marked unread so
        // object form loading degrades cleanly instead of panicking in `file_text_ref`.
        let owner_dir = root.join("Catalogs/C");
        let obj_form_dir = owner_dir.join("Forms/F");
        std::fs::create_dir_all(&obj_form_dir).unwrap();
        let owner_mdo = owner_dir.join("C.mdo");
        let obj_form = obj_form_dir.join("Form.form");
        let obj_module = obj_form_dir.join("Module.bsl");
        std::fs::write(
            &owner_mdo,
            r#"<m:Catalog xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>C</name><forms><name>F</name></forms></m:Catalog>"#,
        )
        .unwrap();
        std::fs::write(&obj_form, r#"<f:Form xmlns:f="http://g5.1c.ru/v8/dt/form"/>"#).unwrap();
        std::fs::write(&obj_module, "").unwrap();
        host.refresh_metadata_substrate(&vfs, &[owner_mdo.clone(), obj_form.clone()]);
        host.raw_database_mut().bump_config_for_path(&owner_mdo);
        let obj_vfs_path = VfsPath::new(obj_module.to_string_lossy().as_ref());
        let obj_file = vfs.with_write(|vfs| vfs.alloc_file_id(obj_vfs_path.clone()));
        let mut obj_file_set = host
            .raw_database()
            .source_root_input(base_db::BSL_SOURCE_ROOT)
            .root(host.raw_database())
            .file_set()
            .clone();
        obj_file_set.insert(obj_file, obj_vfs_path);
        let db = host.raw_database_mut();
        db.set_source_root(base_db::BSL_SOURCE_ROOT, SourceRoot::new_local(obj_file_set));
        db.set_file_source_root(obj_file, base_db::BSL_SOURCE_ROOT);
        db.set_file_text(obj_file, "");

        std::fs::write(&owner_mdo, [0xff]).unwrap();
        host.refresh_metadata_substrate(&vfs, std::slice::from_ref(&owner_mdo));
        host.raw_database_mut().bump_config_for_path(&owner_mdo);
        let obj_meta = ide_db::module_metadata_query(
            host.raw_database(),
            base_db::FileIdInput::new(host.raw_database(), obj_file),
        );
        assert!(obj_meta.form.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn edt_unreadable_oform_legacy_sidecar_still_reports_stale_via_stat() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::{Duration, UNIX_EPOCH};

        let temp = stdx::test_temp::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        std::fs::create_dir_all(root.join("Configuration")).unwrap();
        std::fs::write(
            root.join("Configuration/Configuration.mdo"),
            r#"<m:Configuration xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>App</name></m:Configuration>"#,
        )
        .unwrap();
        let form_dir = root.join("CommonForms/F");
        std::fs::create_dir_all(&form_dir).unwrap();
        let oform = form_dir.join("Form.oform");
        let json = form_dir.join("Form.json");
        let module = form_dir.join("Module.bsl");
        std::fs::write(&oform, b"bin").unwrap();
        std::fs::write(&json, r#"{"schema":2,"form":{"boundHandlers":["H"]}}"#).unwrap();
        std::fs::write(&module, "Процедура H() КонецПроцедуры").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&json)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(100))
            .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&oform)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(200))
            .unwrap();
        std::fs::set_permissions(&oform, std::fs::Permissions::from_mode(0o0)).unwrap();

        let direct = bsl_metadata::xml_parser::parse_form_from_bsl_path(&module)
            .unwrap()
            .ordinary_dialog_rejection();

        let mut host = AnalysisHost::default();
        host.raw_database_mut().set_all_config_paths(vec![(None, root.clone())], None);
        let vfs = TestVfs(RefCell::new(Vfs::default()));
        host.bootstrap_metadata_substrate(&vfs);
        let vfs_path = VfsPath::new(module.to_string_lossy().as_ref());
        let consumer_file = vfs.with_write(|vfs| vfs.alloc_file_id(vfs_path.clone()));
        let mut file_set = FileSet::new();
        file_set.insert(consumer_file, vfs_path);
        let db = host.raw_database_mut();
        db.set_source_root(base_db::BSL_SOURCE_ROOT, SourceRoot::new_local(file_set));
        db.set_file_source_root(consumer_file, base_db::BSL_SOURCE_ROOT);
        db.set_file_text(consumer_file, "Процедура H() КонецПроцедуры");
        db.set_workspace_load_complete(true);

        let via_host = ide_db::module_metadata_query(
            host.raw_database(),
            base_db::FileIdInput::new(host.raw_database(), consumer_file),
        )
        .form
        .as_ref()
        .unwrap()
        .ordinary_dialog_rejection();

        // Restore permissions so tempdir cleanup succeeds cleanly.
        let _ = std::fs::set_permissions(&oform, std::fs::Permissions::from_mode(0o644));
        assert_eq!(direct, Some(bsl_metadata::OrdinaryDialogRejection::Stale));
        assert_eq!(via_host, direct);
    }

    #[test]
    fn edt_cold_boot_unreadable_descriptor_editor_view_drift_and_nested_config() {
        // 1. Cold-boot unreadable CommonForms/F/F.mdo must not degrade to Ordinary in snapshot.
        let dir1 = stdx::test_temp::tempdir().unwrap();
        let root1 = dir1.path().to_path_buf();
        std::fs::create_dir_all(root1.join("Configuration")).unwrap();
        std::fs::write(
            root1.join("Configuration/Configuration.mdo"),
            r#"<m:Configuration xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>C</name></m:Configuration>"#,
        )
        .unwrap();
        let fdir1 = root1.join("CommonForms/F");
        std::fs::create_dir_all(&fdir1).unwrap();
        std::fs::write(fdir1.join("F.mdo"), [0xff]).unwrap();
        std::fs::write(fdir1.join("Form.oform"), b"bin").unwrap();
        std::fs::write(fdir1.join("Form.json"), r#"{"schema":2,"form":{"boundHandlers":["H"]}}"#)
            .unwrap();
        let mod1 = fdir1.join("Module.bsl");
        std::fs::write(&mod1, "").unwrap();
        let mut host1 = AnalysisHost::default();
        host1.raw_database_mut().set_all_config_paths(vec![(None, root1.clone())], None);
        let vfs1 = TestVfs(RefCell::new(Vfs::default()));
        host1.bootstrap_metadata_substrate(&vfs1);
        let p1 = VfsPath::new(mod1.to_string_lossy().as_ref());
        let fid1 = vfs1.with_write(|v| v.alloc_file_id(p1.clone()));
        let mut fs1 = FileSet::new();
        fs1.insert(fid1, p1);
        let db1 = host1.raw_database_mut();
        db1.set_source_root(base_db::BSL_SOURCE_ROOT, SourceRoot::new_local(fs1));
        db1.set_file_source_root(fid1, base_db::BSL_SOURCE_ROOT);
        db1.set_file_text(fid1, "");
        db1.set_workspace_load_complete(true);
        let snap1 = db1.reference_snapshot();
        let batch1 = snap1.open_batch();
        assert!(bsl_metadata::xml_parser::parse_form_from_bsl_path(&mod1).is_err());
        assert!(ide_db::module_metadata_query(&batch1, base_db::FileIdInput::new(&batch1, fid1))
            .form
            .is_none());

        // 2. EditorView must not panic when Form.json becomes invalid UTF-8 on disk before first query.
        let dir2 = stdx::test_temp::tempdir().unwrap();
        let root2 = dir2.path().to_path_buf();
        std::fs::create_dir_all(root2.join("Configuration")).unwrap();
        std::fs::write(
            root2.join("Configuration/Configuration.mdo"),
            r#"<m:Configuration xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>C</name></m:Configuration>"#,
        )
        .unwrap();
        let fdir2 = root2.join("CommonForms/F");
        std::fs::create_dir_all(&fdir2).unwrap();
        let json2 = fdir2.join("Form.json");
        std::fs::write(fdir2.join("Form.oform"), b"bin").unwrap();
        std::fs::write(&json2, r#"{"schema":2,"form":{"boundHandlers":["H"]}}"#).unwrap();
        let mod2 = fdir2.join("Module.bsl");
        std::fs::write(&mod2, "").unwrap();
        let mut host2 = AnalysisHost::default();
        host2.raw_database_mut().set_all_config_paths(vec![(None, root2.clone())], None);
        let vfs2 = TestVfs(RefCell::new(Vfs::default()));
        host2.bootstrap_metadata_substrate(&vfs2);
        let p2 = VfsPath::new(mod2.to_string_lossy().as_ref());
        let fid2 = vfs2.with_write(|v| v.alloc_file_id(p2.clone()));
        let mut fs2 = FileSet::new();
        fs2.insert(fid2, p2);
        let db2 = host2.raw_database_mut();
        db2.set_source_root(base_db::BSL_SOURCE_ROOT, SourceRoot::new_local(fs2));
        db2.set_file_source_root(fid2, base_db::BSL_SOURCE_ROOT);
        db2.set_file_text(fid2, "");
        db2.set_workspace_load_complete(true);
        let view2 =
            crate::workspace::EditorView::new(crate::workspace::WorkspaceSnapshot::capture(db2, 0));
        std::fs::write(&json2, [0xff]).unwrap();
        let v2 = view2.database();
        let m2 = ide_db::module_metadata_query(v2, base_db::FileIdInput::new(v2, fid2));
        assert_eq!(
            m2.form.as_ref().unwrap().ordinary_dialog_rejection(),
            Some(bsl_metadata::OrdinaryDialogRejection::Unreadable)
        );

        // 3. Nested configuration with its own Configuration.mdo must keep its own register UUID.
        let dir3 = stdx::test_temp::tempdir().unwrap();
        let root3 = dir3.path().to_path_buf();
        for (sub, tail) in [("", "1"), ("archive", "2")] {
            let base = if sub.is_empty() { root3.clone() } else { root3.join(sub) };
            std::fs::create_dir_all(base.join("Configuration")).unwrap();
            std::fs::write(
                base.join("Configuration/Configuration.mdo"),
                r#"<m:Configuration xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>C</name></m:Configuration>"#,
            )
            .unwrap();
            std::fs::create_dir_all(base.join("InformationRegisters/R")).unwrap();
            std::fs::write(
                base.join("InformationRegisters/R/R.mdo"),
                format!(
                    r#"<m:InformationRegister xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-00000000000{tail}"><name>R</name></m:InformationRegister>"#
                ),
            )
            .unwrap();
        }
        let mod3 = root3.join("archive/InformationRegisters/R/RecordSetModule.bsl");
        std::fs::write(&mod3, "").unwrap();
        let mut host3 = AnalysisHost::default();
        host3.raw_database_mut().set_all_config_paths(vec![(None, root3.clone())], None);
        let vfs3 = TestVfs(RefCell::new(Vfs::default()));
        host3.bootstrap_metadata_substrate(&vfs3);
        let p3 = VfsPath::new(mod3.to_string_lossy().as_ref());
        let fid3 = vfs3.with_write(|v| v.alloc_file_id(p3.clone()));
        let mut fs3 = FileSet::new();
        fs3.insert(fid3, p3);
        let db3 = host3.raw_database_mut();
        db3.set_source_root(base_db::BSL_SOURCE_ROOT, SourceRoot::new_local(fs3));
        db3.set_file_source_root(fid3, base_db::BSL_SOURCE_ROOT);
        db3.set_file_text(fid3, "");
        db3.set_workspace_load_complete(true);
        let reg3 = ide_db::module_metadata_query(
            host3.raw_database(),
            base_db::FileIdInput::new(host3.raw_database(), fid3),
        )
        .register
        .clone()
        .expect("nested register");
        assert_eq!(reg3.uuid().as_u128(), 2);

        // 4. Symlinked collection dir: canonical physical BSL path finds logical snapshot Form.form.
        #[cfg(unix)]
        {
            let dir4 = stdx::test_temp::tempdir().unwrap();
            let root4 = dir4.path().to_path_buf();
            std::fs::create_dir_all(root4.join("Configuration")).unwrap();
            std::fs::write(
                root4.join("Configuration/Configuration.mdo"),
                r#"<m:Configuration xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>C</name></m:Configuration>"#,
            )
            .unwrap();
            let phys = root4.join("storage/CommonForms/F");
            std::fs::create_dir_all(&phys).unwrap();
            std::os::unix::fs::symlink("storage/CommonForms", root4.join("CommonForms")).unwrap();
            std::fs::write(
                phys.join("Form.form"),
                r#"<f:Form xmlns:f="http://g5.1c.ru/v8/dt/form"><handlers><name>H</name></handlers></f:Form>"#,
            )
            .unwrap();
            let mod4 = phys.join("Module.bsl");
            std::fs::write(&mod4, "").unwrap();
            let mut host4 = AnalysisHost::default();
            host4.raw_database_mut().set_all_config_paths(vec![(None, root4.clone())], None);
            let vfs4 = TestVfs(RefCell::new(Vfs::default()));
            host4.bootstrap_metadata_substrate(&vfs4);
            let p4 = VfsPath::new(mod4.to_string_lossy().as_ref());
            let fid4 = vfs4.with_write(|v| v.alloc_file_id(p4.clone()));
            let mut fs4 = FileSet::new();
            fs4.insert(fid4, p4);
            let db4 = host4.raw_database_mut();
            db4.set_source_root(base_db::BSL_SOURCE_ROOT, SourceRoot::new_local(fs4));
            db4.set_file_source_root(fid4, base_db::BSL_SOURCE_ROOT);
            db4.set_file_text(fid4, "");
            db4.set_workspace_load_complete(true);
            let snap4 = db4.reference_snapshot();
            let batch4 = snap4.open_batch();
            assert!(ide_db::module_metadata_query(
                &batch4,
                base_db::FileIdInput::new(&batch4, fid4)
            )
            .form
            .as_ref()
            .is_some_and(|f| f.is_handler("H")));

            // Deleting Form.form by its physical path must evict the logical snapshot entry.
            let gone = phys.join("Form.form");
            std::fs::remove_file(&gone).unwrap();
            host4.refresh_metadata_substrate(&vfs4, &[gone]);
            let db4 = host4.raw_database();
            let meta_fs = db4.source_root_input(METADATA_SOURCE_ROOT).root(db4).file_set();
            assert!(meta_fs
                .file_for_path(&VfsPath::new(root4.join("CommonForms/F/Form.form")))
                .is_none());
            let snap4_after = db4.reference_snapshot();
            let batch4_after = snap4_after.open_batch();
            assert!(ide_db::module_metadata_query(
                &batch4_after,
                base_db::FileIdInput::new(&batch4_after, fid4),
            )
            .form
            .is_none());

            // Repointing the symlink after snapshot capture must NOT rebind an existing batch.
            std::fs::write(phys.join("Form.oform"), b"bin").unwrap();
            let other_phys = root4.join("other/CommonForms/F");
            std::fs::create_dir_all(&other_phys).unwrap();
            let other_mod = other_phys.join("Module.bsl");
            std::fs::write(&other_mod, "").unwrap();
            let p_other = VfsPath::new(other_mod.to_string_lossy().as_ref());
            let fid_other = vfs4.with_write(|v| v.alloc_file_id(p_other.clone()));
            let mut fs4_2 = host4
                .raw_database()
                .source_root_input(base_db::BSL_SOURCE_ROOT)
                .root(host4.raw_database())
                .file_set()
                .clone();
            fs4_2.insert(fid_other, p_other);
            host4
                .raw_database_mut()
                .set_source_root(base_db::BSL_SOURCE_ROOT, SourceRoot::new_local(fs4_2));
            host4.raw_database_mut().set_file_source_root(fid_other, base_db::BSL_SOURCE_ROOT);
            host4.raw_database_mut().set_file_text(fid_other, "");
            host4.refresh_metadata_substrate(&vfs4, &[phys.join("Form.oform")]);
            let snap_sym = host4.raw_database().reference_snapshot();
            let batch_sym = snap_sym.open_batch();
            std::fs::remove_file(root4.join("CommonForms")).unwrap();
            std::os::unix::fs::symlink("other/CommonForms", root4.join("CommonForms")).unwrap();
            let is_ord = |fid| {
                ide_db::module_metadata_query(
                    &batch_sym,
                    base_db::FileIdInput::new(&batch_sym, fid),
                )
                .form
                .as_ref()
                .is_some_and(|f| f.is_ordinary())
            };
            assert_eq!([is_ord(fid4), is_ord(fid_other)], [true, false]);

            // Refreshing the repointed symlink directory with identical Form.oform bytes
            // must update metadata_symlink_aliases so subsequent snapshots bind to `other`.
            std::fs::write(other_phys.join("Form.oform"), b"bin").unwrap();
            host4.refresh_metadata_substrate(&vfs4, &[root4.join("CommonForms")]);
            let snap_rebound = host4.raw_database().reference_snapshot();
            let batch_rebound = snap_rebound.open_batch();
            let ord_rebound = |fid| {
                ide_db::module_metadata_query(
                    &batch_rebound,
                    base_db::FileIdInput::new(&batch_rebound, fid),
                )
                .form
                .as_ref()
                .is_some_and(|f| f.is_ordinary())
            };
            assert_eq!([ord_rebound(fid4), ord_rebound(fid_other)], [false, true]);
        }

        // 5. Undeclared nested Designer config form stays readable in EditorView, and an
        //    initially unreadable CommonModule stays out of common_module_index on unrelated edits.
        let dir5 = stdx::test_temp::tempdir().unwrap();
        let root5 = dir5.path().to_path_buf();
        let cfg_xml = r#"<MetaDataObject><Configuration><Properties><Name>C</Name></Properties></Configuration></MetaDataObject>"#;
        std::fs::write(root5.join("Configuration.xml"), cfg_xml).unwrap();
        std::fs::create_dir_all(root5.join("CommonModules")).unwrap();
        std::fs::write(root5.join("CommonModules/Bad.xml"), [0xff]).unwrap();
        std::fs::create_dir_all(root5.join("archive/CommonForms/F/Ext/Form")).unwrap();
        std::fs::write(root5.join("archive/Configuration.xml"), cfg_xml).unwrap();
        std::fs::write(
            root5.join("archive/CommonForms/F/Ext/Form.xml"),
            r#"<Form><Events><Event name="OnOpen">H</Event></Events></Form>"#,
        )
        .unwrap();
        let mod5 = root5.join("archive/CommonForms/F/Ext/Form/Module.bsl");
        std::fs::write(&mod5, "").unwrap();
        let mut host5 = AnalysisHost::default();
        host5.raw_database_mut().set_all_config_paths(vec![(None, root5.clone())], None);
        let vfs5 = TestVfs(RefCell::new(Vfs::default()));
        host5.bootstrap_metadata_substrate(&vfs5);
        let p5 = VfsPath::new(mod5.to_string_lossy().as_ref());
        let fid5 = vfs5.with_write(|v| v.alloc_file_id(p5.clone()));
        let mut fs5 = FileSet::new();
        fs5.insert(fid5, p5);
        let db5 = host5.raw_database_mut();
        db5.set_source_root(base_db::BSL_SOURCE_ROOT, SourceRoot::new_local(fs5));
        db5.set_file_source_root(fid5, base_db::BSL_SOURCE_ROOT);
        db5.set_file_text(fid5, "");
        db5.set_workspace_load_complete(true);
        let view5 =
            crate::workspace::EditorView::new(crate::workspace::WorkspaceSnapshot::capture(db5, 0));
        assert!(ide_db::module_metadata_query(db5, base_db::FileIdInput::new(db5, fid5))
            .form
            .as_ref()
            .is_some_and(|f| f.is_handler("H")));
        assert!(ide_db::module_metadata_query(
            view5.database(),
            base_db::FileIdInput::new(view5.database(), fid5),
        )
        .form
        .as_ref()
        .is_some_and(|f| f.is_handler("H")));
        // Unrelated edit to Configuration.xml must NOT re-admit unreadable CommonModules/Bad.xml.
        let cfg_path = root5.join("Configuration.xml");
        host5.refresh_metadata_substrate(&vfs5, std::slice::from_ref(&cfg_path));
        let db5 = host5.raw_database();
        let listing5 = db5.metadata_listing(&root5.to_string_lossy()).unwrap();
        assert!(ide_db::metadata::common_module_index(db5, listing5).lookup("Bad").is_none());

        // 6. Nested Designer ExternalDataSources/Db/Tables/T/Forms/F stays readable in EditorView.
        let dir6 = stdx::test_temp::tempdir().unwrap();
        let root6 = dir6.path().to_path_buf();
        std::fs::write(root6.join("Configuration.xml"), cfg_xml).unwrap();
        std::fs::create_dir_all(root6.join("ExternalDataSources/Db/Tables/T/Forms/F/Ext/Form"))
            .unwrap();
        std::fs::write(
            root6.join("ExternalDataSources/Db/Tables/T/Forms/F/Ext/Form.xml"),
            r#"<Form><Events><Event name="OnOpen">H</Event></Events></Form>"#,
        )
        .unwrap();
        let mod6 = root6.join("ExternalDataSources/Db/Tables/T/Forms/F/Ext/Form/Module.bsl");
        std::fs::write(&mod6, "").unwrap();
        let mut host6 = AnalysisHost::default();
        host6.raw_database_mut().set_all_config_paths(vec![(None, root6.clone())], None);
        let vfs6 = TestVfs(RefCell::new(Vfs::default()));
        host6.bootstrap_metadata_substrate(&vfs6);
        let p6 = VfsPath::new(mod6.to_string_lossy().as_ref());
        let fid6 = vfs6.with_write(|v| v.alloc_file_id(p6.clone()));
        let mut fs6 = FileSet::new();
        fs6.insert(fid6, p6);
        let db6 = host6.raw_database_mut();
        db6.set_source_root(base_db::BSL_SOURCE_ROOT, SourceRoot::new_local(fs6));
        db6.set_file_source_root(fid6, base_db::BSL_SOURCE_ROOT);
        db6.set_file_text(fid6, "");
        db6.set_workspace_load_complete(true);
        let view6 =
            crate::workspace::EditorView::new(crate::workspace::WorkspaceSnapshot::capture(db6, 0));
        assert!(ide_db::module_metadata_query(
            view6.database(),
            base_db::FileIdInput::new(view6.database(), fid6),
        )
        .form
        .as_ref()
        .is_some_and(|f| f.is_handler("H")));

        // 7. Frozen ReferenceSnapshot batches must NOT read newly-created Form.form from an
        // undeclared nested EDT configuration root.
        let dir7 = stdx::test_temp::tempdir().unwrap();
        let root7 = dir7.path().to_path_buf();
        let edt_cfg = r#"<m:Configuration xmlns:m="http://g5.1c.ru/v8/dt/metadata/mdclass"><name>C</name></m:Configuration>"#;
        for base in [root7.clone(), root7.join("archive")] {
            std::fs::create_dir_all(base.join("Configuration")).unwrap();
            std::fs::write(base.join("Configuration/Configuration.mdo"), edt_cfg).unwrap();
        }
        let mod7 = root7.join("archive/CommonForms/F/Module.bsl");
        std::fs::create_dir_all(mod7.parent().unwrap()).unwrap();
        std::fs::write(&mod7, "").unwrap();
        let mut host7 = AnalysisHost::default();
        host7.raw_database_mut().set_all_config_paths(vec![(None, root7.clone())], None);
        let vfs7 = TestVfs(RefCell::new(Vfs::default()));
        host7.bootstrap_metadata_substrate(&vfs7);
        let p7 = VfsPath::new(mod7.to_string_lossy().as_ref());
        let fid7 = vfs7.with_write(|v| v.alloc_file_id(p7.clone()));
        let mut fs7 = FileSet::new();
        fs7.insert(fid7, p7);
        let db7 = host7.raw_database_mut();
        db7.set_source_root(base_db::BSL_SOURCE_ROOT, SourceRoot::new_local(fs7));
        db7.set_file_source_root(fid7, base_db::BSL_SOURCE_ROOT);
        db7.set_file_text(fid7, "");
        db7.set_workspace_load_complete(true);
        let snap7 = db7.reference_snapshot();
        let batch7a = snap7.open_batch();
        assert!(ide_db::module_metadata_query(&batch7a, base_db::FileIdInput::new(&batch7a, fid7))
            .form
            .is_none());
        std::fs::write(
            mod7.parent().unwrap().join("Form.form"),
            r#"<f:Form xmlns:f="http://g5.1c.ru/v8/dt/form"><handlers><name>Later</name></handlers></f:Form>"#,
        )
        .unwrap();
        let batch7b = snap7.open_batch();
        assert!(
            ide_db::module_metadata_query(&batch7b, base_db::FileIdInput::new(&batch7b, fid7))
                .form
                .is_none(),
            "frozen ReferenceSnapshot batch must not pick up a late Form.form in nested root"
        );

        // 8. Deleting Form.bin under nested DimensionTables must remove its ordinary fingerprint.
        let dir8 = stdx::test_temp::tempdir().unwrap();
        let root8 = dir8.path().to_path_buf();
        std::fs::write(root8.join("Configuration.xml"), cfg_xml).unwrap();
        let ext8 = root8.join("ExternalDataSources/Db/Cubes/C/DimensionTables/T/Forms/F/Ext");
        std::fs::create_dir_all(ext8.join("Form")).unwrap();
        let bin8 = ext8.join("Form.bin");
        std::fs::write(&bin8, b"").unwrap();
        std::fs::write(
            ext8.join("Form/Form.json"),
            r#"{"schema":3,"source":{"sha256":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"},"form":{"boundHandlers":["H"]}}"#,
        )
        .unwrap();
        let mod8 = ext8.join("Form/Module.bsl");
        std::fs::write(&mod8, "").unwrap();
        let mut host8 = AnalysisHost::default();
        host8.raw_database_mut().set_all_config_paths(vec![(None, root8.clone())], None);
        let vfs8 = TestVfs(RefCell::new(Vfs::default()));
        host8.bootstrap_metadata_substrate(&vfs8);
        let p8 = VfsPath::new(mod8.to_string_lossy().as_ref());
        let fid8 = vfs8.with_write(|v| v.alloc_file_id(p8.clone()));
        let mut fs8 = FileSet::new();
        fs8.insert(fid8, p8);
        let db8 = host8.raw_database_mut();
        db8.set_source_root(base_db::BSL_SOURCE_ROOT, SourceRoot::new_local(fs8));
        db8.set_file_source_root(fid8, base_db::BSL_SOURCE_ROOT);
        db8.set_file_text(fid8, "");
        db8.set_workspace_load_complete(true);
        std::fs::remove_file(&bin8).unwrap();
        host8.refresh_metadata_substrate(&vfs8, std::slice::from_ref(&bin8));
        let snap8 = host8.raw_database().reference_snapshot();
        let batch8 = snap8.open_batch();
        let m8 = ide_db::module_metadata_query(&batch8, base_db::FileIdInput::new(&batch8, fid8));
        assert!(
            m8.form.as_ref().is_none_or(|f| !f.is_handler("H")),
            "removed Form.bin under DimensionTables must not keep stale ordinary fingerprint"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bootstrap_metadata_substrate_with_hashes_reports_not_found_in_failed() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("Catalogs")).unwrap();
        let lost = root.join("Catalogs/Lost.xml");
        std::os::unix::fs::symlink("absent", &lost).unwrap();

        let mut host = AnalysisHost::default();
        host.raw_database_mut().set_all_config_paths(vec![(None, root)], None);
        let vfs = TestVfs(RefCell::new(Vfs::default()));
        let (hashes, failed) =
            super::bootstrap_metadata_substrate_with_hashes(host.raw_database_mut(), &vfs);
        assert!(!hashes.contains_key(&lost));
        assert!(failed.contains(&lost));
    }

    #[cfg(unix)]
    #[test]
    fn shared_target_file_symlink_aliases_are_deterministic_and_expand_changed_paths() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let shared = root.join("Shared.xml");
        std::fs::write(&shared, "<Catalog/>").unwrap();
        let catalogs = root.join("Catalogs");
        std::fs::create_dir(&catalogs).unwrap();
        let mut files = FileSet::new();
        let mut expected_logicals = Vec::new();
        for i in 0..8u32 {
            let link = catalogs.join(format!("A{i}.xml"));
            std::os::unix::fs::symlink(&shared, &link).unwrap();
            files.insert(FileId(i), VfsPath::new(link.to_string_lossy().as_ref()));
            expected_logicals.push(link);
        }

        let first = super::collect_metadata_symlink_aliases(&files, &[]);
        for _ in 0..8 {
            assert_eq!(super::collect_metadata_symlink_aliases(&files, &[]), first);
        }
        assert_eq!(first.len(), expected_logicals.len());
        assert_eq!(
            first.iter().map(|(_, logical)| logical.clone()).collect::<Vec<_>>(),
            expected_logicals
        );

        let expanded =
            super::expand_changed_via_symlink_aliases(std::slice::from_ref(&shared), &first)
                .expect("shared target must expand to all logical aliases");
        assert_eq!(expanded.len(), 1 + expected_logicals.len());
        for logical in &expected_logicals {
            assert!(expanded.contains(logical), "missing {logical:?} in {expanded:?}");
        }

        // Incremental refresh guard detects replacing a regular enrolled file with a symlink
        // and ignores unenrolled paths (e.g. inside excluded directories).
        let regular = catalogs.join("Regular.xml");
        std::fs::write(&regular, "<Catalog/>").unwrap();
        let excluded_link = root.join("ExcludedLink.xml");
        std::os::unix::fs::symlink(&shared, &excluded_link).unwrap();
        files.insert(FileId(100), VfsPath::new(regular.to_string_lossy().as_ref()));
        let empty_dirs: HashSet<&Path> = HashSet::new();
        let excluded_only: HashSet<&Path> = HashSet::from([excluded_link.as_path()]);
        assert!(!super::symlink_aliases_may_have_changed(
            &excluded_only,
            &empty_dirs,
            &files,
            &[],
            &first,
            &bsl_conventions::RealFs,
        ));
        let regular_only: HashSet<&Path> = HashSet::from([regular.as_path()]);
        assert!(!super::symlink_aliases_may_have_changed(
            &regular_only,
            &empty_dirs,
            &files,
            &[],
            &first,
            &bsl_conventions::RealFs,
        ));
        std::fs::remove_file(&regular).unwrap();
        std::os::unix::fs::symlink(&shared, &regular).unwrap();
        assert!(super::symlink_aliases_may_have_changed(
            &regular_only,
            &empty_dirs,
            &files,
            &[],
            &first,
            &bsl_conventions::RealFs,
        ));
    }

    #[cfg(unix)]
    #[test]
    fn refresh_on_parent_directory_records_new_nested_symlink_alias() {
        for event_rel in ["Catalogs", "Catalogs/../Catalogs/Items"] {
            let dir = stdx::test_temp::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap().join("src");
            let cat_dir = root.join("Catalogs/Items");
            std::fs::create_dir_all(&cat_dir).unwrap();
            std::fs::create_dir_all(root.join("Configuration")).unwrap();
            std::fs::write(
                root.join("Configuration/Configuration.mdo"),
                r#"<mdclass:Configuration xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000001"><name>Cfg</name><catalogs>Catalog.Items</catalogs></mdclass:Configuration>"#,
            )
            .unwrap();
            let mdo = cat_dir.join("Items.mdo");
            std::fs::write(
                &mdo,
                r#"<mdclass:Catalog xmlns:mdclass="http://g5.1c.ru/v8/dt/metadata/mdclass" uuid="00000000-0000-0000-0000-000000000002"><name>Items</name></mdclass:Catalog>"#,
            )
            .unwrap();

            let mut host = AnalysisHost::default();
            host.raw_database_mut().set_all_config_paths(vec![(None, root.clone())], None);
            let vfs = TestVfs(RefCell::new(Vfs::default()));
            host.bootstrap_metadata_substrate(&vfs);
            let cat_file_id = {
                let db = host.raw_database();
                let root_data = db.source_root_input(METADATA_SOURCE_ROOT).root(db);
                *root_data
                    .file_set()
                    .file_for_path(&VfsPath::new(mdo.to_string_lossy().as_ref()))
                    .expect("enrolled Items.mdo")
            };

            // Move Catalogs/Items outside the root and replace it with a symlink, then refresh
            // via either the parent directory or an equivalent path spelling.
            let store = dir.path().canonicalize().unwrap().join("store");
            std::fs::rename(&cat_dir, &store).unwrap();
            std::os::unix::fs::symlink(&store, &cat_dir).unwrap();
            host.refresh_metadata_substrate(&vfs, &[root.join(event_rel)]);

            // Subsequent deletion at the physical target must evict the enrolled logical path.
            let gone = store.join("Items.mdo");
            std::fs::remove_file(&gone).unwrap();
            host.refresh_metadata_substrate(&vfs, &[gone]);
            let db = host.raw_database();
            let root_data = db.source_root_input(METADATA_SOURCE_ROOT).root(db);
            assert!(
                root_data.file_set().path_for_file(&cat_file_id).is_none(),
                "event_rel={event_rel}"
            );
        }
    }
}
