use std::collections::HashMap;
use std::path::{Path, PathBuf};

use ide::{Analysis, RootDatabaseImpl};
use vfs::{FileId, Vfs, VfsPath};

use super::workspace_sweep::{CodeAggregate, SweepOptions, WorkspaceSweep};
use crate::cancel::RequestCancel;

fn partitioned_baseline_error(
    path: &str,
    set: &ide::partitioned_diagnostics_baseline::DiagnosticsBaselineSetSnapshot,
    detail: String,
) -> ide::diagnostics_baseline::DiagnosticsBaselineSummary {
    ide::diagnostics_baseline::DiagnosticsBaselineSummary {
        state: ide::diagnostics_baseline::DiagnosticsBaselineState::Error,
        selection: None,
        partitions_enabled: None,
        partitions_unsuppressed: None,
        unsuppressed: None,
        new: None,
        known: None,
        resolved: None,
        path: Some(path.to_owned()),
        schema_version: Some(
            ide::partitioned_diagnostics_baseline::DIAGNOSTICS_BASELINE_PARTITION_SCHEMA_VERSION,
        ),
        manifest_schema_version: Some(set.manifest.schema_version),
        complete: false,
        error_code: Some("classification_error".to_owned()),
        detail: Some(detail),
        partitions: vec![],
        errors: vec![],
    }
}

/// Adapts the resident's owned [`Vfs`] to the lock-neutral [`ide_host_core::VfsWrite`]
/// the shared metadata policy expects. The resident is only ever touched while the
/// caller holds the state mutex (the db is `!Sync`); the shared catalog supplies the
/// one path interner used by disk and editor views.
pub(super) struct ResidentVfs(pub(super) ide_host_core::WorkspaceCatalog);

impl ide_host_core::VfsWrite for ResidentVfs {
    fn with_write<R>(&self, f: impl FnOnce(&mut Vfs) -> R) -> R {
        self.0.with_vfs(f)
    }
}

/// Resolve a retired path to its registered id, then forget the adapter's backlink.
/// The shared batch owns the Salsa source and FileSet removal.
///
/// Where the id lives depends on whether the path was still serving, and the two
/// removal routes disagree about that: the retry list owns paths that left `by_path`
/// the moment they stopped serving, while the drift classifier hands over paths that
/// may still be in it. Keying on `by_path` alone therefore reads an `Admitted` hole as
/// "never indexed" and retracts nothing — the file set keeps mapping the deleted file's
/// id, so `module_index_query` holds it as an empty module while the hole count drops
/// to zero and the workspace calls itself fresh.
///
/// `registered` is what makes the interner safe to ask: `Vfs` keeps a `FileId` forever,
/// so a path it merely REMEMBERS from an earlier life looks exactly like one this
/// resident registered. Only the caller knows which it is.
fn retire_registration(
    vfs: &ResidentVfs,
    by_path: &mut HashMap<String, FileId>,
    key: &str,
    registered: bool,
) -> Option<FileId> {
    use ide_host_core::VfsWrite;

    let file_id = match by_path.get(key) {
        Some(&file_id) => Some(file_id),
        None if registered => vfs.with_write(|vfs| vfs.file_id(&VfsPath::new(PathBuf::from(key)))),
        None => None,
    };
    if file_id.is_some() {
        by_path.remove(key);
    }
    file_id
}

/// Re-read every held hole. Returns `(healed, vanished)` by canonical key, so the
/// caller can move each one's baseline entry and bump what a baseline move obliges.
///
/// The full add sequence runs for EVERY heal, never a shortened "it was registered
/// before, just re-register the text" path. `Vfs` keeps a `FileId` forever while a
/// removal drops the file-set entry, so a deleted-then-recreated path is
/// indistinguishable from one that never left — and the short path would leave it
/// with an id no `path_for_file` can resolve. Every step is idempotent, so paying the
/// whole sequence costs nothing but is safe on the case that cannot be detected.
pub(super) type HoleRetry = (Vec<(String, Option<u64>)>, Vec<String>, Vec<(String, u64)>, bool);

pub(super) fn retry_resident_holes(
    resident: &mut DiagnosticsResident,
    config_is_current: bool,
    only: Option<&str>,
) -> HoleRetry {
    use ide_host_core::{apply_source_batch, BatchTextSource, SourceBatchChange, VfsWrite};

    let mut healed = Vec::new();
    let mut vanished = Vec::new();
    let raw_candidates: Vec<(String, HoleOrigin)> = resident
        .holes
        .iter()
        .filter(|(key, _)| only.is_none_or(|wanted| wanted == key.as_str()))
        .map(|(k, o)| (k.clone(), *o))
        .collect();
    let candidates: Vec<(String, HoleOrigin, Option<PathBuf>)> = raw_candidates
        .into_iter()
        .map(|(key, origin)| {
            let path = Path::new(&key);
            let alias =
                resident.db.disk_alias(path).or_else(|| resident.db.derived_disk_alias(path));
            if let Some(walked) = &alias {
                resident.db.record_disk_alias(path, walked);
            }
            (key, origin, alias)
        })
        .collect();

    enum HoleProbe {
        Healed { key: String, text: String, fp: u64 },
        AdmitProtected { key: String, fp: u64 },
        Reclassified { key: String, protected: bool, fp: u64 },
        Vanished { key: String },
    }
    // Preflight every read without waiting for a pause: a pause beginning between the
    // guard in retry_holes_in and here must leave the resident and holes untouched, and
    // these reads happen under the non-reentrant resident lock.
    let mut probes = Vec::new();
    for (key, origin, walked_alias) in candidates {
        let path = Path::new(&key);
        let walked = walked_alias.as_deref().unwrap_or(path);
        match stdx::read_gate::read_unless_paused_aliased(path, walked) {
            Ok(Some(bytes)) => {
                // A pending hole is admitted only while its config identity is current.
                if origin == HoleOrigin::Pending && !config_is_current {
                    continue;
                }
                match String::from_utf8(bytes) {
                    Ok(text) => {
                        let fp = crate::graph::scan::fingerprint_of_read(path, text.as_bytes());
                        probes.push(HoleProbe::Healed { key, text, fp });
                    }
                    Err(utf8_err) => {
                        let raw = utf8_err.as_bytes();
                        let protected = bsl_metadata::source_layout::is_protected_module_bytes(raw);
                        let fp = crate::graph::scan::fingerprint_of_read(path, raw);
                        if origin == HoleOrigin::Pending {
                            if protected {
                                probes.push(HoleProbe::AdmitProtected { key, fp });
                            }
                        } else if let Some(fid) = resident
                            .vfs
                            .with_write(|vfs| vfs.file_id(&VfsPath::new(PathBuf::from(&key))))
                        {
                            if base_db::SourceDatabase::file_is_protected(
                                resident.db.database(),
                                fid,
                            ) != protected
                            {
                                probes.push(HoleProbe::Reclassified { key, protected, fp });
                            }
                        }
                    }
                }
            }
            Ok(None) => return (Vec::new(), Vec::new(), Vec::new(), false),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                probes.push(HoleProbe::Vanished { key });
            }
            Err(_) => {} // still unreadable → stays a hole
        }
    }

    let mut reclassified = Vec::new();
    let effects = {
        let vfs = &resident.vfs;
        let db = &mut resident.db;
        let by_path = &mut resident.by_path;
        let holes = &mut resident.holes;
        let mut probes = probes.into_iter();
        let changes = std::iter::from_fn(|| loop {
            let probe = probes.next()?;
            match probe {
                HoleProbe::Vanished { key } => {
                    let file_id = retire_registration(vfs, by_path, &key, true);
                    holes.remove(&key);
                    vanished.push(key);
                    if let Some(file_id) = file_id {
                        return Some(SourceBatchChange::Remove { file_id });
                    }
                }
                HoleProbe::Healed { key, text, fp } => {
                    let vfs_path = VfsPath::new(PathBuf::from(&key));
                    let file_id = vfs.with_write(|vfs| vfs.alloc_file_id(vfs_path.clone()));
                    by_path.insert(key.clone(), file_id);
                    holes.remove(&key);
                    healed.push((key, Some(fp)));
                    return Some(SourceBatchChange::Upsert {
                        file_id,
                        path: vfs_path,
                        source: Some(BatchTextSource::DiskOwned(text)),
                    });
                }
                HoleProbe::AdmitProtected { key, fp } => {
                    let vfs_path = VfsPath::new(PathBuf::from(&key));
                    let file_id = vfs.with_write(|vfs| vfs.alloc_file_id(vfs_path.clone()));
                    by_path.remove(&key);
                    holes.insert(key.clone(), HoleOrigin::Admitted);
                    reclassified.push((key, fp));
                    return Some(SourceBatchChange::Upsert {
                        file_id,
                        path: vfs_path,
                        source: Some(BatchTextSource::ProtectedBinary),
                    });
                }
                HoleProbe::Reclassified { key, protected, fp } => {
                    let vfs_path = VfsPath::new(PathBuf::from(&key));
                    if let Some(file_id) = vfs.with_write(|vfs| vfs.file_id(&vfs_path)) {
                        reclassified.push((key, fp));
                        return Some(SourceBatchChange::Upsert {
                            file_id,
                            path: vfs_path,
                            source: Some(if protected {
                                BatchTextSource::ProtectedBinary
                            } else {
                                BatchTextSource::Unreadable
                            }),
                        });
                    }
                }
            }
        });
        apply_source_batch(db.database_mut(), crate::graph::input::GRAPH_SOURCE_ROOT, changes)
    };

    // The substrate is re-issued for every transition, not just for paths that were
    // never registered. Whether a module's back-link is currently `None` depends on
    // whether a NEIGHBOUR in the same config root drifted while the hole was held —
    // which no per-hole flag can know. Skipping it would leave a healed common module
    // serving ordinary findings forever while its module-level diagnostics stay mute.
    let touched: Vec<PathBuf> = healed
        .iter()
        .map(|(key, _)| key)
        .chain(&vanished)
        .chain(reclassified.iter().map(|(key, _)| key))
        .map(PathBuf::from)
        .filter(|p| project_model::is_substrate_listed_body_path(p))
        .collect();
    let metadata_refreshed = !touched.is_empty();
    // Defer metadata discovery: the tree may still be missing a directory behind another
    // hole, and a point-refresh here would publish a truncated object listing. The drift
    // poller runs a complete walk and refreshes metadata from a readable tree.
    let mut paths = effects.affected_paths;
    paths.extend(healed.iter().map(|(key, _)| PathBuf::from(key)));
    paths.extend(vanished.iter().map(PathBuf::from));
    paths.extend(reclassified.iter().map(|(key, _)| PathBuf::from(key)));
    resident.db.publish_change(effects.changed_file_ids, paths, false);

    (healed, vanished, reclassified, metadata_refreshed)
}

/// Whether a hole's path was already admitted into the resident that owns it.
///
/// Healing an `Admitted` hole returns a file whose membership in this configuration
/// was already asserted; healing a `Pending` one asserts it for the first time and is
/// therefore an admission, gated on the configuration still being current. The
/// distinction is RECORDED when the hole is created because it cannot be derived
/// later: `Vfs` keeps a `FileId` forever, so a deleted-then-recreated path looks
/// exactly like one that was never removed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum HoleOrigin {
    Admitted,
    Pending,
}

/// The built resident database plus the path→FileId index needed to resolve a request
/// path to the Salsa input it set. Held behind the [`std::sync::Mutex`]; reads borrow it,
/// a reload mutates `db` in place.
pub(crate) struct DiagnosticsResident {
    pub(super) dependency_fingerprint: Option<[u8; 32]>,
    pub(super) db: ide_host_core::WorkspaceBackend,
    /// Trims [`Self::trim_after_read`] has run, for a test that every read trims.
    #[cfg(test)]
    pub(super) read_trims: u32,
    /// This resident's OWN pool for the diagnostics fan-out. Dedicated because salsa
    /// attaches at most one database per thread while every job carries its own db
    /// clone: a worker shared with another resident's sweep would be asked to attach a
    /// second database mid-query and panic. Keeping the pool per resident also confines
    /// any salsa query that parallelises internally to this resident's threads.
    ///
    /// Built on the first sweep, not with the resident: a resident that only ever serves
    /// single-file requests — and one rebuilt while the old one still serves — would
    /// otherwise each hold a full pool of idle threads for nothing.
    pub(super) sweep_pool: std::sync::OnceLock<rayon::ThreadPool>,
    /// The VFS pre-seeded with the resident's `.bsl` FileIds and grown by the metadata
    /// bootstrap with the metadata-XML ids. Kept alongside the db so a drift-driven
    /// substrate refresh can intern new composing files onto the same id space without
    /// rebuilding it.
    pub(super) vfs: ResidentVfs,
    /// Canonical-path string → FileId for every SERVED resident `.bsl`. A file whose
    /// bytes could not be read is absent here even though it exists on disk — see
    /// `holes`.
    pub(super) by_path: HashMap<String, FileId>,
    /// Workspace `.bsl` files that exist but could not be read, by the same canonical
    /// key as `by_path`. Doubles as the RETRY LIST: every reconciliation window tries
    /// to re-read them, which is what makes healing independent of both the drift
    /// fingerprint (only `(mtime, len)`) and hub health (a healthy hub runs no scan).
    /// The value records whether the path was ever admitted into THIS resident —
    /// re-admission has to ask the configuration gate, a return to service does not,
    /// and the VFS interner cannot tell the two apart because it never forgets an id.
    pub(super) holes: HashMap<String, HoleOrigin>,
    /// The project's effective diagnostics settings, loaded from `bsl-analyzer.toml` /
    /// `.bsl-analyzer.json` the same way LSP and CLI do — so `file`/`workspace` honour
    /// the project's disabled rules and thresholds, not analyzer defaults.
    pub(super) config: ide::DiagnosticsConfig,
    /// The workspace root the resident was built against — the SAME root the graph build
    /// uses (`source_dir`), so an absolute finding path strips to the graph encoder's rel
    /// and the `method/file/<rel>::<name>` graph bridge resolves.
    pub(super) workspace_root: PathBuf,
    /// The registered source roots, built from the SAME project read that gave this
    /// resident its file universe. A request path is relative to the root that owns it,
    /// and only this table can say which directory that is.
    ///
    /// It is held here, rather than read from the search engine, because the two must not
    /// be able to disagree: the engine's copy is published only after a full cold index
    /// (and never at all if that fails), while `by_path` exists from the moment the
    /// resident does. A table from the other subsystem could name a root whose files this
    /// resident never enumerated — resolution would then point at a file it cannot serve.
    pub(super) workspace_roots: bsl_search::WorkspaceRoots,
    /// `[analysis].diff_base` from the project config; drives the drift-time
    /// rescope so the vendor-diff filter tracks the moving working copy.
    pub(super) diff_base: Option<String>,
    /// Resolved (base, HEAD) OIDs the current scope was built against; the
    /// drift poll rebuilds when the live refs no longer match (ref-only moves).
    pub(super) scope_identity: Option<(String, String)>,
    /// `[analysis].ignored_authors` from the project config, kept for the
    /// drift-time filter rebuild when HEAD moves.
    pub(super) ignored_authors: Vec<String>,
    /// Blame-backed line filter pinned to one HEAD state; `None` when not
    /// configured or when the repository cannot support it (fail-open).
    pub(super) author_filter: Option<std::sync::Arc<vcs::AuthorFilter>>,
    /// Independently reloadable diagnostics-baseline snapshot. It is not a Salsa input.
    pub(super) diagnostics_baseline:
        ide_host_core::diagnostics_baseline::DiagnosticsBaselineSnapshot,
    pub(super) project: project_model::Project,
    /// Resident generation at which `warm_module_members` completed without cancellation.
    /// Avoids re-walking every workspace file (and evicting interactive caches via
    /// `trim_deep`) on repeated `graph resolve` / `symbol_info` calls at the same revision.
    pub(super) module_members_warm_gen: Option<u64>,
    /// Resident generation at which `warm_name_indexes` completed without cancellation.
    /// Avoids re-walking every workspace file and wiping warm interactive caches on
    /// repeated `references` calls at the same revision.
    pub(super) name_indexes_warm_gen: Option<u64>,
}

impl DiagnosticsResident {
    pub(crate) fn diagnostics_baseline(
        &self,
    ) -> &ide_host_core::diagnostics_baseline::DiagnosticsBaselineSnapshot {
        &self.diagnostics_baseline
    }

    /// The file a request names, given the root its path is spelled against.
    ///
    /// The rule itself is shared with every other file-addressed tool
    /// ([`crate::tools::file_request::resolve_rooted_path`]); the resident holds nothing but
    /// the table it is applied to. Two readings of one pair would address two files while
    /// reporting the same address.
    pub(crate) fn resolve_rooted_path(
        &self,
        root_id: Option<&str>,
        path: &Path,
    ) -> Result<PathBuf, crate::tools::file_request::RootedPathError> {
        crate::tools::file_request::resolve_rooted_path(&self.workspace_roots, root_id, path)
    }

    /// Resolve a request path to the resident FileId, canonicalising it the same way
    /// the loader did. A relative path is resolved against the workspace root (not the
    /// process CWD), so `diagnostics file` works regardless of where the server was
    /// started. `None` when the path is not a resident workspace `.bsl`.
    pub(crate) fn file_id_for(&self, path: &Path) -> Option<FileId> {
        let resolved;
        let abs: &Path = if path.is_absolute() {
            path
        } else {
            resolved = self.workspace_root.join(path);
            &resolved
        };
        self.by_path.get(&canonical_key(abs)).copied()
    }

    /// Whether `path` is a workspace `.bsl` that exists but could not be read.
    ///
    /// Callers that get `None` from [`Self::file_id_for`] must ask this before
    /// answering "not a workspace file": for a hole that answer is a lie about an
    /// existing file, and replacing the old lie ("the file is clean") with a new one
    /// is not the point of holding it out of service.
    pub(crate) fn is_unread(&self, path: &Path) -> bool {
        self.hole_key_of(path).is_some()
    }

    /// The hole this path names, in the spelling the hole list is keyed by; `None` when the
    /// path is not being held out of service. One resolution for both questions: a caller
    /// that heals what an answer calls unreadable has to name the same file.
    pub(super) fn hole_key_of(&self, path: &Path) -> Option<String> {
        let resolved;
        let abs: &Path = if path.is_absolute() {
            path
        } else {
            resolved = self.workspace_root.join(path);
            &resolved
        };
        let key = canonical_key(abs);
        self.holes.contains_key(&key).then_some(key)
    }

    /// How many workspace `.bsl` files exist but could not be read.
    pub(crate) fn unread_count(&self) -> usize {
        self.holes.len()
    }

    /// Whether the VFS interner already holds an id for `path`.
    ///
    /// Test-only, and deliberately so: it is the ONLY way to tell "not registered"
    /// from "registered but filtered out downstream", and those two states differ by
    /// whether a later query panics.
    #[cfg(test)]
    pub(super) fn vfs_file_id_for_test(&self, path: &Path) -> Option<FileId> {
        use ide_host_core::VfsWrite;
        self.vfs.with_write(|vfs| vfs.file_id(&VfsPath::new(path.to_path_buf())))
    }

    /// Whether the source root still maps `file_id` to a path.
    ///
    /// Test-only. The file-set entry is what a removal must actually retract: the
    /// interner keeps the id regardless, and a deleted file disappears from metadata
    /// discovery on its own — so neither of those can tell a complete removal from a
    /// partial one.
    #[cfg(test)]
    pub(super) fn file_set_has_for_test(&self, file_id: FileId) -> bool {
        use base_db::SourceDatabase;
        let db = self.db.database();
        db.source_root_input(crate::graph::input::GRAPH_SOURCE_ROOT)
            .root(db)
            .file_set()
            .path_for_file(&file_id)
            .is_some()
    }

    /// The workspace root the resident was built against (the graph's `source_dir`),
    /// used to bridge findings to durable `method/file/<rel>::<name>` graph ids.
    pub(crate) fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    pub(crate) fn project(&self) -> &project_model::Project {
        &self.project
    }

    /// This resident's own root table — the one its files were enumerated under, so a
    /// location built from it addresses a file this resident can actually serve.
    pub(crate) fn workspace_roots(&self) -> &bsl_search::WorkspaceRoots {
        &self.workspace_roots
    }

    /// An `Analysis` view over a cloned db handle. The clone shares the Salsa storage
    /// (memo/LRU cache), and is dropped before the read guard is released.
    pub(crate) fn analysis(&self) -> Analysis {
        self.db.analysis()
    }

    pub(super) fn disk_missing_counter(&self) -> std::sync::Arc<std::sync::atomic::AtomicU64> {
        base_db::SourceDatabase::disk_missing_counter(self.db.analysis().database())
    }

    /// Run `f` while `file_id` reads as `text`, and put the file back afterwards.
    ///
    /// The text is an in-memory overlay on the master handle: nothing touches the disk,
    /// the generation is not bumped and no change is published, so neither the drift
    /// fingerprint nor a subscriber ever sees it. The caller holds the resident lock for
    /// the whole call, which is what keeps every other reader away from the overlaid
    /// state; the restore runs on unwind too, so a cancelled or panicking `f` cannot
    /// leave the overlay behind.
    ///
    /// A disk-backed file goes back to its disk revision. Its overlay input is emptied
    /// first: the input outlives its removal from the file table, and without that it
    /// would keep the whole overlaid text alive for the life of the database.
    pub(crate) fn with_text_overlay<R>(
        &mut self,
        file_id: FileId,
        text: &str,
        f: impl FnOnce(&Self) -> R,
    ) -> R {
        use base_db::SourceDatabase;

        self.module_members_warm_gen = None;
        self.name_indexes_warm_gen = None;
        let db = self.db.database_mut();
        let original_overlay = db.try_file_text(file_id).map(|input| input.text(db).to_string());
        let original_revision =
            db.try_file_revision_input(file_id).map(|revision| revision.revision(db));
        db.set_file_text(file_id, text);

        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&*self)));

        let db = self.db.database_mut();
        match (original_overlay, original_revision) {
            (Some(original), _) => db.set_file_text(file_id, &original),
            (None, Some(revision)) => {
                db.set_file_text(file_id, "");
                db.set_file_revision_from_disk(file_id, revision);
            }
            // Every served file has a revision; a file without one was never registered,
            // and an empty overlay is what an unregistered file reads as anyway.
            (None, None) => db.set_file_text(file_id, ""),
        }
        outcome.unwrap_or_else(|payload| std::panic::resume_unwind(payload))
    }

    /// Test-only access for root-scoped metadata and cancellation cases. Borrowed under
    /// the state lock, so the borrow cannot outlive the read and a reload cannot alias it.
    #[cfg(test)]
    pub(crate) fn db(&self) -> &RootDatabaseImpl {
        &self.db
    }

    #[cfg(test)]
    pub(crate) fn db_mut(&mut self) -> &mut RootDatabaseImpl {
        &mut self.db
    }

    /// Every served file, with the absolute path it was indexed under.
    ///
    /// The spelling matters: it is the CANONICAL one, and the attributor that
    /// mints published pairs asks both spellings — so a caller narrowing by root
    /// gets the files this resident actually holds, not the ones a declared
    /// prefix would have matched.
    pub(crate) fn files(&self) -> impl Iterator<Item = (&Path, FileId)> + '_ {
        self.by_path.iter().map(|(path, file_id)| (Path::new(path.as_str()), *file_id))
    }

    pub(crate) fn file_count(&self) -> usize {
        self.by_path.len()
    }

    /// The project's effective diagnostics config, the single source of truth shared
    /// with LSP and CLI. `file` and `workspace` analyse against this, never defaults.
    pub(crate) fn config(&self) -> &ide::DiagnosticsConfig {
        &self.config
    }

    /// Whether `path` has any line in the vendor-diff analysis scope. Resolves
    /// the path the same way [`Self::file_id_for`] does (relative → workspace
    /// root, canonicalised). `true` when no scope is configured.
    pub(crate) fn path_in_scope(&self, path: &Path) -> bool {
        let Some(scope) = self.config.scope.as_ref() else { return true };
        scope.is_file_in_scope(&self.abs_path_for(path))
    }

    /// The blame-backed `ignored_authors` filter, when active.
    pub(crate) fn author_filter(&self) -> Option<&std::sync::Arc<vcs::AuthorFilter>> {
        self.author_filter.as_ref()
    }

    /// Resolve a request path to the absolute canonical form the resident and
    /// the git workdir agree on.
    pub(crate) fn abs_path_for(&self, path: &Path) -> PathBuf {
        let abs =
            if path.is_absolute() { path.to_path_buf() } else { self.workspace_root.join(path) };
        abs.canonicalize().unwrap_or(abs)
    }
}

/// Build the `ignored_authors` blame filter for `root`. `None` — with a
/// warning — when the repository cannot support attribution (missing, bare,
/// shallow, unborn HEAD): MCP fails open and reports everything, matching the
/// scope policy; only the CLI treats these as hard errors.
pub(crate) fn build_author_filter(
    root: &Path,
    authors: &[String],
) -> Option<std::sync::Arc<vcs::AuthorFilter>> {
    if authors.is_empty() {
        return None;
    }
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    match vcs::AuthorFilter::new(&root, authors.to_vec()) {
        Ok(filter) => {
            tracing::info!(
                authors = authors.len(),
                head = %filter.head_identity(),
                "ignored-authors filter active"
            );
            Some(std::sync::Arc::new(filter))
        }
        Err(error) => {
            tracing::warn!(%error, "ignored-authors filter unavailable; reporting all findings");
            None
        }
    }
}

/// The scope whose line gate a computation under `snapshot` defers, or `None` when it keeps
/// the ordinary one.
///
/// A baseline numbers repeated findings over the whole file, so a snapshot that can change
/// the set is handed every finding and the scope's lines are cut after its classification.
/// `Disabled` and `Error` cannot change it, and keep the ordinary scoped computation.
pub(crate) fn deferred_scope<'a>(
    config: &'a ide::DiagnosticsConfig,
    snapshot: &ide_host_core::diagnostics_baseline::DiagnosticsBaselineSnapshot,
) -> Option<&'a base_db::AnalysisScope> {
    config.scope.as_deref().filter(|_| snapshot.affects_diagnostics())
}

/// The configuration a computation under `late_scope` runs with: the line gate deferred
/// exactly when there is a scope to apply afterwards.
pub(crate) fn computation_config<'a>(
    config: &'a ide::DiagnosticsConfig,
    late_scope: Option<&base_db::AnalysisScope>,
) -> std::borrow::Cow<'a, ide::DiagnosticsConfig> {
    match late_scope {
        Some(_) => std::borrow::Cow::Owned(ide::DiagnosticsConfig {
            defer_scope_line_gate: true,
            ..config.clone()
        }),
        None => std::borrow::Cow::Borrowed(config),
    }
}

/// Whether a diagnostic on `range` survives the author filter: any covered
/// line kept → survives. Uses the scope-gate line mapping (half-open range →
/// last line from `end - 1`, empty range anchors at `start`).
pub(crate) fn diagnostic_survives_authors(
    keep: &vcs::LineKeep,
    index: &line_index::LineIndex,
    range: syntax::TextRange,
) -> bool {
    let start = index.line_col(range.start()).line;
    let end_offset =
        if range.is_empty() { range.start() } else { range.end() - line_index::TextSize::from(1) };
    let end = index.line_col(end_offset).line;
    // Blame numbers lines as git does, by `\n` alone.
    keep.range_survives(index.lf_line(start) + 1, index.lf_line(end) + 1)
}

/// Drop diagnostics attributed to ignored authors, counting what was dropped.
/// Any blame failure keeps the file's findings intact (fail-open) — MCP must
/// degrade to noise, never to silence.
fn filter_by_author(
    analysis: &Analysis,
    file_id: FileId,
    path: Option<&Path>,
    filter: &vcs::AuthorFilter,
    diagnostics: Vec<ide::Diagnostic>,
    ignored: &std::sync::atomic::AtomicUsize,
) -> Vec<ide::Diagnostic> {
    let Some(path) = path else { return diagnostics };
    let text = analysis.file_text(file_id);
    match filter.lines_kept_cached(path, text.as_bytes()) {
        Ok(keep) => {
            if keep.ignored_line_count() == 0 {
                return diagnostics;
            }
            let index = line_index::LineIndex::new(&text);
            let before = diagnostics.len();
            let kept: Vec<_> = diagnostics
                .into_iter()
                .filter(|d| diagnostic_survives_authors(&keep, &index, d.range))
                .collect();
            ignored.fetch_add(before - kept.len(), std::sync::atomic::Ordering::Relaxed);
            kept
        }
        Err(error) => {
            tracing::warn!(%error, "blame failed; keeping every finding for the file");
            diagnostics
        }
    }
}

/// Compute the vendor-diff scope for `root` against `base` (workdir mode, so
/// uncommitted and untracked edits count as changed), plus the resolved
/// (base, HEAD) identity the drift poll compares against. Scope `None` — and
/// a warning — when the repo or ref cannot be resolved: MCP fails open,
/// matching LSP.
pub(crate) type ScopeBuild =
    (Option<std::sync::Arc<base_db::AnalysisScope>>, Option<(String, String)>);

pub(crate) fn build_scope(root: &Path, base: &str) -> ScopeBuild {
    try_build_scope(root, base).unwrap_or((None, None))
}

pub(super) fn try_build_scope(root: &Path, base: &str) -> Option<ScopeBuild> {
    if stdx::read_gate::is_paused(root)
        && stdx::read_gate::wait_until_open(root, &|| false) == stdx::read_gate::Wait::Cancelled
    {
        return None;
    }
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    if stdx::read_gate::is_paused(&root)
        && stdx::read_gate::wait_until_open(&root, &|| false) == stdx::read_gate::Wait::Cancelled
    {
        return None;
    }
    let identity = vcs::scope_ref_identity(&root, base).ok();
    match vcs::generate_workdir_diff_report(&root, base, true) {
        Ok(diff) => {
            let scope = std::sync::Arc::new(base_db::AnalysisScope::from_report(
                diff.report.base_ref,
                &diff.workdir,
                diff.report.files.into_iter().map(|(path, change)| (path, change.hunks)),
            ));
            tracing::info!(
                base,
                files_in_scope = scope.in_scope_file_count(),
                "vendor-diff analysis scope active"
            );
            Some((Some(scope), identity))
        }
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::Interrupted) =>
        {
            None
        }
        Err(error) => {
            tracing::warn!(base, %error, "vendor-diff scope unavailable; analyzing everything");
            Some((None, identity))
        }
    }
}

/// Files and source bytes one sweep chunk hands to the pool before the memo caches
/// are trimmed. The in-chunk working set is the sweep's peak memory and scales with
/// the chunk's bytes, so both are capped (the CLI `analyze` discipline); the sweep
/// answers the same union whatever the chunking.
const SWEEP_CHUNK: stdx::batch::BatchBudget =
    stdx::batch::BatchBudget::files(500).with_bytes(32 << 20);

/// Diagnostics sweeps hold full lowering, inference, dataflow and SDBL HIR memos for
/// every file in the chunk until the deep trim runs, so a tighter source-byte cap
/// bounds the per-chunk RAM peak while keeping the same file-count boundary.
const DIAGNOSTICS_SWEEP_CHUNK: stdx::batch::BatchBudget =
    stdx::batch::BatchBudget::files(SWEEP_CHUNK.max_files).with_bytes(16 << 20);

impl DiagnosticsResident {
    /// Evict memos beyond their interactive caps and drop the parser's thread-local
    /// green-node caches on the sweep pool. The freed pages are left to the allocator:
    /// the next chunk reuses them, and an explicit purge here would only make it fault
    /// them back in. Needs `&mut`: salsa's trim takes the exclusive handle and waits
    /// for the chunk's worker clones, which the pool has already dropped by the time
    /// this runs.
    fn trim_between_chunks(&mut self) {
        self.db.enforce_lru();
        self.clear_pool_node_caches();
    }

    /// The diagnostics sweep's trim, after each of its chunks and at its end: the swept
    /// files are batch working set nothing will read again, so the heavy per-file
    /// chains go down to the small sweep caps instead of pinning a full interactive
    /// window of them, and the freed pages go back to the system. Left to the
    /// allocator between chunks, that window stays resident under the next chunk's
    /// working set and sets the peak of the whole sweep.
    fn trim_swept(&mut self) {
        #[cfg(test)]
        sweep_probe::record_deep_trim();
        self.trim_deep();
    }

    /// Deep LRU trim + pool node-cache clear + allocator purge without touching the
    /// diagnostics-sweep test probe. Used after whole-workspace warm-ups and multi-chunk
    /// reference walks so transient batch memos and dirty jemalloc pages do not stay
    /// resident under later requests.
    pub(crate) fn trim_deep(&mut self) {
        ide::sweep_lru_deep(&mut self.db);
        self.clear_pool_node_caches();
        profile::purge_allocator();
    }

    /// Warm the per-file halves of the name indexes the `references` tool reads, in
    /// chunks with a trim between them. The indexes are one query each over every
    /// workspace file, so a cold one would otherwise parse the whole workspace inside
    /// the request and keep every syntax tree until it answers; warmed this way, the
    /// trees of a chunk go at its end and only the small per-file memos stay.
    pub(crate) fn warm_name_indexes(&mut self, cancel: &RequestCancel) {
        let generation = self.db.snapshot().generation;
        if self.name_indexes_warm_gen == Some(generation) {
            return;
        }
        if self.warm_per_file(cancel, |analysis, file_id| analysis.warm_name_indexes(&[file_id]))
            && self.by_path.len() <= 65_536
        {
            self.name_indexes_warm_gen = Some(generation);
            self.module_members_warm_gen = Some(generation);
        }
    }

    /// Warm only the symbol trees `module_members` folds — what `graph resolve` and a
    /// `symbol_info` miss read through `lookup_names`. The name sets `references`
    /// also needs are left cold: they are read by nothing on these paths and hold
    /// hundreds of megabytes on a large workspace.
    pub(crate) fn warm_module_members(&mut self, cancel: &RequestCancel) {
        let generation = self.db.snapshot().generation;
        if self.module_members_warm_gen == Some(generation) {
            return;
        }
        if self.warm_per_file(cancel, |analysis, file_id| analysis.warm_module_members(&[file_id]))
            && self.by_path.len() <= 65_536
        {
            self.module_members_warm_gen = Some(generation);
        }
    }

    /// Run `job` over every resident file, in chunks with a trim between them. The
    /// pool discipline is the sweep's: each job on its own db clone, registered with
    /// the request's cancellation, nested parallelism refused. A cancelled request
    /// returns `false` without the trim: the trees it leaves go with the read's own trim.
    fn warm_per_file(
        &mut self,
        cancel: &RequestCancel,
        job: impl Fn(&Analysis, FileId) + Send + Sync,
    ) -> bool {
        use rayon::prelude::*;
        use std::panic::AssertUnwindSafe;

        // Owned paths, not borrows of the table: the trim between chunks takes the
        // resident mutably.
        let mut files: Vec<(FileId, String)> =
            self.by_path.iter().map(|(path, id)| (*id, path.clone())).collect();
        files.sort_by_key(|(id, _)| id.0);
        let chunks = stdx::batch::chunks_by_budget(
            &files,
            |(_, path)| std::fs::metadata(path).map_or(0, |meta| meta.len()),
            SWEEP_CHUNK,
        );
        for &chunk in &chunks {
            if cancel.is_cancelled() {
                return false;
            }
            let seed = SweepWorker::new(self.db.database().clone());
            let job = &job;
            let outcome = self.sweep_pool.get_or_init(build_sweep_pool).install(move || {
                chunk.par_iter().try_for_each_with(seed, |worker, (file_id, _)| {
                    let file_id = *file_id;
                    let _no_nesting = stdx::par_guard::enter_no_nested_parallelism();
                    if !worker.registered {
                        cancel.register(salsa::Database::cancellation_token(
                            worker.analysis.database(),
                        ));
                        worker.registered = true;
                    }
                    if cancel.is_cancelled() {
                        return Err(salsa::Cancelled::Local);
                    }
                    salsa::Cancelled::catch(AssertUnwindSafe(|| job(&worker.analysis, file_id)))
                })
            });
            match outcome {
                Ok(()) => {}
                Err(salsa::Cancelled::Local) => return false,
                Err(other) => std::panic::resume_unwind(Box::new(other)),
            }
            self.trim_between_chunks();
        }
        if chunks.len() > 1 {
            self.trim_deep();
        }
        true
    }

    /// Run `f` on a database handle this request owns: the handle is cloned here, its
    /// token registered with the request's cancellation, and it is dropped when `f`
    /// returns or unwinds — so a trim that follows never waits on it. A request cancelled
    /// before `f` starts unwinds at once, as [`super::ResidentSession::read`] does.
    pub(crate) fn with_request_handle<T>(
        &self,
        cancel: &RequestCancel,
        f: impl FnOnce(&Self, &Analysis) -> T,
    ) -> T {
        if cancel.is_cancelled() {
            std::panic::resume_unwind(Box::new(salsa::Cancelled::Local));
        }
        let analysis = self.analysis();
        cancel.register(salsa::Database::cancellation_token(analysis.database()));
        analysis.attached(|analysis| f(self, analysis))
    }

    /// Run `job` over `files` in order, on the calling thread, in chunks with a trim
    /// between them: what one file's job memoises — its syntax tree, lowered bodies,
    /// inference — goes with its chunk instead of staying until the read ends. Each
    /// chunk runs on a request handle of its own ([`Self::with_request_handle`]), and
    /// the handle is gone by the time the trim takes the exclusive one. The files are
    /// weighed the way the warm-up weighs them, by their size on disk. Cancellation is
    /// observed at every file boundary and unwinds the whole walk, past the trim of the
    /// chunk in progress and past the read's own trim, which runs only after a read
    /// returns: what the cancelled chunk memoised stays live, bounded by one chunk,
    /// until the next completed read trims. The results come back in the order of
    /// `files`.
    pub(crate) fn walk_files_in_chunks<T>(
        &mut self,
        cancel: &RequestCancel,
        files: &[FileId],
        job: impl Fn(&Analysis, FileId) -> T,
    ) -> Vec<T> {
        self.walk_files_in_chunks_with_probe(cancel, files, job, |_| {})
    }

    fn walk_files_in_chunks_with_probe<T>(
        &mut self,
        cancel: &RequestCancel,
        files: &[FileId],
        job: impl Fn(&Analysis, FileId) -> T,
        mut before_trim: impl FnMut(&mut RootDatabaseImpl),
    ) -> Vec<T> {
        let weighed: Vec<(FileId, u64)> = {
            let path_of: HashMap<FileId, &str> =
                self.by_path.iter().map(|(path, id)| (*id, path.as_str())).collect();
            files
                .iter()
                .map(|id| {
                    let bytes = path_of
                        .get(id)
                        .map_or(0, |path| std::fs::metadata(path).map_or(0, |meta| meta.len()));
                    (*id, bytes)
                })
                .collect()
        };
        let chunks = stdx::batch::chunks_by_budget(&weighed, |(_, bytes)| *bytes, SWEEP_CHUNK);
        let multi_chunk = chunks.len() > 1;
        let mut out = Vec::with_capacity(files.len());
        for chunk in chunks {
            self.with_request_handle(cancel, |_, analysis| {
                for (file_id, _) in chunk {
                    salsa::Database::unwind_if_revision_cancelled(analysis.database());
                    out.push(job(analysis, *file_id));
                }
            });
            before_trim(&mut self.db);
            self.trim_between_chunks();
            if multi_chunk {
                profile::purge_allocator();
            }
        }
        out
    }

    /// Parallel counterpart of [`Self::walk_files_in_chunks`] for independent per-file
    /// jobs (such as `references`). Small file sets stay serial to avoid thread-pool
    /// overhead; larger sets fan out each chunk over [`Self::sweep_pool`] with the same
    /// cancellation discipline, nested-parallelism guard, configuration warm-up, and
    /// inter-chunk interactive trim. Results come back in the exact order of `files`.
    pub(crate) fn walk_files_in_chunks_parallel<T: Send>(
        &mut self,
        cancel: &RequestCancel,
        files: &[FileId],
        job: impl Fn(&Analysis, FileId) -> T + Send + Sync,
    ) -> Vec<T> {
        use rayon::prelude::*;
        use std::panic::AssertUnwindSafe;

        const PARALLEL_THRESHOLD: usize = 8;
        if files.len() <= PARALLEL_THRESHOLD {
            return self.walk_files_in_chunks(cancel, files, job);
        }

        let weighed: Vec<(FileId, u64)> = {
            let path_of: HashMap<FileId, &str> =
                self.by_path.iter().map(|(path, id)| (*id, path.as_str())).collect();
            files
                .iter()
                .map(|id| {
                    let bytes = path_of
                        .get(id)
                        .map_or(0, |path| std::fs::metadata(path).map_or(0, |meta| meta.len()));
                    (*id, bytes)
                })
                .collect()
        };
        let chunks = stdx::batch::chunks_by_budget(&weighed, |(_, bytes)| *bytes, SWEEP_CHUNK);
        let multi_chunk = chunks.len() > 1;
        let mut out = Vec::with_capacity(files.len());
        for chunk in chunks {
            if cancel.is_cancelled() {
                std::panic::resume_unwind(Box::new(salsa::Cancelled::Local));
            }
            let mut seed = SweepWorker::new(self.db.database().clone());
            cancel.register(salsa::Database::cancellation_token(seed.analysis.database()));
            seed.registered = true;
            seed.analysis.warm_configuration_inventory();
            let job = &job;
            let outcome: Result<Vec<T>, salsa::Cancelled> =
                self.sweep_pool.get_or_init(build_sweep_pool).install(move || {
                    chunk
                        .par_iter()
                        .map_with(seed, |worker, (file_id, _)| {
                            let _no_nesting = stdx::par_guard::enter_no_nested_parallelism();
                            if !worker.registered {
                                cancel.register(salsa::Database::cancellation_token(
                                    worker.analysis.database(),
                                ));
                                worker.registered = true;
                            }
                            if cancel.is_cancelled() {
                                return Err(salsa::Cancelled::Local);
                            }
                            salsa::Cancelled::catch(AssertUnwindSafe(|| {
                                job(&worker.analysis, *file_id)
                            }))
                        })
                        .collect()
                });
            match outcome {
                Ok(chunk_out) => out.extend(chunk_out),
                Err(other) => std::panic::resume_unwind(Box::new(other)),
            }
            self.trim_between_chunks();
            if multi_chunk {
                profile::purge_allocator();
            }
        }
        out
    }

    fn clear_pool_node_caches(&self) {
        syntax::clear_shared_node_cache();
        if let Some(pool) = self.sweep_pool.get() {
            pool.broadcast(|_| syntax::clear_shared_node_cache());
        }
    }

    /// Trim the memo caches to their interactive caps after one served read. A
    /// request leaves its file's syntax tree, lowered bodies and inference memoised,
    /// and nothing else moves the revision, so without this every file an agent ever
    /// asked about would stay resident; with it the resident holds at most the caps'
    /// worth of recent files, and a repeat request on one of them is still a cache
    /// hit. Evicting nothing costs nothing, and the freed pages go back to the OS on
    /// the allocator's own decay rather than by a purge here, whose walk of every
    /// arena grows with the heap and would be paid on every request. Called by the
    /// lifecycle after the read's closure returned and its database clone was dropped,
    /// under the resident lock. The parser cache cleared here is the calling thread's:
    /// a request's parse runs on the thread that serves it, and a blocking-pool thread
    /// that falls idle takes its cache with it.
    pub(super) fn trim_after_read(&mut self) {
        self.db.enforce_lru();
        syntax::clear_shared_node_cache();
        #[cfg(test)]
        {
            self.read_trims += 1;
        }
    }
}

impl DiagnosticsResident {
    /// Workspace-wide diagnostics aggregated per code (the `workspace` action). Runs
    /// rayon over per-worker db clones (shared Salsa storage, the CLI `analyze`
    /// discipline). The caller MUST hold the state lock for the whole sweep so no
    /// reload mutates the master db mid-flight — that would cancel the cloned queries.
    /// Bounded by `opts.max_files` over a stable FileId order, so a cap is deterministic.
    ///
    /// `cancel` is the sweep's cancellation bridge: each worker registers its clone's
    /// salsa token before its first query, so `cancel_all` unwinds in-flight queries at
    /// their next salsa boundary and the file-boundary check skips the rest. Only
    /// worker-clone tokens are ever cancelled — the master db handle stays untouched,
    /// so concurrent `diagnostics` calls and later sweeps are unaffected.
    pub(crate) fn workspace_aggregates(
        &mut self,
        config: &ide::DiagnosticsConfig,
        opts: &SweepOptions,
        cancel: &RequestCancel,
    ) -> WorkspaceSweep {
        use rayon::prelude::*;
        use std::collections::HashSet;
        use std::panic::AssertUnwindSafe;

        let lacks_owning_configuration = {
            let snapshot = self.db.workspace_configs_snapshot();
            !snapshot.has_base() && snapshot.has_externals()
        };

        // Vendor-diff file-gate: unchanged-vs-base files are excluded up front so the
        // sweep never walks thousands of files whose report is guaranteed empty;
        // `files_out_of_scope` keeps the coverage bookkeeping honest about the gap.
        // The workers below observe cancellation through their own salsa handles, but
        // this selection runs before the first of them exists — and with `max_files` at
        // zero no worker runs at all. Left unchecked, a cancelled sweep would walk and
        // sort the whole workspace under the resident lock for an answer nobody reads.
        //
        // It stops the way the sweep stops everywhere else — an empty report marked
        // cancelled — and not by unwinding: a sweep that reports what it managed is
        // this call's whole shape, and the coverage numbers beside it stay honest.
        if cancel.is_cancelled() {
            let baseline = self.diagnostics_baseline.error_summary().unwrap_or_else(|| match self
                .diagnostics_baseline
                .project_path()
            {
                Some(path) => ide::diagnostics_baseline::DiagnosticsBaselineSummary::interrupted(
                    Some(path.to_owned()),
                ),
                None => ide::diagnostics_baseline::DiagnosticsBaselineSummary::disabled(),
            });
            return WorkspaceSweep::nothing_swept(
                self.by_path.len() + self.holes.len(),
                self.holes.len(),
                baseline,
                self.diagnostics_baseline.epoch().to_owned(),
                lacks_owning_configuration,
            );
        }
        let mut files: Vec<FileId> = Vec::with_capacity(self.by_path.len());
        let mut files_out_of_scope = 0usize;
        for (path, file_id) in &self.by_path {
            if config.scope.as_ref().is_none_or(|s| s.is_file_in_scope(Path::new(path))) {
                files.push(*file_id);
            } else {
                files_out_of_scope += 1;
            }
        }
        files.sort_by_key(|f| f.0);
        // Holes stay in the DENOMINATOR. They are not served, so they cannot be swept,
        // but shrinking the total would make an existing workspace file simply absent
        // from the coverage bookkeeping — the one thing `files_out_of_scope` exists to
        // prevent for the skips beside it.
        let files_total = self.by_path.len() + self.holes.len();
        let in_scope = files.len();
        let truncated = in_scope > opts.max_files;
        let swept = &files[..opts.max_files.min(in_scope)];

        let path_of: HashMap<FileId, String> =
            self.by_path.iter().map(|(path, id)| (*id, path.clone())).collect();
        // `by_path` keys are canonical, so the root must be too: given a workspace root
        // through a symlink, a literal strip fails for EVERY file and the baseline stops
        // matching wholesale.
        let workspace_root =
            self.workspace_root.canonicalize().unwrap_or_else(|_| self.workspace_root.clone());
        if let Some(error) = self.diagnostics_baseline.error_summary() {
            return WorkspaceSweep {
                aggregates: Vec::new(),
                files_swept: 0,
                files_total,
                files_out_of_scope,
                files_unread: self.holes.len(),
                files_incomplete: 0,
                findings_ignored_by_author: 0,
                author_head: self.author_filter.as_ref().map(|filter| filter.short_identity()),
                truncated,
                cancelled: false,
                baseline: error,
                baseline_epoch: self.diagnostics_baseline.epoch().to_owned(),
                lacks_owning_configuration,
            };
        }

        // Compute the unfiltered candidates in parallel. Baseline classification happens
        // before severity/code/author shaping, so those presentation filters cannot hide
        // a new finding or manufacture a resolved entry.
        // The last member is whether the analysis that produced the candidates ran to
        // completion; a withheld file contributes none. It travels with the result
        // instead of filtering it: the counters and the coverage set below read both.
        type Candidate =
            ide::diagnostics_baseline::BaselineDiagnosticCandidate<(FileId, ide::Diagnostic, bool)>;
        let late_scope = deferred_scope(config, &self.diagnostics_baseline);
        let computation_config = computation_config(config, late_scope);
        let computation_config = computation_config.as_ref();
        // The pool takes an owned db clone: `&self` is not `Sync` (the resident holds a
        // `RefCell` VFS), and each worker clones its own handle from this seed anyway.
        // Borrow what the jobs read, so `move` takes the references and leaves the values
        // to the code after the sweep.
        let path_of = &path_of;
        let workspace_root = &workspace_root;
        // The files go through the pool in chunks, and the resident's memo caches are
        // trimmed between chunks: salsa evicts beyond a query's `lru` cap only at a
        // revision boundary or on an explicit trim, and a sweep never moves the
        // revision, so one pass over thousands of files would otherwise keep every
        // file's syntax tree, lowered bodies and inference resident at once (the CLI
        // `analyze` chunk discipline). Chunking changes nothing in the answer — the
        // aggregates are a union over files — only how many files' working set is
        // live at a time. Nothing to sweep makes no chunk and so raises no pool:
        // building one costs a thread per core, and a request that asked for no files
        // must not pay for it under the resident lock.
        let mut prepared: Vec<Option<(Vec<Candidate>, bool)>> = Vec::with_capacity(swept.len());
        let chunks = stdx::batch::chunks_by_budget(
            swept,
            |file_id| {
                path_of
                    .get(file_id)
                    .and_then(|path| std::fs::metadata(path).ok())
                    .map_or(0, |meta| meta.len())
            },
            DIAGNOSTICS_SWEEP_CHUNK,
        );
        // Form modules check method use against the handler names other modules bind by
        // string — a fold over every file of the source root. Asked first from inside a
        // chunk, the fold scans those files on one worker while the chunk's form modules
        // wait for it; built here, its per-file work spreads over the pool (the CLI
        // `analyze` discipline). The trees of the files it lowers fit the interactive
        // parse window, so only the deep trim drops them before the first chunk grows
        // its own working set. Only a form module reads the fold: a selection without
        // one would pay for the whole build and ask for none of it.
        let reads_the_fold = |file_id: &FileId| {
            path_of.get(file_id).is_some_and(|path| {
                ide::get_module_type_from_uri(path) == Some(bsl_metadata::ModuleType::FormModule)
            })
        };
        if !cancel.is_cancelled()
            && config.any_enabled(ide::FOREIGN_HANDLER_BINDINGS_READERS)
            && swept.iter().any(reads_the_fold)
        {
            #[cfg(test)]
            sweep_probe::record_fold_warm();
            #[cfg(test)]
            let origin = std::thread::current().id();
            let db = self.db.database().clone();
            cancel.register(salsa::Database::cancellation_token(&db));
            // The per-file work runs on handles of its own, which the token registered
            // above does not reach: the request's flag, asked before each file, is what
            // stops it.
            let keep_going = || {
                #[cfg(test)]
                sweep_probe::fold_file_asked(origin);
                !cancel.is_cancelled()
            };
            // A build that does not finish is not the sweep's failure: the form module
            // that asks for the fold in its chunk meets the same cancellation or panic
            // at its own boundary, as it would without the warm-up.
            let _ = self.sweep_pool.get_or_init(build_sweep_pool).install(move || {
                std::panic::catch_unwind(AssertUnwindSafe(|| {
                    db.prime_foreign_handler_bindings_while(base_db::BSL_SOURCE_ROOT, keep_going)
                }))
            });
            self.trim_swept();
        }
        for &chunk in &chunks {
            if cancel.is_cancelled() {
                prepared.extend(chunk.iter().map(|_| None));
                continue;
            }
            let mut seed = SweepWorker::new(self.db.database().clone());
            // Warm the configuration inventory HERE, before the pool opens: a job that
            // first-loads a config root fans out over the loader's own rayon scope, parks,
            // and can steal a sibling job carrying a different db clone onto this thread.
            // Per chunk, not once per sweep: the trim between chunks can leave it cold.
            // Registered like any worker, so a cancellation arriving mid-warm unwinds it too.
            #[cfg(test)]
            sweep_probe::record_warm();
            cancel.register(salsa::Database::cancellation_token(seed.analysis.database()));
            seed.registered = true;
            seed.analysis.warm_configuration_inventory();
            let chunk_results: Vec<Option<(Vec<Candidate>, bool)>> =
                self.sweep_pool.get_or_init(build_sweep_pool).install(move || {
                    chunk
                        .par_iter()
                        .map_with(seed, |worker, &file_id| {
                            // Belt-and-suspenders behind the warm-up: should a query still reach an
                            // internally parallel path, it runs serially instead of stealing a
                            // sibling job and attaching a second database to this thread.
                            let _no_nesting = stdx::par_guard::enter_no_nested_parallelism();
                            #[cfg(test)]
                            sweep_probe::record_job(worker.origin);
                            if !worker.registered {
                                cancel.register(salsa::Database::cancellation_token(
                                    worker.analysis.database(),
                                ));
                                worker.registered = true;
                            }
                            if cancel.is_cancelled() {
                                return None;
                            }
                            let caught = salsa::Cancelled::catch(AssertUnwindSafe(|| {
                                let result =
                                    worker.analysis.diagnostics_result(file_id, computation_config);
                                // A file whose analysis did not finish (a rule's bounded
                                // projection hit its work limit) yields a SUBSET of its
                                // findings: classifying that subset would renumber the
                                // file's findings and resolve its baseline entries on the
                                // strength of the very findings the file never produced.
                                // The file is withheld from the sweep and counted in
                                // `files_incomplete` instead.
                                let withheld =
                                    result.completeness.incomplete_reason().is_some();
                                let diagnostics = result.diagnostics;
                                let text = worker.analysis.file_text(file_id);
                                let path =
                                    path_of.get(&file_id).expect("swept file has a resident path");
                                let relative = Path::new(path)
                                    .strip_prefix(workspace_root)
                                    .unwrap_or(Path::new(path))
                                    .to_string_lossy()
                                    .replace(std::path::MAIN_SEPARATOR, "/");
                                let source_lines: Vec<_> = text.lines().collect();
                                let line_index = line_index::LineIndex::new(&text);
                                let candidates = if withheld {
                                    Vec::new()
                                } else {
                                    diagnostics
                                        .into_iter()
                                        .map(|d| {
                                            let output = d.to_output_with_index(&text, &line_index);
                                            let visible = late_scope.is_none_or(|scope| {
                                                ide::diagnostic_in_scope(
                                                    Some(scope),
                                                    Some(Path::new(path)),
                                                    &line_index,
                                                    &d,
                                                )
                                            });
                                            ide::diagnostics_baseline::BaselineDiagnosticCandidate {
                                                diagnostic: (file_id, d, visible),
                                                path: relative.clone(),
                                                code: output.code,
                                                snippet: Some(
                                                    ide::diagnostics_baseline::diagnostic_line_snippet(
                                                        &source_lines,
                                                        &line_index,
                                                        output.start_line,
                                                    ),
                                                ),
                                                message: output.message,
                                                severity: output.severity,
                                                range:
                                                    ide::diagnostics_baseline::DiagnosticsBaselineRange {
                                                        start_line: output.start_line as u32,
                                                        start_column: output.start_column as u32,
                                                        end_line: output.end_line as u32,
                                                        end_column: output.end_column as u32,
                                                    },
                                            }
                                            })
                                            .collect()
                                };
                                (candidates, withheld)
                            }));
                            match caught {
                                Ok((diags, withheld)) => Some((diags, withheld)),
                                // Only the request's own cancellation may degrade to a skipped
                                // file. A pending write means a file changed on disk after its
                                // revision was recorded — the whole read is owed a retry — and a
                                // propagated panic is a real defect in a sibling worker —
                                // re-raise both instead of hiding them behind valid aggregates.
                                Err(salsa::Cancelled::Local) => None,
                                Err(other) => std::panic::resume_unwind(Box::new(other)),
                            }
                        })
                        .collect()
                });
            prepared.extend(chunk_results);
            self.trim_swept();
        }

        let cancelled = cancel.is_cancelled();
        let files_swept =
            prepared.iter().filter(|result| matches!(result, Some((_, false)))).count();
        let files_incomplete =
            prepared.iter().filter(|result| matches!(result, Some((_, true)))).count();
        let completed_files: std::collections::BTreeSet<String> = if config.scope.is_some() {
            std::collections::BTreeSet::new()
        } else {
            swept
                .iter()
                .zip(&prepared)
                // Only a file whose analysis ran to completion proves its baseline
                // entries covered: an incomplete one never resolved anything.
                .filter(|(_, result)| matches!(result, Some((_, false))))
                .filter_map(|(file_id, _)| path_of.get(file_id))
                .filter_map(|path| Path::new(path).strip_prefix(workspace_root).ok())
                .map(|path| path.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/"))
                .collect()
        };
        // Holes belong in this denominator for the same reason they belong in
        // `files_total`: a partition may only be upgraded to full coverage when every
        // file it owns was actually analysed, and an unreadable file was not. Omitting
        // it would report that file's baseline entries as resolved — "already fixed" —
        // on the strength of never having looked at it.
        let all_project_files: std::collections::BTreeSet<String> = path_of
            .values()
            .map(String::as_str)
            .chain(self.holes.keys().map(String::as_str))
            .filter_map(|path| Path::new(path).strip_prefix(workspace_root).ok())
            .map(|path| path.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/"))
            .collect();
        let complete = !cancelled
            && !truncated
            && files_out_of_scope == 0
            && self.holes.is_empty()
            && self.author_filter.is_none()
            // An analysis scope gates LINES, not just files: a file may be swept whole
            // and still yield only the diagnostics of its changed hunks. Calling that
            // full coverage would report every unmatched baseline entry as resolved.
            && config.scope.is_none()
            && files_incomplete == 0
            && files_swept == files_total;
        let coverage = if complete {
            ide::diagnostics_baseline::DiagnosticsBaselineCoverage::Full
        } else {
            ide::diagnostics_baseline::DiagnosticsBaselineCoverage::Partial { completed_files }
        };
        let candidates: Vec<_> =
            prepared.into_iter().flatten().flat_map(|(candidates, _)| candidates).collect();
        let snapshot = &self.diagnostics_baseline;
        let (active, baseline) = if let Some((set, plan, baseline_path)) = snapshot.ready_set() {
            let wrapped: Result<Vec<_>, _> = candidates
                .into_iter()
                .map(|candidate| {
                    let owner = plan.owner_for_project_path(&candidate.path).ok_or_else(|| {
                        format!("diagnostics file has no partition owner: {}", candidate.path)
                    })?;
                    Ok(ide::partitioned_diagnostics_baseline::PartitionedBaselineDiagnosticCandidate {
                        partition_id: owner.to_owned(),
                        candidate,
                    })
                })
                .collect();
            let classified = wrapped.and_then(|wrapped| {
                let coverage = ide::partitioned_diagnostics_baseline::partitioned_coverage(
                    plan,
                    &coverage,
                    (config.scope.is_none() && self.author_filter.is_none())
                        .then_some(&all_project_files),
                )?;
                ide::partitioned_diagnostics_baseline::classify_partitioned_diagnostics(
                    set,
                    plan,
                    baseline_path.to_owned(),
                    wrapped,
                    &coverage,
                )
                .map_err(|error| error.to_string())
            });
            match classified {
                Ok(classified) => (
                    classified
                        .new
                        .into_iter()
                        .chain(classified.unsuppressed)
                        .map(|item| item.diagnostic)
                        .collect::<Vec<_>>(),
                    classified.summary,
                ),
                Err(error) => (Vec::new(), partitioned_baseline_error(baseline_path, set, error)),
            }
        } else if let Some((baseline, baseline_path)) = snapshot.ready() {
            match ide::diagnostics_baseline::classify_diagnostics(
                baseline,
                baseline_path.to_owned(),
                candidates,
                &coverage,
            ) {
                Ok(classified) => (
                    classified.new.into_iter().map(|item| item.diagnostic).collect::<Vec<_>>(),
                    classified.summary,
                ),
                Err(error) => (
                    Vec::new(),
                    ide::diagnostics_baseline::DiagnosticsBaselineSummary {
                        state: ide::diagnostics_baseline::DiagnosticsBaselineState::Error,
                        selection: None,
                        partitions_enabled: None,
                        partitions_unsuppressed: None,
                        unsuppressed: None,
                        new: None,
                        known: None,
                        resolved: None,
                        path: Some(baseline_path.to_owned()),
                        schema_version: Some(baseline.schema_version),
                        manifest_schema_version: None,
                        complete: false,
                        error_code: Some("missing_snippet".to_owned()),
                        detail: Some(error.to_string()),
                        partitions: vec![],
                        errors: vec![],
                    },
                ),
            }
        } else if let Some(summary) = snapshot.error_summary() {
            (Vec::new(), summary)
        } else {
            (
                candidates.into_iter().map(|candidate| candidate.diagnostic).collect::<Vec<_>>(),
                ide::diagnostics_baseline::DiagnosticsBaselineSummary::disabled(),
            )
        };
        // The classification is done, so the scope's cut cannot renumber anything now.
        let mut active_by_file: HashMap<FileId, Vec<ide::Diagnostic>> = HashMap::new();
        for (file_id, diagnostic, visible) in active {
            if visible {
                active_by_file.entry(file_id).or_default().push(diagnostic);
            }
        }

        // The author pass queries Salsa through its own db clones, so it observes
        // cancellation exactly the way the candidate pass above does: register the
        // clone's token, stop between files, and keep an unwind inside the worker.
        // Without that this pass is unstoppable, and a cancellation unwind would
        // cross rayon into the state lock as a panic.
        // An owned handle, not a borrow of the resident: the deep trim after the pass
        // below needs the resident mutably.
        let author_filter = self.author_filter.clone();
        let author_filter = author_filter.as_ref();
        let author_ignored = std::sync::atomic::AtomicUsize::new(0);
        let author_ignored = &author_ignored;
        let active_by_file = &active_by_file;
        // The seed clone is made only where the pool consumes it: left in this frame by
        // a sweep with nothing to sweep, it would be a live handle the deep trim below
        // waits on forever.
        let per_file: Vec<Vec<(String, ide::SeverityBucket)>> = if swept.is_empty() {
            Vec::new()
        } else {
            let seed = SweepWorker::new(self.db.database().clone());
            self.sweep_pool.get_or_init(build_sweep_pool).install(move || {
                swept
                    .par_iter()
                    .map_with(seed, |worker, &file_id| {
                        let _no_nesting = stdx::par_guard::enter_no_nested_parallelism();
                        #[cfg(test)]
                        sweep_probe::record_job(worker.origin);
                        if !worker.registered {
                            cancel.register(salsa::Database::cancellation_token(
                                worker.analysis.database(),
                            ));
                            worker.registered = true;
                        }
                        if cancel.is_cancelled() {
                            return Vec::new();
                        }
                        let diagnostics = active_by_file.get(&file_id).cloned().unwrap_or_default();
                        let caught = salsa::Cancelled::catch(AssertUnwindSafe(|| {
                            let diagnostics = match author_filter {
                                Some(filter) if !diagnostics.is_empty() => filter_by_author(
                                    &worker.analysis,
                                    file_id,
                                    path_of.get(&file_id).map(Path::new),
                                    filter,
                                    diagnostics,
                                    author_ignored,
                                ),
                                _ => diagnostics,
                            };
                            diagnostics
                                .iter()
                                .map(|diagnostic| {
                                    (
                                        diagnostic.code.as_str().to_owned(),
                                        ide::SeverityBucket::from(diagnostic.severity),
                                    )
                                })
                                .collect()
                        }));
                        match caught {
                            Ok(codes) => codes,
                            // Same discipline as the candidate pass above: only this request's
                            // own cancellation may degrade to an empty file. Anything else is a
                            // real defect and must not hide behind valid-looking aggregates.
                            Err(salsa::Cancelled::Local) => Vec::new(),
                            Err(other) => std::panic::resume_unwind(Box::new(other)),
                        }
                    })
                    .collect()
            })
        };

        // Fold: code -> (bucket, total count, files-affected). All occurrences of a code
        // share a bucket under one config, so first-seen is representative.
        let mut map: HashMap<String, (ide::SeverityBucket, usize, usize)> = HashMap::new();
        for file_diags in &per_file {
            let mut seen_here: HashSet<&str> = HashSet::new();
            for (code, bucket) in file_diags {
                let entry = map.entry(code.clone()).or_insert((*bucket, 0, 0));
                entry.1 += 1;
                if seen_here.insert(code.as_str()) {
                    entry.2 += 1;
                }
            }
        }

        let mut aggregates: Vec<CodeAggregate> = map
            .into_iter()
            .filter(|(_, (bucket, _, _))| *bucket >= opts.min_severity)
            .filter(|(code, _)| opts.codes.is_empty() || opts.codes.iter().any(|c| c == code))
            .map(|(code, (severity, count, files_affected))| CodeAggregate {
                code,
                severity,
                count,
                files_affected,
            })
            .collect();
        // Most-severe first, then most-frequent, then code for a stable order.
        aggregates.sort_by(|a, b| {
            b.severity.cmp(&a.severity).then(b.count.cmp(&a.count)).then(a.code.cmp(&b.code))
        });
        // The author pass above ran on clones of its own, so the deep trim here sees
        // the whole sweep's working set and no live handle.
        self.trim_swept();

        WorkspaceSweep {
            aggregates,
            files_swept,
            files_total,
            files_out_of_scope,
            files_unread: self.holes.len(),
            files_incomplete,
            findings_ignored_by_author: author_ignored.load(std::sync::atomic::Ordering::Relaxed),
            author_head: author_filter.map(|f| f.short_identity()),
            truncated,
            // Re-read: cancellation can also arrive during the author pass, and a
            // report that hid it would present a partial sweep as a complete one.
            cancelled: cancelled || cancel.is_cancelled(),
            baseline,
            baseline_epoch: self.diagnostics_baseline.epoch().to_owned(),
            lacks_owning_configuration,
        }
    }
}

/// Thread-name prefix of the sweep's own rayon pool. The global pool's workers are
/// unnamed, so the prefix is what tells a dedicated worker from a shared one.
const SWEEP_THREAD_PREFIX: &str = "bsl-diag-fanout-";

/// Build a resident's fan-out pool.
///
/// Named so a test can tell a dedicated worker from a shared one, and so a stack in a
/// report names the pool that owns the frame. Sized BELOW the core count: the sweep is a
/// batch job and must leave a core for the interactive requests it runs beside.
/// Stack reservation for diagnostics fan-out workers; virtual headroom so deep AST/type
/// walks on a workspace sweep do not abort on the default 2 MiB stack (#1174).
const SWEEP_STACK_BYTES: usize = 16 * 1024 * 1024;

fn build_sweep_pool() -> rayon::ThreadPool {
    let threads =
        std::thread::available_parallelism().map(|n| n.get().saturating_sub(1).max(1)).unwrap_or(1);
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .stack_size(SWEEP_STACK_BYTES)
        .thread_name(|i| format!("{SWEEP_THREAD_PREFIX}{i}"))
        .build()
        .expect("a rayon pool with an explicit thread count")
}

/// Where the diagnostics fan-out actually ran.
///
/// Salsa attaches at most one database per thread, and every job of this sweep carries
/// its OWN db clone — so a worker shared with anything else, or a job free to open nested
/// parallel work, can attach a second database mid-query and panic. Neither property is
/// visible in a result, so the jobs report them here and a test reads them back.
///
/// Everything is keyed by the thread that STARTED the sweep, not by a process-wide
/// counter: dozens of unit tests call `workspace_aggregates`, they run in parallel, and a
/// shared tally would make these gates report on whatever else the binary happened to be
/// doing — a gate that goes red on correct code proves nothing.
#[cfg(test)]
pub(super) mod sweep_probe {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};
    use std::thread::ThreadId;

    #[derive(Default, Clone)]
    struct Observed {
        /// One entry per fan-out job: the thread it landed on, and whether nested
        /// parallel work was barred there.
        jobs: Vec<(String, bool)>,
        /// How many times this sweep warmed the configuration inventory. Counted because
        /// the warm-up loads EVERY config root: a sweep with nothing to sweep, or one
        /// whose request is already cancelled, must not pay for it.
        warms: usize,
        /// One entry per build of the handler-binding fold ahead of the chunks: how many
        /// fan-out jobs the sweep had recorded by then. Zero is "before the first chunk",
        /// which is the only place where the build spreads over the pool.
        fold_warms: Vec<usize>,
        /// One entry per deep trim of the sweep: how many fan-out jobs it had recorded by
        /// then. An entry strictly inside the run is a trim between two chunks.
        deep_trims: Vec<usize>,
        /// Run once, when the build of the fold asks about its first file: the only
        /// point at which a test can act between the start of the build and its
        /// per-file work. The lock is held while the action runs, see
        /// [`fold_file_asked`].
        at_fold_file: Option<Arc<Mutex<Option<FoldFileAction>>>>,
    }

    type FoldFileAction = Box<dyn FnOnce() + Send>;

    fn observed() -> &'static Mutex<HashMap<ThreadId, Observed>> {
        static OBSERVED: OnceLock<Mutex<HashMap<ThreadId, Observed>>> = OnceLock::new();
        OBSERVED.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn with_entry<T>(origin: ThreadId, f: impl FnOnce(&mut Observed) -> T) -> T {
        let mut map = observed().lock().unwrap_or_else(|e| e.into_inner());
        f(map.entry(origin).or_default())
    }

    /// Called from inside a fan-out job, which runs on a pool worker and therefore has to
    /// be told which sweep it belongs to.
    pub(super) fn record_job(origin: ThreadId) {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("<unnamed>").to_owned();
        let guarded = stdx::par_guard::no_nested_parallelism();
        with_entry(origin, |entry| entry.jobs.push((name, guarded)));
    }

    /// Called where the sweep warms the inventory — on the thread that started it.
    pub(super) fn record_warm() {
        with_entry(std::thread::current().id(), |entry| entry.warms += 1);
    }

    /// Called where the sweep builds the handler-binding fold — on the thread that
    /// started it.
    pub(super) fn record_fold_warm() {
        with_entry(std::thread::current().id(), |entry| entry.fold_warms.push(entry.jobs.len()));
    }

    /// Called where the build of the fold asks whether to go on to its next file — on a
    /// pool worker, which has to be told which sweep it belongs to.
    ///
    /// The workers ask at the same time, and only one of them runs the action. The others
    /// wait here until it is over: let through, they would get the answer from before the
    /// action and read their files, as if the test had acted after the per-file work.
    pub(super) fn fold_file_asked(origin: ThreadId) {
        let Some(slot) = with_entry(origin, |entry| entry.at_fold_file.clone()) else {
            return;
        };
        let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(action) = slot.take() {
            action();
        }
    }

    /// Called where the sweep trims deep — on the thread that started it.
    pub(super) fn record_deep_trim() {
        with_entry(std::thread::current().id(), |entry| entry.deep_trims.push(entry.jobs.len()));
    }

    /// Watch the sweeps started by THIS thread, from an empty slate.
    pub(crate) fn watch() -> Watch {
        let origin = std::thread::current().id();
        with_entry(origin, |entry| *entry = Observed::default());
        Watch { origin }
    }

    pub(crate) struct Watch {
        origin: ThreadId,
    }

    impl Watch {
        pub(crate) fn jobs(&self) -> Vec<(String, bool)> {
            with_entry(self.origin, |entry| entry.jobs.clone())
        }

        pub(crate) fn warms(&self) -> usize {
            with_entry(self.origin, |entry| entry.warms)
        }

        pub(crate) fn fold_warms(&self) -> Vec<usize> {
            with_entry(self.origin, |entry| entry.fold_warms.clone())
        }

        pub(crate) fn deep_trims(&self) -> Vec<usize> {
            with_entry(self.origin, |entry| entry.deep_trims.clone())
        }

        pub(crate) fn at_fold_file(&self, action: impl FnOnce() + Send + 'static) {
            let action: FoldFileAction = Box::new(action);
            with_entry(self.origin, |entry| {
                entry.at_fold_file = Some(Arc::new(Mutex::new(Some(action))));
            });
        }
    }

    impl Drop for Watch {
        fn drop(&mut self) {
            observed().lock().unwrap_or_else(|e| e.into_inner()).remove(&self.origin);
        }
    }
}

/// Per-rayon-worker sweep state: an [`Analysis`] over an owned db clone plus whether
/// that clone's salsa cancellation token has been registered with the sweep's
/// [`RequestCancel`]. A rayon split clones the worker; the fresh db handle carries a
/// FRESH token, so `Clone` resets `registered` and the split re-registers before its
/// first query.
struct SweepWorker {
    analysis: Analysis,
    registered: bool,
    /// The thread that started this sweep. A rayon split runs on a worker thread, so a
    /// job cannot name its own sweep without carrying this along.
    #[cfg(test)]
    origin: std::thread::ThreadId,
}

impl SweepWorker {
    fn new(db: RootDatabaseImpl) -> Self {
        Self {
            analysis: Analysis::from_database(db),
            registered: false,
            #[cfg(test)]
            origin: std::thread::current().id(),
        }
    }
}

impl Clone for SweepWorker {
    fn clone(&self) -> Self {
        Self {
            analysis: Analysis::from_database(self.analysis.database().clone()),
            registered: false,
            // Inherited, not re-read: the clone happens ON a pool worker, and reading the
            // current thread there would name the worker instead of the sweep.
            #[cfg(test)]
            origin: self.origin,
        }
    }
}

/// Resolve a path to the same key the loader indexed by (`enumerate_bsl_files`
/// canonicalises). Lets a request path in any form resolve to the resident FileId.
///
/// Resolved as far as the file system allows rather than all-or-nothing: a directory
/// above the file turning unreadable refuses the traversal `canonicalize` needs while
/// every link above that door still resolves. Keying the file by its raw spelling there
/// names it by the way it is written rather than the way it lies, and through a
/// symlinked ancestor those are two different keys — so a live, indexed file would read
/// as unknown, answered as "not a workspace file" rather than as one that cannot be
/// read right now, for as long as the door stays shut.
pub(super) fn canonical_key(path: &Path) -> String {
    crate::change_hub::resolve_as_far_as_it_goes(path).to_string_lossy().into_owned()
}

/// Whether the batch needs a full rebuild, answered before any write. The apply pass
/// reaches the same conditions as it goes, and a request raised there would land after
/// its earlier writes reached the db and the file set, with no generation published for
/// them. Each check below reads the state the apply pass will see at that point: adds
/// land before removals, and removals before body updates.
fn batch_needs_rebuild(
    resident: &DiagnosticsResident,
    added_bsl: &[String],
    modified_bsl: &[String],
    removed_bsl: &[String],
    fp_of: &impl Fn(&str) -> Option<u64>,
    stats: &HashMap<String, u64>,
) -> bool {
    use ide_host_core::VfsWrite;
    use rustc_hash::FxHashSet;

    // A registration takes the id the VFS already holds for its path, or a fresh id that
    // matches none. An unreadable add never reaches that step and becomes a hole; the
    // rebuild answers that case too, so the answer stays conservative rather than exact.
    let aliased_add = added_bsl.iter().any(|path| {
        resident.by_path.get(path.as_str()).is_some_and(|known| {
            resident.vfs.with_write(|vfs| vfs.file_id(&VfsPath::new(PathBuf::from(path))))
                != Some(*known)
        })
    });
    if aliased_add {
        return true;
    }

    // An add of this batch holds its path whenever its fingerprint is known, since the
    // apply pass skips only a path with neither a fingerprint nor a file on disk. A
    // removal runs after every add and drops the path from both maps, so it wins.
    let added: FxHashSet<&str> = added_bsl.iter().map(String::as_str).collect();
    let removed: FxHashSet<&str> = removed_bsl.iter().map(String::as_str).collect();
    modified_bsl.iter().any(|path| {
        let Some(fp) = fp_of(path) else { return false };
        if stats.get(path.as_str()) == Some(&fp) {
            return false;
        }
        let held = !removed.contains(path.as_str())
            && (added.contains(path.as_str())
                || resident.by_path.contains_key(path.as_str())
                || resident.holes.contains_key(path.as_str()));
        !held
    })
}

/// Outcome of reconciling one drift batch into the resident.
#[derive(Debug, PartialEq)]
pub(super) enum ApplyResidentOutcome {
    /// A full rebuild is needed; the resident was left untouched.
    Rebuild,
    /// A pause covered a body before any mutation; the caller must not move the baseline.
    Deferred,
    /// The batch was applied.
    Applied { moved: bool, read_past_scan: Vec<(String, Option<u64>)> },
}

enum PreparedFile {
    Add { path: String, revision: u64 },
    AddProtected { path: String },
    AddHole { path: String },
    Remove { path: String },
    Modify { path: String, disk_path: PathBuf, file_id: FileId, revision: u64 },
    ModifyUnreadable { path: String, disk_path: PathBuf, file_id: FileId, protected: bool },
}

/// Apply drifted XML metadata + modified BSL bodies to the resident under an
/// already-held lock, shared by the scan and event-driven drift paths so both mutate
/// the resident identically. All disk reads happen BEFORE the first mutation, so a pause
/// that begins mid-batch leaves the resident untouched and returns [`Deferred`]; callers
/// then leave the drift baseline where it was so the next poll retries. `fp_of` yields the
/// on-disk fingerprint of a `modified_bsl` path so an already-current body is skipped. The
/// caller owns the drift-baseline update (full rebase vs incremental), and lays the
/// `read_past_scan` answer over it: the bodies whose bytes, read here, differ from what the
/// scan saw, each with the fingerprint of the bytes actually applied.
#[allow(
    clippy::too_many_arguments,
    reason = "the drift batch fields are already the shared caller interface; bundling hides which list is which"
)]
pub(super) fn apply_resident_changes(
    resident: &mut DiagnosticsResident,
    xml_paths: &[PathBuf],
    added_bsl: &[String],
    modified_bsl: &[String],
    removed_bsl: &[String],
    aliases: &HashMap<String, PathBuf>,
    fp_of: impl Fn(&str) -> Option<u64>,
    stats: &HashMap<String, u64>,
    defer_metadata: bool,
) -> ApplyResidentOutcome {
    use ide_host_core::{apply_source_batch, BatchTextSource, SourceBatchChange, VfsWrite};
    use rustc_hash::FxHashSet;

    // Pre-classification: an XML path resolving outside every registered config root is
    // drift the point-refresh cannot express — `refresh_metadata_substrate` gates its
    // re-discovery on `changed.starts_with(root)`, so it would silently no-op. Bail to a
    // full rebuild, which re-reads through the discovery joins, symlinks and all.
    let config_roots = resident.db.all_config_paths();
    let xml_outside_roots =
        xml_paths.iter().any(|p| !config_roots.iter().any(|(_, root)| p.starts_with(root)));
    if xml_outside_roots {
        return ApplyResidentOutcome::Rebuild;
    }
    if batch_needs_rebuild(resident, added_bsl, modified_bsl, removed_bsl, &fp_of, stats) {
        return ApplyResidentOutcome::Rebuild;
    }
    let mut all_aliases = aliases.clone();
    let has_aliases = !aliases.is_empty() || !resident.db.disk_aliases().is_empty();
    if has_aliases {
        for path in added_bsl.iter().chain(modified_bsl).chain(removed_bsl) {
            if all_aliases.contains_key(path) {
                continue;
            }
            let canonical = Path::new(path);
            if let Some(walked) = resident
                .db
                .disk_alias(canonical)
                .or_else(|| resident.db.derived_disk_alias(canonical))
            {
                all_aliases.insert(path.clone(), walked);
            }
        }
    }
    let disk_path_for = |path: &str| -> PathBuf {
        resident
            .by_path
            .get(path)
            .map(|&file_id| {
                resident.vfs.with_write(|vfs| vfs.file_path(file_id).as_path().to_path_buf())
            })
            .unwrap_or_else(|| PathBuf::from(path))
    };
    let paused = |path: &Path| {
        stdx::read_gate::is_paused(path)
            || path.to_str().is_some_and(|key| {
                all_aliases.get(key).is_some_and(|walked| stdx::read_gate::is_paused(walked))
            })
    };
    let config_tree_paused =
        || config_roots.iter().any(|(_, root)| stdx::read_gate::is_paused_tree(root));
    if stdx::read_gate::is_paused(resident.workspace_root())
        || config_tree_paused()
        || xml_paths.iter().any(|path| paused(path))
        || added_bsl.iter().any(|path| paused(Path::new(path)))
        || modified_bsl.iter().any(|path| paused(&disk_path_for(path)))
    {
        return ApplyResidentOutcome::Deferred;
    }

    // Read pass: only paths and computed revisions enter the plan; no source text stays
    // cached here and no resident state is touched, so a pause or read failure cannot leave a
    // half-applied generation behind.
    let mut prepared: Vec<PreparedFile> = Vec::new();
    let mut read_past_scan: Vec<(String, Option<u64>)> = Vec::new();
    for path in added_bsl {
        if fp_of(path).is_none() && !Path::new(path).is_file() {
            continue;
        }
        let walked = all_aliases.get(path).map(PathBuf::as_path).unwrap_or(Path::new(path));
        // Read BEFORE interning: a pending unreadable path has no FileId or FileSet entry, and
        // its next attempt still passes the admission gate.
        match stdx::read_gate::read_unless_paused_aliased(Path::new(path), walked) {
            Ok(Some(bytes)) => match String::from_utf8(bytes) {
                Ok(text) => {
                    let applied =
                        crate::graph::scan::fingerprint_of_read(Path::new(path), text.as_bytes());
                    if fp_of(path) != Some(applied) {
                        read_past_scan.push((path.clone(), Some(applied)));
                    }
                    prepared.push(PreparedFile::Add {
                        path: path.clone(),
                        revision: base_db::content_revision(&text),
                    });
                }
                Err(utf8_err) => {
                    let raw = utf8_err.as_bytes();
                    let applied = crate::graph::scan::fingerprint_of_read(Path::new(path), raw);
                    if fp_of(path) != Some(applied) {
                        read_past_scan.push((path.clone(), Some(applied)));
                    }
                    if bsl_metadata::source_layout::is_protected_module_bytes(raw) {
                        prepared.push(PreparedFile::AddProtected { path: path.clone() });
                    } else {
                        prepared.push(PreparedFile::AddHole { path: path.clone() });
                    }
                }
            },
            Ok(None) => return ApplyResidentOutcome::Deferred,
            Err(_) => prepared.push(PreparedFile::AddHole { path: path.clone() }),
        }
    }
    for path in removed_bsl {
        prepared.push(PreparedFile::Remove { path: path.clone() });
    }
    for path in modified_bsl {
        let Some(fp) = fp_of(path) else { continue };
        if stats.get(path).copied() == Some(fp) {
            continue;
        }
        if let Some(&file_id) = resident.by_path.get(path) {
            let disk_path =
                resident.vfs.with_write(|vfs| vfs.file_path(file_id).as_path().to_path_buf());
            let walked = all_aliases.get(path).map(PathBuf::as_path).unwrap_or(&disk_path);
            match stdx::read_gate::read_unless_paused_aliased(&disk_path, walked) {
                Ok(Some(bytes)) => match String::from_utf8(bytes) {
                    Ok(text) => {
                        let applied =
                            crate::graph::scan::fingerprint_of_read(&disk_path, text.as_bytes());
                        if applied != fp {
                            read_past_scan.push((path.clone(), Some(applied)));
                        }
                        prepared.push(PreparedFile::Modify {
                            path: path.clone(),
                            disk_path,
                            file_id,
                            revision: base_db::content_revision(&text),
                        });
                    }
                    Err(utf8_err) => {
                        let raw = utf8_err.as_bytes();
                        let applied = crate::graph::scan::fingerprint_of_read(&disk_path, raw);
                        if applied != fp {
                            read_past_scan.push((path.clone(), Some(applied)));
                        }
                        let protected = bsl_metadata::source_layout::is_protected_module_bytes(raw);
                        prepared.push(PreparedFile::ModifyUnreadable {
                            path: path.clone(),
                            disk_path,
                            file_id,
                            protected,
                        });
                    }
                },
                Ok(None) => return ApplyResidentOutcome::Deferred,
                Err(_) => {
                    prepared.push(PreparedFile::ModifyUnreadable {
                        path: path.clone(),
                        disk_path,
                        file_id,
                        protected: false,
                    });
                }
            }
            continue;
        }
        let walked = all_aliases.get(path).map(PathBuf::as_path).unwrap_or(Path::new(path));
        // `batch_needs_rebuild` admitted only bodies this batch or the resident holds, so
        // a body missing from `by_path` is a hole. Respect `HoleOrigin`: only `Admitted`
        // holes reuse their VFS FileId; `Pending` holes must be freshly admitted on heal
        // or V8 protection without trusting any stale pre-delete VFS entry.
        let origin = *resident.holes.get(path).expect("batch preflight admitted an unknown path");
        match origin {
            HoleOrigin::Admitted => {
                let Some(file_id) =
                    resident.vfs.with_write(|vfs| vfs.file_id(&VfsPath::new(PathBuf::from(path))))
                else {
                    continue;
                };
                match stdx::read_gate::read_unless_paused_aliased(Path::new(path), walked) {
                    Ok(Some(bytes)) => match String::from_utf8(bytes) {
                        Ok(text) => {
                            let applied = crate::graph::scan::fingerprint_of_read(
                                Path::new(path),
                                text.as_bytes(),
                            );
                            if applied != fp {
                                read_past_scan.push((path.clone(), Some(applied)));
                            }
                            prepared.push(PreparedFile::Modify {
                                path: path.clone(),
                                disk_path: PathBuf::from(path),
                                file_id,
                                revision: base_db::content_revision(&text),
                            });
                        }
                        Err(utf8_err) => {
                            let raw = utf8_err.as_bytes();
                            let applied =
                                crate::graph::scan::fingerprint_of_read(Path::new(path), raw);
                            if applied != fp {
                                read_past_scan.push((path.clone(), Some(applied)));
                            }
                            let protected =
                                bsl_metadata::source_layout::is_protected_module_bytes(raw);
                            prepared.push(PreparedFile::ModifyUnreadable {
                                path: path.clone(),
                                disk_path: PathBuf::from(path),
                                file_id,
                                protected,
                            });
                        }
                    },
                    Ok(None) => return ApplyResidentOutcome::Deferred,
                    Err(_) => {
                        prepared.push(PreparedFile::ModifyUnreadable {
                            path: path.clone(),
                            disk_path: PathBuf::from(path),
                            file_id,
                            protected: false,
                        });
                    }
                }
            }
            HoleOrigin::Pending => {
                match stdx::read_gate::read_unless_paused_aliased(Path::new(path), walked) {
                    Ok(Some(bytes)) => match String::from_utf8(bytes) {
                        Ok(text) => {
                            let applied = crate::graph::scan::fingerprint_of_read(
                                Path::new(path),
                                text.as_bytes(),
                            );
                            if applied != fp {
                                read_past_scan.push((path.clone(), Some(applied)));
                            }
                            prepared.push(PreparedFile::Add {
                                path: path.clone(),
                                revision: base_db::content_revision(&text),
                            });
                        }
                        Err(utf8_err) => {
                            let raw = utf8_err.as_bytes();
                            let applied =
                                crate::graph::scan::fingerprint_of_read(Path::new(path), raw);
                            if applied != fp {
                                read_past_scan.push((path.clone(), Some(applied)));
                            }
                            if bsl_metadata::source_layout::is_protected_module_bytes(raw) {
                                prepared.push(PreparedFile::AddProtected { path: path.clone() });
                            }
                        }
                    },
                    Ok(None) => return ApplyResidentOutcome::Deferred,
                    Err(_) => {}
                }
            }
        }
    }
    // The reads above can take time; a pause that began after the last one must still
    // leave the resident untouched rather than publish this prepared batch.
    if stdx::read_gate::is_paused(resident.workspace_root())
        || config_tree_paused()
        || xml_paths.iter().any(|path| paused(path))
        || added_bsl.iter().any(|path| paused(Path::new(path)))
        || modified_bsl.iter().any(|path| paused(&disk_path_for(path)))
    {
        return ApplyResidentOutcome::Deferred;
    }
    for (canonical, walked) in &all_aliases {
        resident.db.record_disk_alias(Path::new(canonical), walked);
    }

    let mut moved = false;
    let mut became_holes: Vec<PathBuf> = Vec::new();
    let mut changed_membership_paths: Vec<PathBuf> = Vec::new();
    let source_effects = {
        let db = &mut resident.db;
        let vfs = &resident.vfs;
        let by_path = &mut resident.by_path;
        let holes = &mut resident.holes;
        let mut source_changes = Vec::with_capacity(prepared.len());
        for item in prepared {
            match item {
                PreparedFile::Add { path, revision } => {
                    let vfs_path = VfsPath::new(path.clone());
                    // `batch_needs_rebuild` has ruled out an alias, so this registration
                    // cannot displace another id.
                    let file_id = vfs.with_write(|vfs| vfs.alloc_file_id(vfs_path.clone()));
                    by_path.insert(path.clone(), file_id);
                    if holes.remove(path.as_str()).is_some() {
                        moved = true;
                        changed_membership_paths.push(PathBuf::from(&path));
                    }
                    source_changes.push(SourceBatchChange::Upsert {
                        file_id,
                        path: vfs_path,
                        source: Some(BatchTextSource::DiskRevision(revision)),
                    });
                }
                PreparedFile::AddProtected { path } => {
                    let vfs_path = VfsPath::new(path.clone());
                    let file_id = vfs.with_write(|vfs| vfs.alloc_file_id(vfs_path.clone()));
                    by_path.remove(&path);
                    let newly_admitted = !matches!(
                        holes.insert(path.clone(), HoleOrigin::Admitted),
                        Some(HoleOrigin::Admitted)
                    );
                    moved |= newly_admitted;
                    if newly_admitted {
                        changed_membership_paths.push(PathBuf::from(&path));
                    }
                    source_changes.push(SourceBatchChange::Upsert {
                        file_id,
                        path: vfs_path,
                        source: Some(BatchTextSource::ProtectedBinary),
                    });
                }
                PreparedFile::AddHole { path } => {
                    // Register the unreadable body in `SourceRoot` so callers see
                    // `FileRevisionInput::unreadable` instead of a missing module, while keeping
                    // `HoleOrigin::Pending` (and omitting `by_path`) so live text admission
                    // remains gated on `config_is_current`.
                    let vfs_path = VfsPath::new(path.clone());
                    let file_id = vfs.with_write(|vfs| vfs.alloc_file_id(vfs_path.clone()));
                    by_path.remove(&path);
                    let inserted = holes.insert(path.clone(), HoleOrigin::Pending).is_none();
                    moved |= inserted;
                    if inserted {
                        changed_membership_paths.push(PathBuf::from(path));
                    }
                    source_changes.push(SourceBatchChange::Upsert {
                        file_id,
                        path: vfs_path,
                        source: Some(BatchTextSource::Unreadable),
                    });
                }
                PreparedFile::Remove { path } => {
                    let was_hole = holes.remove(path.as_str());
                    let file_id =
                        retire_registration(vfs, by_path, path.as_str(), was_hole.is_some());
                    moved |= was_hole.is_some() || file_id.is_some();
                    if was_hole.is_some() {
                        changed_membership_paths.push(PathBuf::from(path));
                    }
                    if let Some(file_id) = file_id {
                        source_changes.push(SourceBatchChange::Remove { file_id });
                    }
                }
                PreparedFile::Modify { path, disk_path, file_id, revision } => {
                    if holes.remove(&path).is_some() {
                        by_path.insert(path.clone(), file_id);
                        changed_membership_paths.push(disk_path.clone());
                    }
                    source_changes.push(SourceBatchChange::Upsert {
                        file_id,
                        path: VfsPath::new(disk_path),
                        source: Some(BatchTextSource::DiskRevision(revision)),
                    });
                }
                PreparedFile::ModifyUnreadable { path, disk_path, file_id, protected } => {
                    // Keep the FileSet registration but mark the body unreadable; this
                    // preserves the admitted module identity during retries.
                    by_path.remove(&path);
                    holes.insert(path.clone(), HoleOrigin::Admitted);
                    became_holes.push(disk_path.clone());
                    source_changes.push(SourceBatchChange::Upsert {
                        file_id,
                        path: VfsPath::new(disk_path),
                        source: Some(if protected {
                            BatchTextSource::ProtectedBinary
                        } else {
                            BatchTextSource::Unreadable
                        }),
                    });
                }
            }
        }
        apply_source_batch(
            db.database_mut(),
            crate::graph::input::GRAPH_SOURCE_ROOT,
            source_changes,
        )
    };
    moved |= source_effects.bsl_source_changed;
    let changed_source_paths: FxHashSet<_> =
        source_effects.affected_paths.iter().chain(&changed_membership_paths).cloned().collect();

    // (2) Refresh the per-MDO substrate. Beside the drifted `.xml`, a created or
    // deleted common-module/service body changes its listing's `module_file`
    // reverse-index entry (the body is ordinary source, so it never flows through the
    // metadata-XML path) — include those bodies in the same re-discovery, exactly as
    // the LSP does. The config-revision bump stays `.xml`-only: a body add/remove does
    // not change the whole-config metadata content.
    let structural_listing_bodies: Vec<PathBuf> = added_bsl
        .iter()
        .chain(removed_bsl)
        .map(PathBuf::from)
        .chain(changed_membership_paths.iter().cloned())
        .filter(|p| project_model::is_substrate_listed_body_path(p))
        .filter(|p| config_roots.iter().any(|(_, root)| p.starts_with(root)))
        .filter(|p| changed_source_paths.contains(p))
        .collect();
    let mut metadata_changed = false;
    let mut metadata_paths = Vec::new();
    if !defer_metadata && (!xml_paths.is_empty() || !structural_listing_bodies.is_empty()) {
        if !xml_paths.is_empty() {
            for path in xml_paths {
                if let Some(key) = path.to_str() {
                    read_past_scan
                        .push((key.to_owned(), crate::graph::scan::file_fingerprint(path)));
                }
            }
        }
        let mut refresh: Vec<PathBuf> = xml_paths.to_vec();
        refresh.extend(structural_listing_bodies);
        metadata_changed |=
            ide_host_core::refresh_metadata_substrate(&mut resident.db, &resident.vfs, &refresh);
        metadata_paths.extend(refresh);
        if !xml_paths.is_empty() {
            resident.db.bump_config_for_paths(xml_paths.iter().map(|p| p.as_path()));
            ide_host_core::apply_configuration_xml_settings_to_db(
                &mut resident.db,
                Some(&resident.project),
            );
            // `<DefaultRunMode>` can decide the diagnostics' `ordinaryAppSupport`; the
            // config is otherwise read once, at the build.
            resident.config.ordinary_app_support =
                ide_host_core::effective_ordinary_app_support(&resident.project);
            ide_host_core::apply_vendor_support_to_db(&mut resident.db, Some(&resident.project));
            metadata_changed = true;
        }
        moved = true;
    }

    // `.bsl` bodies: disk-backed re-key. A body already at its on-disk fingerprint (a
    // racing caller beat us) is skipped.
    // A body that just became a hole has to LOSE its `module_file` back-link, and the
    // substrate pass above already ran — it keys off `added_bsl`/`removed_bsl`, and
    // this transition is neither. Without re-issuing it here, the same disk state
    // answers differently depending on WHEN the file became unreadable: at build time
    // the back-link is `None`, at drift time it still points at the tombstoned FileId.
    // Consumers of a non-empty back-link over an empty symbol tree conclude the module
    // has no API and emit blocking findings ("create procedure …") against innocent
    // files, where `None` makes them return silently.
    let became_holes: Vec<PathBuf> = became_holes
        .into_iter()
        .filter(|p| project_model::is_substrate_listed_body_path(p))
        .filter(|p| config_roots.iter().any(|(_, root)| p.starts_with(root)))
        .collect();
    if !defer_metadata && !became_holes.is_empty() {
        metadata_changed |= ide_host_core::refresh_metadata_substrate(
            &mut resident.db,
            &resident.vfs,
            &became_holes,
        );
        metadata_paths.extend(became_holes);
    }

    if !defer_metadata {
        metadata_paths.extend_from_slice(xml_paths);
    }
    let mut paths = source_effects.affected_paths;
    paths.extend(changed_membership_paths);
    paths.extend(metadata_paths);
    resident.db.publish_change(source_effects.changed_file_ids, paths, metadata_changed);

    ApplyResidentOutcome::Applied { moved, read_past_scan }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{join_load, module_path, sample_workspace, wait_ready, write};
    use super::super::{DiagnosticsState, ResidentOutcome};
    use super::*;
    use crate::tools::file_request::RootedPathError;
    use ide::DiagnosticsConfig;

    /// A file's key is a statement about where it lies, so nothing that merely blocks
    /// the way to it may change the key. Closing a directory above the file refuses the
    /// traversal `canonicalize` needs while leaving every link above the door resolvable
    /// — and through a symlinked ancestor the raw spelling is a DIFFERENT key, so the
    /// table would stop recognising a file it holds.
    ///
    /// Both halves of the shape are load-bearing: the link is what makes the two
    /// spellings differ at all, and the closed directory is what refuses the full
    /// resolution. Either one alone leaves the key trivially unchanged.
    #[cfg(unix)]
    #[test]
    fn a_key_survives_a_door_closed_above_the_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = stdx::test_temp::tempdir().unwrap();
        let real = dir.path().join("real");
        let closed = real.join("closed");
        std::fs::create_dir_all(&closed).unwrap();
        std::fs::write(closed.join("Module.bsl"), "x").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let through_the_link = link.join("closed").join("Module.bsl");
        let open_key = canonical_key(&through_the_link);
        assert_ne!(
            open_key,
            through_the_link.to_string_lossy(),
            "the link has to make the two spellings differ, or the case under test is absent",
        );

        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Permissions do not bind UID 0, and then the input this test needs cannot exist.
        let bound = std::fs::read_dir(&closed).is_err();
        let closed_key = canonical_key(&through_the_link);
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755)).unwrap();
        if !bound {
            return;
        }

        assert_eq!(closed_key, open_key, "a closed door above the file moved its key");
    }

    /// Every fan-out job of the sweep must land on THIS resident's own pool and must be
    /// barred from opening nested parallel work.
    ///
    /// Both are salsa's rule, not a preference: a job carries its own db clone, so a
    /// worker shared with another sweep — or a job that parks in a nested `rayon::scope`
    /// and steals a sibling — attaches a second database to a thread mid-query, and salsa
    /// panics with `Cannot change database mid-query`. On the shared global pool the jobs
    /// run on unnamed workers with no guard, which is exactly what this refuses.
    #[test]
    fn the_sweep_runs_only_on_its_own_guarded_pool() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);

        let state = DiagnosticsState::for_workspace(root.to_path_buf());
        state.ensure_loading();
        wait_ready(&state);

        let watch = super::sweep_probe::watch();
        let out = state.read_mut(|resident, _| {
            resident.workspace_aggregates(
                &resident.config().clone(),
                &sweep_opts(),
                &RequestCancel::default(),
            )
        });
        assert!(matches!(out, ResidentOutcome::Ready(..)), "the sweep runs");

        let seen = watch.jobs();
        assert!(!seen.is_empty(), "the sweep has to have run jobs for this to mean anything");
        let strays: Vec<_> = seen
            .iter()
            .filter(|(thread, guarded)| !thread.starts_with(SWEEP_THREAD_PREFIX) || !*guarded)
            .cloned()
            .collect();
        assert!(
            strays.is_empty(),
            "every job belongs on this resident's guarded pool, but these did not: {strays:?}",
        );
    }

    /// A sweep with nothing to sweep does no work at all.
    ///
    /// The fan-out's safety warm-up loads EVERY configuration root, so running it for a
    /// request that asked for no files turns `max_files: 0` — or a scope that admitted
    /// nothing — into a full configuration parse under the resident lock. A cancelled
    /// request is the same case: it wants an answer no longer.
    #[test]
    fn a_sweep_with_nothing_to_sweep_warms_nothing() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);

        let state = DiagnosticsState::for_workspace(root.to_path_buf());
        state.ensure_loading();
        wait_ready(&state);

        let watch = super::sweep_probe::watch();

        let mut empty = sweep_opts();
        empty.max_files = 0;
        let pooled = state.read_mut(|resident, _| {
            resident.workspace_aggregates(
                &resident.config().clone(),
                &empty,
                &RequestCancel::default(),
            );
            resident.sweep_pool.get().is_some()
        });
        assert_eq!(watch.warms(), 0, "a zero-file sweep loads no configuration");
        assert!(
            matches!(pooled, ResidentOutcome::Ready(false, _)),
            "a zero-file sweep does not raise the fan-out pool either",
        );

        let cancelled = RequestCancel::default();
        cancelled.cancel_all();
        let _ = state.read_mut(|resident, _| {
            resident.workspace_aggregates(&resident.config().clone(), &sweep_opts(), &cancelled)
        });
        assert_eq!(watch.warms(), 0, "an already-cancelled sweep loads no configuration");

        // The positive control: with files to sweep and a live request, the warm-up DOES
        // run — otherwise the two zeroes above would hold for a sweep that never warms.
        let _ = state.read_mut(|resident, _| {
            resident.workspace_aggregates(
                &resident.config().clone(),
                &sweep_opts(),
                &RequestCancel::default(),
            )
        });
        assert_eq!(watch.warms(), 1, "a real sweep warms exactly once");
        let pooled = state.read(|resident, _| resident.sweep_pool.get().is_some());
        assert!(
            matches!(pooled, ResidentOutcome::Ready(true, _)),
            "the control has to raise the pool, or the two refusals above prove nothing",
        );
    }

    /// The fold of handler bindings is built once, ahead of the first chunk, and only
    /// for a sweep that will read it.
    ///
    /// A form module asks for the fold from inside its chunk, and the fold scans every
    /// file of the source root on that one worker while the chunk's other form modules
    /// wait for it. Built ahead of the chunks its per-file work spreads over the pool;
    /// built after the first chunk it is already too late, which is why the probe counts
    /// the fan-out jobs recorded by then rather than only the builds.
    #[test]
    fn the_sweep_builds_the_handler_binding_fold_ahead_of_its_first_chunk() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        super::super::test_support::write_common_module(
            root,
            "Подключение",
            true,
            "Процедура Подключить(Форма) Экспорт\n    \
             Форма.ПодключитьОбработчикОжидания(\"ОбработчикОжидания1\", 0.1, Истина);\n\
             КонецПроцедуры",
        );
        write(
            root,
            "Documents/Заказ/Forms/ФормаДокумента/Ext/Form/Module.bsl",
            "Процедура ОбработчикОжидания1()\n    Сообщить(1);\nКонецПроцедуры\n\n\
             Процедура Подготовить() Экспорт\n    Подключение.Подключить(ЭтотОбъект);\n\
             КонецПроцедуры",
        );

        let state = DiagnosticsState::for_workspace(root.to_path_buf());
        join_load(&state);

        let watch = super::sweep_probe::watch();
        let sweep = |config: Option<DiagnosticsConfig>, max_files: usize, cancel: RequestCancel| {
            let mut opts = sweep_opts();
            opts.max_files = max_files;
            let out = state.read_mut(|resident, _| {
                let config = config.unwrap_or_else(|| resident.config().clone());
                resident.workspace_aggregates(&config, &opts, &cancel);
                config.any_enabled(ide::FOREIGN_HANDLER_BINDINGS_READERS)
            });
            match out {
                ResidentOutcome::Ready(readers_enabled, _) => readers_enabled,
                _ => panic!("expected Ready"),
            }
        };

        // The live sweep goes first: the probe counts the jobs since the watch began.
        assert!(
            sweep(None, 1000, RequestCancel::default()),
            "the resident's own configuration has to keep a reader of the fold on",
        );
        assert_eq!(
            watch.fold_warms(),
            [0],
            "one build, and no fan-out job recorded before it: the fold goes ahead of the chunks",
        );
        assert!(
            !watch.jobs().is_empty(),
            "the sweep has to have run its chunks, or the zero above says nothing about order",
        );
        assert_eq!(
            watch.deep_trims().first(),
            Some(&0),
            "the build is followed by a deep trim before the first chunk grows its working set",
        );

        let no_readers = DiagnosticsConfig {
            only_enabled: Some(vec![ide::DiagnosticCode::LineLength]),
            ..DiagnosticsConfig::default()
        };
        assert!(
            !sweep(Some(no_readers), 1000, RequestCancel::default()),
            "the stand has to switch every reader of the fold off",
        );
        assert_eq!(watch.fold_warms().len(), 1, "no rule would read the fold");

        sweep(None, 0, RequestCancel::default());
        assert_eq!(watch.fold_warms().len(), 1, "a zero-file sweep builds no fold");

        let cancelled = RequestCancel::default();
        cancelled.cancel_all();
        sweep(None, 1000, cancelled);
        assert_eq!(watch.fold_warms().len(), 1, "an already-cancelled sweep builds no fold");
    }

    /// A sweep that selects no form module builds no fold.
    ///
    /// Only a form module reads the fold, so for any other selection the build would go
    /// through every file of the source root, under the resident lock, for nothing.
    #[test]
    fn a_sweep_without_a_form_module_builds_no_fold() {
        let dir = stdx::test_temp::tempdir().unwrap();
        sample_workspace(dir.path());
        let state = DiagnosticsState::for_workspace(dir.path().to_path_buf());
        join_load(&state);

        let watch = super::sweep_probe::watch();
        let readers_enabled = match state.read_mut(|resident, _| {
            let config = resident.config().clone();
            resident.workspace_aggregates(&config, &sweep_opts(), &RequestCancel::default());
            config.any_enabled(ide::FOREIGN_HANDLER_BINDINGS_READERS)
        }) {
            ResidentOutcome::Ready(readers_enabled, _) => readers_enabled,
            _ => panic!("expected Ready"),
        };
        assert!(readers_enabled, "the control: a reader of the fold is on");
        assert!(!watch.jobs().is_empty(), "the control: the sweep ran its chunk");
        assert!(watch.fold_warms().is_empty(), "the common module alone reads no fold");
    }

    /// A request cancelled while the fold is being built stops the build's per-file work.
    ///
    /// That work runs on database handles of its own, so the cancellation token of the
    /// handle the sweep registered does not reach it: left alone, the build goes through
    /// every file of the source root under the resident lock for a caller that has
    /// already gone. The probe cancels the request when the build asks about its first
    /// file - after the build has started, before any file is read.
    #[test]
    fn a_sweep_cancelled_during_the_fold_build_reads_no_file() {
        // The memo of one file's share of the fold, kept for the files that bind a handler.
        const FILE_BINDINGS: &str = "[hir_def::call_graph::ForeignHandlerBinding]";
        let file_shares = |state: &DiagnosticsState| {
            let shares = state.read_mut(|resident, _| {
                resident
                    .db_mut()
                    .memory_report()
                    .into_iter()
                    .filter(|(name, ..)| name.contains(FILE_BINDINGS))
                    .map(|(_, count, ..)| count)
                    .sum::<usize>()
            });
            match shares {
                ResidentOutcome::Ready(shares, _) => shares,
                _ => panic!("expected Ready"),
            }
        };
        let workspace = || {
            let dir = stdx::test_temp::tempdir().unwrap();
            sample_workspace(dir.path());
            super::super::test_support::write_common_module(
                dir.path(),
                "Подключение",
                true,
                "Процедура Подключить(Форма) Экспорт\n    \
                 Форма.ПодключитьОбработчикОжидания(\"ОбработчикОжидания1\", 0.1, Истина);\n\
                 КонецПроцедуры",
            );
            // The reader: without a form module in the selection the fold is not built.
            write(
                dir.path(),
                "Documents/Заказ/Forms/ФормаДокумента/Ext/Form/Module.bsl",
                "Процедура Подготовить() Экспорт\n    Подключение.Подключить(ЭтотОбъект);\n\
                 КонецПроцедуры",
            );
            let state = DiagnosticsState::for_workspace(dir.path().to_path_buf());
            join_load(&state);
            (dir, state)
        };
        let sweep = |state: &DiagnosticsState, cancel: &RequestCancel| {
            let _ = state.read_mut(|resident, _| {
                resident.workspace_aggregates(&resident.config().clone(), &sweep_opts(), cancel);
            });
        };

        // The control: a sweep nobody cancels keeps the share of the binding module, so
        // the zero below is not a stand whose fold reads nothing.
        let (_dir, state) = workspace();
        sweep(&state, &RequestCancel::default());
        assert_eq!(file_shares(&state), 1, "the control: the build reads the binding module");

        let (_dir, state) = workspace();
        let watch = super::sweep_probe::watch();
        let cancel = std::sync::Arc::new(RequestCancel::default());
        watch.at_fold_file({
            let cancel = std::sync::Arc::clone(&cancel);
            move || cancel.cancel_all()
        });
        sweep(&state, &cancel);
        assert!(cancel.is_cancelled(), "the control: the build asked about a file");
        assert_eq!(file_shares(&state), 0, "the cancelled build went on through the files");
    }

    /// A build of the fold that panics is not the sweep's failure.
    ///
    /// The form module that asks for the fold in its chunk builds it there, and meets
    /// whatever broke the build at its own boundary, so the sweep answers what it answers
    /// when the build finishes. The probe raises the panic where the build asks about
    /// its first file: inside the build, on a worker of the pool.
    #[test]
    fn a_fold_build_that_panics_leaves_the_sweep_its_answer() {
        let answer = |disturb: &dyn Fn(&super::sweep_probe::Watch)| {
            let dir = stdx::test_temp::tempdir().unwrap();
            sample_workspace(dir.path());
            super::super::test_support::write_common_module(
                dir.path(),
                "Подключение",
                true,
                "Процедура Подключить(Форма) Экспорт\n    \
                 Форма.ПодключитьОбработчикОжидания(\"ОбработчикОжидания1\", 0.1, Истина);\n\
                 КонецПроцедуры",
            );
            // The reader of the fold: one method bound by the module above, one bound by
            // nobody.
            write(
                dir.path(),
                "Documents/Заказ/Forms/ФормаДокумента/Ext/Form/Module.bsl",
                "Процедура ОбработчикОжидания1()\n    Сообщить(1);\nКонецПроцедуры\n\n\
                 Процедура НикемНеПривязана()\n    Сообщить(2);\nКонецПроцедуры\n\n\
                 Процедура Подготовить() Экспорт\n    Подключение.Подключить(ЭтотОбъект);\n\
                 КонецПроцедуры",
            );
            let state = DiagnosticsState::for_workspace(dir.path().to_path_buf());
            join_load(&state);

            let watch = super::sweep_probe::watch();
            disturb(&watch);
            let swept = state.read_mut(|resident, _| {
                let sweep = resident.workspace_aggregates(
                    &resident.config().clone(),
                    &sweep_opts(),
                    &RequestCancel::default(),
                );
                let tallies: Vec<_> = sweep
                    .aggregates
                    .into_iter()
                    .map(|a| (a.code, a.count, a.files_affected))
                    .collect();
                (sweep.files_swept, tallies)
            });
            match swept {
                ResidentOutcome::Ready(swept, _) => (swept, watch.fold_warms()),
                _ => panic!("expected Ready"),
            }
        };

        let (undisturbed, warms) = answer(&|_| {});
        assert_eq!(warms, [0], "the control: the sweep builds the fold ahead of its chunks");
        assert!(!undisturbed.1.is_empty(), "the control: the stand has findings to answer with");

        let raised = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (disturbed, _) = answer(&|watch| {
            let raised = std::sync::Arc::clone(&raised);
            watch.at_fold_file(move || {
                raised.store(true, std::sync::atomic::Ordering::SeqCst);
                // Not `panic!`: the hook of the test harness would print it as a failure
                // of a test that expects it.
                std::panic::resume_unwind(Box::new("the build of the fold broke"));
            });
        });
        assert!(
            raised.load(std::sync::atomic::Ordering::SeqCst),
            "the control: the build was broken"
        );
        assert_eq!(disturbed, undisturbed);
    }

    /// The sweep trims deep after each of its chunks, not only at its end.
    ///
    /// Trimmed to the interactive caps, a chunk leaves a full window of its files'
    /// parse trees, lowered bodies and inference resident under the next chunk's
    /// working set, and that sum is the peak of the whole sweep. The final trim always
    /// runs, so the probe tells the trims apart by the fan-out jobs recorded by then:
    /// one that falls on the end of a chunk inside the run stands between two chunks.
    /// Three chunks give two such ends: a trim after the first chunk alone, or before
    /// the last one alone, misses one of them.
    #[test]
    fn the_sweep_trims_deep_between_its_chunks() {
        let chunk = super::SWEEP_CHUNK.max_files;
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        // One file over the cap of two chunks: the sweep has to split in three.
        for n in 0..=2 * chunk {
            super::super::test_support::write_common_module(
                root,
                &format!("Модуль{n}"),
                true,
                "Процедура Выполнить() Экспорт\nКонецПроцедуры",
            );
        }

        let state = DiagnosticsState::for_workspace(root.to_path_buf());
        join_load(&state);

        let watch = super::sweep_probe::watch();
        let mut opts = sweep_opts();
        opts.max_files = usize::MAX;
        let swept = match state.read_mut(|resident, _| {
            resident
                .workspace_aggregates(&resident.config().clone(), &opts, &RequestCancel::default())
                .files_swept
        }) {
            ResidentOutcome::Ready(swept, _) => swept,
            _ => panic!("expected Ready"),
        };
        assert!(swept > 2 * chunk, "the control: {swept} files do not make a third chunk");
        let trims = watch.deep_trims();
        for chunk_end in [chunk, 2 * chunk] {
            assert!(
                trims.contains(&chunk_end),
                "no deep trim after the chunk that ends at file {chunk_end} of {swept}: \
                 trims after {trims:?} jobs",
            );
        }
    }

    /// The sweep builds one line table per file, however many diagnostics the file has.
    ///
    /// Turning a diagnostic into its output needs the line table of the file's text, and
    /// the sweep already holds one for the file's snippets. A table built again for each
    /// diagnostic costs a pass over the whole text per finding, and a file of thousands of
    /// findings is the one the sweep is slowest on. The output is the same either way, so
    /// only the number of tables built tells the two apart: the watch counts, on every
    /// thread of the pool, the blocks of the size of a table of this file's line count -
    /// a count no other table in the process has. The same lines with a few findings
    /// against hundreds give the cost of what is not per-diagnostic, and the difference
    /// between the two is what each finding added.
    #[test]
    fn the_sweep_builds_one_line_table_per_file_not_one_per_diagnostic() {
        // A prime, so that no other table, vector or slice of 4-byte items in the process
        // happens to have this length.
        const LINES: usize = 7919;
        const FEW: usize = 1;
        const MANY: usize = 300;
        let tables_built = |locals: usize| -> (usize, usize) {
            let mut body = String::from("Процедура Выполнить() Экспорт\n");
            for n in 0..locals {
                body.push_str(&format!("    Перем Пер{n};\n"));
            }
            body.push_str("КонецПроцедуры");
            while body.matches('\n').count() < LINES {
                body.push('\n');
            }
            let dir = stdx::test_temp::tempdir().unwrap();
            super::super::test_support::write_common_module(dir.path(), "Модуль", true, &body);
            let state = DiagnosticsState::for_workspace(dir.path().to_path_buf());
            join_load(&state);

            // After the load: what the workspace builds on its own is not the sweep's.
            let watch = crate::measured_alloc::watch_blocks(LINES * std::mem::size_of::<u32>(), 4);
            let sweep = match state.read_mut(|resident, _| {
                resident.workspace_aggregates(
                    &resident.config().clone(),
                    &sweep_opts(),
                    &RequestCancel::default(),
                )
            }) {
                ResidentOutcome::Ready(sweep, _) => sweep,
                _ => panic!("expected Ready"),
            };
            let findings = sweep
                .aggregates
                .iter()
                .find(|aggregate| aggregate.code == "UnusedLocalVariable")
                .map_or(0, |aggregate| aggregate.count);
            (watch.blocks(), findings)
        };

        let (few, few_findings) = tables_built(FEW);
        let (many, many_findings) = tables_built(MANY);
        assert_eq!(
            (few_findings, many_findings),
            (FEW, MANY),
            "the control: the files hold the findings the stand counts on",
        );
        assert!(few >= 1, "the control: the watch sees the tables of a sweep ({few} blocks)");
        assert!(
            many < few + MANY / 4,
            "{MANY} findings built {many} line tables against {few} for {FEW}: \
             one per finding instead of one per file",
        );
    }

    /// First use builds the resident db over the workspace and resolves a request
    /// path to a FileId, then computes diagnostics for it.
    #[test]
    fn builds_resident_and_serves_file_diagnostics() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);

        let state = DiagnosticsState::for_workspace(root.to_path_buf());
        state.ensure_loading();
        wait_ready(&state);

        let path = module_path(root, "Сервер");
        let out = state.read(|resident, _| {
            let file_id = resident.file_id_for(&path).expect("path resolves to a resident FileId");
            resident.analysis().diagnostics(file_id, &DiagnosticsConfig::default()).len()
        });
        match out {
            ResidentOutcome::Ready(_, _) => {}
            _ => panic!("expected Ready outcome from a loaded db"),
        }
    }

    /// The resident is disk-backed: a workspace file is registered by content revision,
    /// not pinned as a `FileTextInput` overlay, so `file_text_query` re-reads it from disk
    /// under the LRU cap. This is what keeps a whole-workspace resident from OOMing. The
    /// file's text must still be queryable (diagnostics ran above), it just must not be
    /// held resident as a salsa input.
    #[test]
    fn resident_text_is_disk_backed_not_pinned() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);

        let state = DiagnosticsState::for_workspace(root.to_path_buf());
        state.ensure_loading();
        wait_ready(&state);

        let path = module_path(root, "Сервер");
        let out = state.read(|resident, _| {
            let file_id = resident.file_id_for(&path).expect("path resolves to a resident FileId");
            let pinned = resident.db.try_file_text(file_id).is_some();
            let len = resident.analysis().file_text(file_id).len();
            (pinned, len)
        });
        match out {
            ResidentOutcome::Ready((pinned, len), _) => {
                assert!(!pinned, "workspace file must be disk-backed, not pinned as an overlay");
                assert!(len > 0, "disk-backed text must still be readable on demand");
            }
            _ => panic!("expected Ready outcome"),
        }
    }

    /// A path/id disagreement is not repaired by overwriting the resident's existing
    /// registration: the caller must rebuild from the filesystem's complete mapping.
    #[test]
    fn an_added_path_id_collision_requires_rebuild_without_mutating_registration() {
        use base_db::SourceDatabase;

        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        write(root, "Other.bsl", "Процедура Другая()\nКонецПроцедуры\n");

        let state = DiagnosticsState::for_workspace(root.to_path_buf());
        state.ensure_loading();
        wait_ready(&state);

        let target_path = module_path(root, "Сервер");
        let other_path = root.join("Other.bsl");
        let outcome = state.read_mut(|resident, _| {
            let target_id = resident.file_id_for(&target_path).expect("target is resident");
            let other_id = resident.file_id_for(&other_path).expect("other file is resident");
            assert_ne!(target_id, other_id, "collision uses a different existing FileId");

            let database = resident.db.database();
            let source_root =
                database.source_root_input(crate::graph::input::GRAPH_SOURCE_ROOT).root(database);
            let file_set_before = source_root.file_set().clone();
            let target_vfs_path = file_set_before
                .path_for_file(&target_id)
                .expect("target has an existing FileSet path")
                .clone();
            assert_eq!(file_set_before.file_for_path(&target_vfs_path), Some(&target_id));
            assert_eq!(file_set_before.path_for_file(&target_id), Some(&target_vfs_path));
            let revision_before = database.file_revision_input(target_id);
            let revision_value_before = revision_before.revision(database);
            let unreadable_before = revision_before.unreadable(database);
            let salsa_revision_before = salsa::plumbing::current_revision(database);
            let text_before = resident.analysis().file_text(target_id).to_string();
            assert!(
                resident.db.try_file_text(target_id).is_none(),
                "resident text stays disk-backed"
            );

            let key = canonical_key(&target_path);
            resident.by_path.insert(key.clone(), other_id);
            let by_path_before = resident.by_path.get(&key).copied();
            let added = [key.clone()];
            let stats = HashMap::new();

            let result = apply_resident_changes(
                resident,
                &[],
                &added,
                &[],
                &[],
                &HashMap::new(),
                |_| Some(1),
                &stats,
                false,
            );

            assert_eq!(
                result,
                ApplyResidentOutcome::Rebuild,
                "an existing path/id collision requests rebuild"
            );
            assert_eq!(resident.by_path.get(&key).copied(), by_path_before);
            let database = resident.db.database();
            let source_root_after =
                database.source_root_input(crate::graph::input::GRAPH_SOURCE_ROOT).root(database);
            let file_set_after = source_root_after.file_set();
            assert_eq!(file_set_after, &file_set_before, "the FileSet registration is untouched");
            let revision_after = database.file_revision_input(target_id);
            assert_eq!(revision_after.revision(database), revision_value_before);
            assert_eq!(revision_after.unreadable(database), unreadable_before);
            assert_eq!(
                salsa::plumbing::current_revision(database),
                salsa_revision_before,
                "the collision path performs no same-value Salsa write"
            );
            assert!(resident.db.try_file_text(target_id).is_none(), "no pinned text was installed");
            assert_eq!(
                resident.analysis().file_text(target_id).as_str(),
                text_before.as_str(),
                "the known FileId still serves its original disk text"
            );
            result
        });

        assert!(
            matches!(outcome, ResidentOutcome::Ready(ApplyResidentOutcome::Rebuild, _)),
            "the resident reports rebuild required without a partial source mutation"
        );
    }

    /// Whether the source root's file set maps `path` to a FileId, which is what a consumer
    /// of the db sees as the file being present.
    fn file_set_serves(resident: &DiagnosticsResident, path: &str) -> bool {
        resident
            .vfs_file_id_for_test(Path::new(path))
            .is_some_and(|file_id| resident.file_set_has_for_test(file_id))
    }

    /// Control for the batch test below: an applied add with no rebuild request is published.
    /// Without it, a generation that does not move could be a fault of the probe rather
    /// than of the batch.
    #[test]
    fn an_applied_add_without_a_rebuild_request_advances_the_generation() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);

        let mut resident = DiagnosticsState::build_resident_for_test(root);

        write(
            root,
            "CommonModules/Добавленный/Ext/Module.bsl",
            "Процедура Добавленная()\nКонецПроцедуры\n",
        );
        let added = canonical_key(&module_path(root, "Добавленный"));

        let (rebuild, applied, before, after) = {
            let resident = &mut resident;
            let before = resident.db.snapshot().generation;
            let outcome = apply_resident_changes(
                resident,
                &[],
                std::slice::from_ref(&added),
                &[],
                &[],
                &HashMap::new(),
                |_| None,
                &HashMap::new(),
                false,
            );
            let rebuild = matches!(outcome, ApplyResidentOutcome::Rebuild);
            let applied = file_set_serves(resident, &added);
            (rebuild, applied, before, resident.db.snapshot().generation)
        };

        assert!(!rebuild, "a readable add needs no rebuild");
        assert!(applied, "the add reached the file set, or the control proves nothing");
        assert!(after > before, "an applied add is published: generation {before} -> {after}");
    }

    /// `UseOrdinaryFormInManagedApplication` decides where ordinary forms are judged in
    /// the resident as in the CLI and the LSP: read at the build, reread on an edit of
    /// `Configuration.xml`.
    #[test]
    fn the_resident_follows_the_ordinary_form_setting_of_the_configuration() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = &dir.path().canonicalize().unwrap();
        sample_workspace(root);
        let xml = |value: &str| {
            format!(
                "<MetaDataObject><Configuration><Properties>\
                 <UseOrdinaryFormInManagedApplication>{value}</UseOrdinaryFormInManagedApplication>\
                 </Properties></Configuration></MetaDataObject>"
            )
        };
        write(root, "Configuration.xml", &xml("false"));
        let setting = |resident: &DiagnosticsResident| {
            resident.db.env_options().ordinary_forms_in_managed_app
        };

        let mut resident = DiagnosticsState::build_resident_for_test(root);
        assert_eq!(setting(&resident), Some(false));

        write(root, "Configuration.xml", &xml("true"));
        let outcome = apply_resident_changes(
            &mut resident,
            &[root.join("Configuration.xml")],
            &[],
            &[],
            &[],
            &HashMap::new(),
            |_| None,
            &HashMap::new(),
            false,
        );
        let rebuild = matches!(outcome, ApplyResidentOutcome::Rebuild);
        assert!(!rebuild, "an edit inside the configuration root is applied in place");
        assert_eq!(setting(&resident), Some(true));
    }

    /// `<DefaultRunMode>` decides whether the managed thick client compiles object
    /// modules in the resident as in the CLI and the LSP: read at the build, reread on
    /// an edit of `Configuration.xml`.
    #[test]
    fn the_resident_follows_the_run_mode_of_the_configuration() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = &dir.path().canonicalize().unwrap();
        sample_workspace(root);
        let xml = |mode: &str| {
            format!(
                "<MetaDataObject><Configuration><Properties>\
                 <DefaultRunMode>{mode}</DefaultRunMode>\
                 </Properties></Configuration></MetaDataObject>"
            )
        };
        write(root, "Configuration.xml", &xml("ManagedApplication"));

        let mut resident = DiagnosticsState::build_resident_for_test(root);
        assert!(resident.db.env_options().managed_run_mode);

        write(root, "Configuration.xml", &xml("OrdinaryApplication"));
        let outcome = apply_resident_changes(
            &mut resident,
            &[root.join("Configuration.xml")],
            &[],
            &[],
            &[],
            &HashMap::new(),
            |_| None,
            &HashMap::new(),
            false,
        );
        let rebuild = matches!(outcome, ApplyResidentOutcome::Rebuild);
        assert!(!rebuild, "an edit inside the configuration root is applied in place");
        assert!(!resident.db.env_options().managed_run_mode);
    }

    /// The diagnostics `ordinaryAppSupport` derived from `<DefaultRunMode>`, and the
    /// execution model with it, follow an edit of `Configuration.xml` applied in place,
    /// as a fresh build would read them.
    #[test]
    fn the_resident_rederives_ordinary_app_support_on_a_configuration_edit() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = &dir.path().canonicalize().unwrap();
        sample_workspace(root);
        let xml = |mode: &str| {
            format!(
                "<MetaDataObject><Configuration><Properties>\
                 <DefaultRunMode>{mode}</DefaultRunMode>\
                 </Properties></Configuration></MetaDataObject>"
            )
        };
        write(root, "Configuration.xml", &xml("ManagedApplication"));

        let mut resident = DiagnosticsState::build_resident_for_test(root);
        assert!(!resident.config().ordinary_app_support);

        write(root, "Configuration.xml", &xml("OrdinaryApplication"));
        let outcome = apply_resident_changes(
            &mut resident,
            &[root.join("Configuration.xml")],
            &[],
            &[],
            &[],
            &HashMap::new(),
            |_| None,
            &HashMap::new(),
            false,
        );
        let rebuild = matches!(outcome, ApplyResidentOutcome::Rebuild);
        assert!(!rebuild, "an edit inside the configuration root is applied in place");
        assert!(resident.config().ordinary_app_support);
        assert!(
            resident.db.env_options().ordinary_app_support,
            "the resident's execution model follows the same value, as in the CLI and the LSP"
        );
    }

    /// What a consumer of the resident sees for one path: the generation it is served at,
    /// the registrations and holes behind the file set, and whether the file set serves
    /// the path.
    #[derive(Debug, PartialEq)]
    struct ResidentView {
        generation: u64,
        registrations: usize,
        holes: usize,
        registered: bool,
        served: bool,
    }

    fn resident_view(resident: &DiagnosticsResident, path: &str) -> ResidentView {
        ResidentView {
            generation: resident.db.snapshot().generation,
            registrations: resident.by_path.len(),
            holes: resident.holes.len(),
            registered: resident.by_path.contains_key(path),
            served: file_set_serves(resident, path),
        }
    }

    /// A batch that adds a readable file and also modifies a body the resident never
    /// admitted asks for a rebuild, and that answer covers the whole batch. Applying the
    /// add first would put it into the db and the file set with no generation published
    /// for it, so followers would not see it until the rebuild lands. The batch must
    /// leave the resident exactly as it was.
    #[test]
    fn a_batch_that_requests_a_rebuild_mutates_nothing() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);

        let mut resident = DiagnosticsState::build_resident_for_test(root);

        write(
            root,
            "CommonModules/Добавленный/Ext/Module.bsl",
            "Процедура Добавленная()\nКонецПроцедуры\n",
        );
        write(
            root,
            "CommonModules/Неизвестный/Ext/Module.bsl",
            "Процедура Неизвестная()\nКонецПроцедуры\n",
        );
        let added = canonical_key(&module_path(root, "Добавленный"));
        let unknown = canonical_key(&module_path(root, "Неизвестный"));
        let stats = HashMap::from([(unknown.clone(), 1u64)]);

        let (rebuild, before, after) = {
            let resident = &mut resident;
            let before = resident_view(resident, &added);
            let outcome = apply_resident_changes(
                resident,
                &[],
                std::slice::from_ref(&added),
                std::slice::from_ref(&unknown),
                &[],
                &HashMap::new(),
                |path| (path == unknown.as_str()).then_some(2),
                &stats,
                false,
            );
            let rebuild = matches!(outcome, ApplyResidentOutcome::Rebuild);
            (rebuild, before, resident_view(resident, &added))
        };

        assert!(
            !before.served,
            "the add is not in the resident before the batch, or the check proves nothing"
        );
        assert!(rebuild, "a modified path the resident never admitted requests a rebuild");
        assert_eq!(after, before, "a batch that requests a rebuild leaves the resident as it was");
    }

    /// The resident loads the project's `bsl-analyzer.toml` and exposes it as the
    /// effective config, so `file`/`workspace` honour the same disabled rules and tuned
    /// thresholds as LSP and CLI — not analyzer defaults.
    #[test]
    fn resident_config_reflects_project_toml() {
        use ide::DiagnosticCode;

        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        write(
            root,
            "bsl-analyzer.toml",
            "[source]\nroot = \".\"\n\n\
             [diagnostics.parameters]\n\
             Typo = false\n\n\
             [diagnostics.parameters.LineLength]\n\
             maxLineLength = 200\n",
        );

        let state = DiagnosticsState::for_workspace(root.to_path_buf());
        state.ensure_loading();
        wait_ready(&state);

        let out = state.read(|resident, _| {
            let config = resident.config();
            (
                config.is_disabled(DiagnosticCode::Typo),
                config.get_int(DiagnosticCode::LineLength, "maxLineLength"),
            )
        });
        match out {
            ResidentOutcome::Ready((typo_disabled, line_len), _) => {
                assert!(typo_disabled, "project toml disables Typo");
                assert_eq!(line_len, Some(200), "project toml sets the LineLength threshold");
            }
            _ => panic!("expected Ready outcome"),
        }
    }

    /// A `diagnostics file` request may pass a workspace-relative path; it must resolve
    /// against the workspace root, not the process CWD.
    #[test]
    fn file_id_resolves_relative_path_against_workspace_root() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);

        let state = DiagnosticsState::for_workspace(root.to_path_buf());
        state.ensure_loading();
        wait_ready(&state);

        let rel = Path::new("CommonModules/Сервер/Ext/Module.bsl");
        let abs = module_path(root, "Сервер");
        let found = state.read(|resident, _| {
            (resident.file_id_for(rel).is_some(), resident.file_id_for(&abs).is_some())
        });
        match found {
            ResidentOutcome::Ready((rel_ok, abs_ok), _) => {
                assert!(rel_ok, "relative path resolves against the workspace root");
                assert!(abs_ok, "absolute path still resolves");
            }
            _ => panic!("expected Ready"),
        }
    }

    /// An absolute path already names one file, so a root cannot also be honoured: joining
    /// them keeps the absolute path and drops the root SILENTLY, which is how a request
    /// naming an extension gets answered from the configuration. The refusal is what keeps
    /// that from happening, and it names which of the two facts was the problem — an
    /// unregistered root calls for a different correction than a self-contradicting pair.
    #[test]
    fn a_rooted_pair_is_refused_rather_than_resolved_against_the_wrong_root() {
        use super::super::test_support::{
            extension_root_id, workspace_with_an_outside_extension, SHARED_MODULE_REL,
        };
        let (_dir, workspace, extension) = workspace_with_an_outside_extension();
        let root_id = extension_root_id(&workspace, &extension);

        let state = DiagnosticsState::for_workspace(workspace.clone());
        state.ensure_loading();
        wait_ready(&state);

        let outcome = state.read(|resident, _| {
            let absolute = workspace.join(SHARED_MODULE_REL);
            (
                resident.resolve_rooted_path(Some(&root_id), &absolute),
                resident.resolve_rooted_path(Some("нет-такого"), Path::new(SHARED_MODULE_REL)),
                resident.resolve_rooted_path(Some(""), &absolute),
                resident.resolve_rooted_path(None, Path::new(SHARED_MODULE_REL)),
                resident.resolve_rooted_path(Some(&root_id), Path::new(SHARED_MODULE_REL)),
            )
        });
        let ResidentOutcome::Ready((absolute_under_root, unknown, empty_root, no_root, rooted), _) =
            outcome
        else {
            panic!("expected Ready");
        };

        assert_eq!(
            absolute_under_root,
            Err(RootedPathError::AbsolutePathWithRootId(root_id.clone())),
            "an absolute path under a root is refused, not silently read as itself",
        );
        assert_eq!(
            unknown,
            Err(RootedPathError::RootNotRegistered("нет-такого".to_owned())),
            "an unregistered root is refused by its own name",
        );
        assert_eq!(
            empty_root.as_deref(),
            Ok(workspace.join(SHARED_MODULE_REL).as_path()),
            "the configuration's id over an absolute path is not a contradiction",
        );
        assert_eq!(
            no_root.as_deref(),
            Ok(Path::new(SHARED_MODULE_REL)),
            "saying nothing about roots keeps the path exactly as it came",
        );
        assert_eq!(
            rooted.as_deref(),
            Ok(extension.join(SHARED_MODULE_REL).as_path()),
            "and the pair resolves through the root's own declared spelling",
        );
    }

    /// A request path is read against a root, so it has to stay inside it. `Path::join` keeps
    /// `..` and the lookup canonicalises afterwards, so without the check the pair
    /// (extension root, `../ws/<модуль>`) resolves to the CONFIGURATION's module — the same
    /// silent mis-answer this node exists to prevent, arriving through the other half of the
    /// pair.
    #[test]
    fn a_path_that_climbs_out_of_its_root_is_refused() {
        use super::super::test_support::{
            extension_root_id, workspace_with_an_outside_extension, SHARED_MODULE_REL,
        };
        let (_dir, workspace, extension) = workspace_with_an_outside_extension();
        let root_id = extension_root_id(&workspace, &extension);
        let state = DiagnosticsState::for_workspace(workspace.clone());
        state.ensure_loading();
        wait_ready(&state);

        let escaping = format!("../ws/{SHARED_MODULE_REL}");
        let outcome = state.read(|resident, _| {
            (
                resident.resolve_rooted_path(Some(&root_id), Path::new(&escaping)),
                // The stand is only honest if that spelling really does reach a served file:
                // refusing a path that resolves to nothing would prove nothing at all.
                resident.file_id_for(&extension.join(&escaping)),
                resident.file_id_for(&workspace.join(SHARED_MODULE_REL)),
            )
        });
        let ResidentOutcome::Ready((refused, escaped_to, configuration), _) = outcome else {
            panic!("expected Ready");
        };

        assert!(
            escaped_to.is_some() && escaped_to == configuration,
            "the stand is real: joined and canonicalised, that spelling names the \
             configuration's module — a file the resident serves, under the other root",
        );
        assert_eq!(refused, Err(RootedPathError::PathIsNotPlainRelative(root_id)));
    }

    /// Two spellings that look like corner cases and are decided by one rule. `..` is refused
    /// whether or not it would have come back inside the root — resolving it is the kernel's
    /// job, and no producer of keys emits it. A link is not refused at all: it sits inside the
    /// root, so it is a file of that root, and it reads as its target the way it would for
    /// anything else opening that path.
    #[cfg(unix)]
    #[test]
    fn a_link_inside_the_root_is_its_file_while_any_dotdot_is_refused() {
        use super::super::test_support::{
            extension_root_id, workspace_with_an_outside_extension, SHARED_MODULE_REL,
        };
        let (_dir, workspace, extension) = workspace_with_an_outside_extension();
        let root_id = extension_root_id(&workspace, &extension);
        // A link inside the extension pointing at the configuration's module: no `..`, and the
        // lookup canonicalises straight into the other root.
        let alias = extension.join("Alias.bsl");
        std::os::unix::fs::symlink(workspace.join(SHARED_MODULE_REL), &alias).unwrap();

        let state = DiagnosticsState::for_workspace(workspace.clone());
        state.ensure_loading();
        wait_ready(&state);

        let detour = "CommonModules/Общий/../Общий/Ext/Module.bsl";
        let outcome = state.read(|resident, _| {
            (
                resident.resolve_rooted_path(Some(&root_id), Path::new(detour)),
                resident.resolve_rooted_path(Some(&root_id), Path::new("Alias.bsl")),
                resident.file_id_for(&workspace.join(SHARED_MODULE_REL)),
                resident.file_id_for(&alias),
            )
        });
        let ResidentOutcome::Ready((detour, aliased, configuration, through_alias), _) = outcome
        else {
            panic!("expected Ready");
        };

        assert_eq!(
            detour,
            Err(RootedPathError::PathIsNotPlainRelative(root_id.clone())),
            "`..` is refused by its name, not by where it would have landed: the same file is \
             reachable by its plain spelling, and that is the one to send",
        );
        assert!(
            through_alias.is_some() && through_alias == configuration,
            "the stand is real: followed, the link reaches the configuration's module",
        );
        // A link sitting in the extension is a file of the extension, and reading it yields
        // its target — the same answer any tool opening that path gives. The pair still names
        // one file; what it does not promise is that the bytes live in this directory tree.
        assert_eq!(
            aliased.as_deref(),
            Ok(extension.join("Alias.bsl").as_path()),
            "a name that stays inside its root is honoured, link or not",
        );
    }

    /// An escape does not have to land in ANOTHER root to be an escape. Asking who owns the
    /// landing place misses exactly this: the target belongs to no root canonically, so the
    /// attribution falls back to the walked spelling — which is this very join — and the root
    /// the caller named matches itself, `..` and all. The question that catches it is asked of
    /// the name, not of the destination.
    #[cfg(unix)]
    #[test]
    fn an_escape_into_ground_no_root_owns_is_still_an_escape() {
        use super::super::test_support::{
            extension_root_id, workspace_with_an_outside_extension, write, SHARED_MODULE_REL,
        };
        let (dir, workspace, extension) = workspace_with_an_outside_extension();
        let root_id = extension_root_id(&workspace, &extension);
        // Served by the resident, under the configuration, but canonically outside every root.
        let outside = dir.path().join("served-outside");
        std::fs::create_dir_all(&outside).unwrap();
        write(
            &outside,
            SHARED_MODULE_REL,
            "&НаСервере\nФункция Наружная() Экспорт Возврат 1; КонецФункции\n",
        );
        std::os::unix::fs::symlink(&outside, workspace.join("Linked")).unwrap();

        let state = DiagnosticsState::for_workspace(workspace.clone());
        state.ensure_loading();
        wait_ready(&state);

        let escaping = format!("../ws/Linked/{SHARED_MODULE_REL}");
        let outcome = state.read(|resident, _| {
            (
                resident.resolve_rooted_path(Some(&root_id), Path::new(&escaping)),
                resident.file_id_for(&outside.join(SHARED_MODULE_REL)).is_some(),
            )
        });
        let ResidentOutcome::Ready((refused, served), _) = outcome else {
            panic!("expected Ready")
        };

        assert!(served, "the stand is real: that file is one the resident serves");
        assert_eq!(refused, Err(RootedPathError::PathIsNotPlainRelative(root_id)));
    }

    /// The rule is about the SPELLING, and every way of spelling something the root does not
    /// contain is refused by it — not just `..`. The Windows cases are the reason it is written
    /// that way: neither a leading separator nor a drive-relative name counts as absolute
    /// there, so the earlier `..`-only rule let both through, and `join` throws the base away
    /// for each. Checked here on every platform, because it is the spelling that is rejected,
    /// not the filesystem's reading of it.
    #[test]
    fn only_plain_relative_names_are_read_against_a_root() {
        use super::super::test_support::{
            extension_root_id, workspace_with_an_outside_extension, SHARED_MODULE_REL,
        };
        let (_dir, workspace, extension) = workspace_with_an_outside_extension();
        let root_id = extension_root_id(&workspace, &extension);
        let state = DiagnosticsState::for_workspace(workspace.clone());
        state.ensure_loading();
        wait_ready(&state);

        let refused = |resident: &DiagnosticsResident, spelling: &str| {
            resident.resolve_rooted_path(Some(&root_id), Path::new(spelling))
                == Err(RootedPathError::PathIsNotPlainRelative(root_id.clone()))
        };
        let outcome = state.read(|resident, _| {
            (
                refused(resident, "../ws/CommonModules/Общий/Ext/Module.bsl"),
                refused(resident, "./CommonModules/Общий/Ext/Module.bsl"),
                // Parsed as a root and a drive only on Windows; on Unix a backslash is an
                // ordinary character, so these are plain file names that stay inside the root.
                // The rule reads COMPONENTS for exactly that reason — the hazard is in how the
                // platform splits a path, not in the characters.
                cfg!(windows) == refused(resident, "\\Windows\\M.bsl"),
                cfg!(windows) == refused(resident, "C:M.bsl"),
                resident.resolve_rooted_path(Some(&root_id), Path::new(SHARED_MODULE_REL)),
                // An unregistered root is named FIRST: fixing the path would not help.
                resident.resolve_rooted_path(Some("нет-такого"), Path::new("../M.bsl")),
            )
        });
        let ResidentOutcome::Ready((climbing, dotted, rooted, drive, plain, unknown), _) = outcome
        else {
            panic!("expected Ready");
        };

        assert!(climbing, "`..` cannot be resolved here, so it is not read at all");
        assert!(dotted, "`.` survives into the graph id, which was built without one");
        assert!(rooted, "a leading separator is refused wherever the platform reads it as one");
        assert!(drive, "and so is a drive-relative spelling, absolute or not");
        assert_eq!(
            plain.as_deref(),
            Ok(extension.join(SHARED_MODULE_REL).as_path()),
            "while a plain name — the only shape a key is ever built in — resolves",
        );
        assert_eq!(unknown, Err(RootedPathError::RootNotRegistered("нет-такого".to_owned())));
    }

    /// The table keeps a file that lies outside every root under the root the walk reached it
    /// through, and the index hands out exactly such keys: a directory link out of the tree is
    /// walked (the enumerator follows links), so the hit reads `(configuration, Linked/M.bsl)`
    /// while the file itself canonicalises far away. A test for containment would refuse the
    /// index's own key — asking the table who OWNS the path accepts it and still refuses the
    /// escapes.
    #[cfg(unix)]
    #[test]
    fn a_key_of_a_file_reached_through_a_link_out_of_the_tree_still_resolves() {
        use super::super::test_support::{sample_workspace, write};
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let outside = dir.path().join("outside-tree");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        sample_workspace(&workspace);
        write(
            &outside,
            "CommonModules/Связанный/Ext/Module.bsl",
            "&НаСервере\nФункция Связанная() Экспорт Возврат 1; КонецФункции\n",
        );
        std::os::unix::fs::symlink(&outside, workspace.join("Linked")).unwrap();

        let state = DiagnosticsState::for_workspace(workspace.clone());
        state.ensure_loading();
        wait_ready(&state);

        let through_the_link = "Linked/CommonModules/Связанный/Ext/Module.bsl";
        let outcome = state.read(|resident, _| {
            let resolved = resident.resolve_rooted_path(Some(""), Path::new(through_the_link));
            let served = resolved.as_ref().ok().and_then(|path| resident.file_id_for(path));
            (resolved.is_ok(), served.is_some())
        });
        let ResidentOutcome::Ready((accepted, served), _) = outcome else {
            panic!("expected Ready")
        };

        assert!(accepted, "the configuration's key for a linked file is not an escape");
        assert!(served, "and it names a file this resident serves");
    }

    /// The resident's metadata substrate resolves a common module's `Ext/Module.bsl`
    /// back to the SAME FileId the resident indexed for it. This guards the seeding
    /// invariant: the VFS is pre-seeded with the resident's `.bsl` ids before the
    /// bootstrap interns the metadata XML on top, so the reverse index carries the
    /// resident's own id. Were the ids unseeded, the bootstrap would drop the back-link
    /// and `common_module_for_file_id` would return `None`.
    #[test]
    fn resident_substrate_backlinks_common_module_to_its_own_file_id() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);

        let state = DiagnosticsState::for_workspace(root.to_path_buf());
        state.ensure_loading();
        wait_ready(&state);

        let module = module_path(root, "Сервер");
        let project = project_model::Project::new(root).expect("valid test project");
        let config_root = project
            .source_path()
            .canonicalize()
            .unwrap_or_else(|_| project.source_path().to_path_buf());
        let root_key = config_root.to_string_lossy().into_owned();

        let out = state.read(|resident, _| {
            let file_id = resident.file_id_for(&module).expect("module .bsl resolves to a FileId");
            let listing_present = resident.db.metadata_listing(&root_key).is_some();
            let resolved = resident.db.common_module_for_file_id(file_id).is_some();
            (listing_present, resolved)
        });
        match out {
            ResidentOutcome::Ready((listing_present, resolved), _) => {
                assert!(
                    listing_present,
                    "the metadata substrate must be bootstrapped for the config root"
                );
                assert!(
                    resolved,
                    "the substrate must resolve the common module through the resident's own id"
                );
            }
            _ => panic!("expected Ready outcome from a loaded db"),
        }
    }

    fn sweep_opts() -> super::super::SweepOptions {
        super::super::SweepOptions {
            min_severity: ide::SeverityBucket::Hint,
            codes: Vec::new(),
            max_files: 1000,
        }
    }

    /// A sweep cancelled before it starts does not select its files either.
    ///
    /// The workers observe the cancel through their own salsa handles, but the
    /// selection runs ahead of them — and with `max_files` at zero no worker runs at
    /// all. The out-of-scope counter is what makes the difference visible: a sweep that
    /// walked the workspace after the cancel would have counted the excluded files.
    #[test]
    fn a_cancelled_sweep_does_not_even_select_its_files() {
        use std::sync::Arc;

        use crate::cancel::RequestCancel;

        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        super::super::test_support::write_common_module(
            root,
            "Клиент",
            false,
            "&НаКлиенте\nПроцедура Показать() Экспорт КонецПроцедуры",
        );

        let state = DiagnosticsState::for_workspace(root.to_path_buf());
        state.ensure_loading();
        wait_ready(&state);

        let cancelled = RequestCancel::default();
        cancelled.cancel_all();
        let out = state.read_mut(|resident, _| {
            let workdir =
                resident.workspace_root().canonicalize().expect("workspace root canonicalizes");
            let module = module_path(root, "Сервер").canonicalize().expect("module exists");
            let rel = module
                .strip_prefix(&workdir)
                .expect("module under workspace root")
                .to_string_lossy()
                .into_owned();
            let scope =
                Arc::new(base_db::AnalysisScope::from_report("vendor", &workdir, [(rel, None)]));

            let mut config = resident.config().clone();
            config.scope = Some(scope);
            let mut opts = sweep_opts();
            // No worker runs at all: whatever observes the cancel here is the selection.
            opts.max_files = 0;
            let sweep = resident.workspace_aggregates(&config, &opts, &cancelled);
            (resident.file_count(), sweep)
        });
        match out {
            ResidentOutcome::Ready((file_count, sweep), _) => {
                assert!(sweep.cancelled, "the sweep must report the cancellation");
                assert_eq!(sweep.files_swept, 0);
                assert_eq!(sweep.files_total, file_count, "coverage still describes the config");
                assert_eq!(
                    sweep.files_out_of_scope, 0,
                    "the cancelled sweep walked and classified the workspace anyway"
                );
            }
            _ => panic!("expected Ready"),
        }
    }

    /// Under a vendor-diff scope the sweep analyses only files with changed lines;
    /// the excluded rest is counted so the coverage bookkeeping stays honest.
    #[test]
    #[cfg_attr(
        windows,
        ignore = "path-spelling: the scope admits no module because the report path and the resident path are spelled differently on Windows"
    )]
    fn sweep_under_scope_excludes_unchanged_files_and_counts_them() {
        use std::sync::Arc;

        use crate::cancel::RequestCancel;

        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        // A second module, so the scope has something to exclude.
        super::super::test_support::write_common_module(
            root,
            "Клиент",
            false,
            "&НаКлиенте\nПроцедура Показать() Экспорт КонецПроцедуры",
        );

        let state = DiagnosticsState::for_workspace(root.to_path_buf());
        state.ensure_loading();
        wait_ready(&state);

        let out = state.read_mut(|resident, _| {
            let workdir =
                resident.workspace_root().canonicalize().expect("workspace root canonicalizes");
            let module = module_path(root, "Сервер").canonicalize().expect("module exists");
            let rel = module
                .strip_prefix(&workdir)
                .expect("module under workspace root")
                .to_string_lossy()
                .into_owned();
            let scope =
                Arc::new(base_db::AnalysisScope::from_report("vendor", &workdir, [(rel, None)]));

            let mut config = resident.config().clone();
            config.scope = Some(scope);
            let sweep =
                resident.workspace_aggregates(&config, &sweep_opts(), &RequestCancel::default());
            (resident.file_count(), sweep)
        });
        match out {
            ResidentOutcome::Ready((file_count, sweep), _) => {
                assert!(file_count > 1, "the fixture must contain more than one .bsl");
                assert_eq!(sweep.files_total, file_count);
                assert_eq!(
                    sweep.files_out_of_scope,
                    file_count - 1,
                    "everything except the admitted module must be excluded"
                );
                assert_eq!(sweep.files_swept, 1, "only the in-scope module is analysed");
            }
            _ => panic!("expected Ready"),
        }
    }

    /// A sweep whose cancellation was requested before it started produces an honest
    /// partial result (no files, `cancelled` set) and leaves the resident fully
    /// usable: a follow-up sweep with a fresh token registry completes normally —
    /// cancellation touches only per-worker clone tokens, never the master db.
    #[test]
    fn pre_cancelled_sweep_is_partial_and_leaves_the_resident_usable() {
        use crate::cancel::RequestCancel;

        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);

        let state = DiagnosticsState::for_workspace(root.to_path_buf());
        state.ensure_loading();
        wait_ready(&state);

        let cancelled_sweep = RequestCancel::default();
        cancelled_sweep.cancel_all();
        let out = state.read_mut(|resident, _| {
            resident.workspace_aggregates(
                &resident.config().clone(),
                &sweep_opts(),
                &cancelled_sweep,
            )
        });
        match out {
            ResidentOutcome::Ready(sweep, _) => {
                assert!(sweep.cancelled, "the sweep must report the cancellation");
                assert_eq!(sweep.files_swept, 0, "no file completes under a pre-cancelled sweep");
                assert!(sweep.aggregates.is_empty());
                assert_eq!(sweep.files_total, 1, "coverage bookkeeping still describes the config");
            }
            _ => panic!("expected Ready outcome"),
        }

        let out = state.read_mut(|resident, _| {
            resident.workspace_aggregates(
                &resident.config().clone(),
                &sweep_opts(),
                &RequestCancel::default(),
            )
        });
        match out {
            ResidentOutcome::Ready(sweep, _) => {
                assert!(!sweep.cancelled);
                assert_eq!(sweep.files_swept, 1, "a fresh sweep over the same resident completes");
            }
            _ => panic!("expected Ready outcome"),
        }
    }

    /// The core mechanism the sweep relies on, exercised deterministically: a
    /// cancelled salsa token of a worker-style db clone unwinds an in-flight
    /// diagnostics computation with `Cancelled::Local` (mid-file, not just at the
    /// file-boundary check), the catch contains the unwind, and the master handle
    /// keeps serving queries afterwards.
    #[test]
    fn cancelled_clone_token_unwinds_a_diagnostics_query() {
        use ide::DiagnosticsConfig;
        use std::panic::AssertUnwindSafe;

        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);

        let state = DiagnosticsState::for_workspace(root.to_path_buf());
        state.ensure_loading();
        wait_ready(&state);

        let path = module_path(root, "Сервер");
        let out = state.read(|resident, _| {
            let file_id = resident.file_id_for(&path).expect("path resolves to a resident FileId");

            let analysis = resident.analysis();
            salsa::Database::cancellation_token(analysis.database()).cancel();
            let caught = salsa::Cancelled::catch(AssertUnwindSafe(|| {
                analysis.diagnostics(file_id, &DiagnosticsConfig::default()).len()
            }));
            let unwound = matches!(caught, Err(salsa::Cancelled::Local));

            // A fresh clone is a different salsa handle with its own token: the
            // same query must complete normally after the first clone's cancel —
            // reaching the return proves it did not unwind.
            let _ = resident.analysis().diagnostics(file_id, &DiagnosticsConfig::default());
            unwound
        });
        match out {
            ResidentOutcome::Ready(unwound, _) => {
                assert!(unwound, "a cancelled clone token must unwind the query with Local");
            }
            _ => panic!("expected Ready outcome"),
        }
    }

    /// A cancel arriving after the sweep completed is a no-op: the result is already
    /// final and the resident keeps serving per-file diagnostics.
    #[test]
    fn late_cancel_after_sweep_completion_is_a_noop() {
        use crate::cancel::RequestCancel;
        use ide::DiagnosticsConfig;

        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);

        let state = DiagnosticsState::for_workspace(root.to_path_buf());
        state.ensure_loading();
        wait_ready(&state);

        let cancel = RequestCancel::default();
        let out = state.read_mut(|resident, _| {
            resident.workspace_aggregates(&resident.config().clone(), &sweep_opts(), &cancel)
        });
        let sweep = match out {
            ResidentOutcome::Ready(sweep, _) => sweep,
            _ => panic!("expected Ready outcome"),
        };
        assert!(!sweep.cancelled);
        assert_eq!(sweep.files_swept, 1);

        cancel.cancel_all();

        let path = module_path(root, "Сервер");
        let out = state.read(|resident, _| {
            let file_id = resident.file_id_for(&path).expect("path resolves to a resident FileId");
            resident.analysis().diagnostics(file_id, &DiagnosticsConfig::default()).len()
        });
        assert!(
            matches!(out, ResidentOutcome::Ready(_, _)),
            "the resident must keep serving per-file diagnostics after a late cancel"
        );
    }

    /// A symlink inside the config tree must not drop the common module's back-link.
    #[cfg(unix)]
    #[test]
    fn resident_substrate_backlinks_common_module_through_symlinked_dir() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let base = dir.path();
        let root = base.join("ws");
        std::fs::create_dir_all(&root).unwrap();
        let real = base.join("real");
        super::super::test_support::write_common_module(
            &real,
            "Сервер",
            true,
            "&НаСервере\nФункция Ч() Экспорт КонецФункции",
        );
        std::os::unix::fs::symlink(real.join("CommonModules"), root.join("CommonModules")).unwrap();

        let state = DiagnosticsState::for_workspace(root.clone());
        state.ensure_loading();
        wait_ready(&state);

        let module = root.join("CommonModules/Сервер/Ext/Module.bsl");
        let out = state.read(|resident, _| {
            let file_id = resident.file_id_for(&module).expect("module .bsl resolves to a FileId");
            resident.db.common_module_for_file_id(file_id).is_some()
        });
        match out {
            ResidentOutcome::Ready(resolved, _) => assert!(
                resolved,
                "back-link must resolve through a symlinked config subtree via the canonicalising fallback"
            ),
            _ => panic!("expected Ready outcome from a loaded db"),
        }
    }

    /// A pause reached mid-batch must defer the whole batch before the first mutation: the
    /// already-read first file must not land in the resident without a publication.
    #[test]
    fn a_pause_mid_preflight_leaves_the_resident_untouched() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let base = dir.path();
        let root = base.join("ws");
        sample_workspace(&root);
        let paused = root.join("Paused");
        std::fs::create_dir_all(&paused).unwrap();
        let first = root.join("First.bsl");
        let second = paused.join("Second.bsl");
        let mut resident = DiagnosticsState::build_resident_for_test(&root);
        let before = resident.db.snapshot().generation;
        std::fs::write(&first, "Функция П() Экспорт КонецФункции\n").unwrap();
        std::fs::write(&second, "Функция В() Экспорт КонецФункции\n").unwrap();
        stdx::read_gate::register_gate(stdx::read_gate::PauseGate::with_ttl(
            &paused,
            std::time::Duration::ZERO,
        ));
        stdx::read_gate::pause(&paused, std::time::Duration::from_secs(60)).unwrap();
        let added = vec![canonical_key(&first), canonical_key(&second)];
        let outcome = apply_resident_changes(
            &mut resident,
            &[],
            &added,
            &[],
            &[],
            &HashMap::new(),
            |_| None,
            &HashMap::new(),
            false,
        );
        stdx::read_gate::resume(&paused).unwrap();
        stdx::read_gate::unregister(&paused);
        assert!(matches!(outcome, ApplyResidentOutcome::Deferred), "{outcome:?}");
        assert!(!resident.by_path.contains_key(&added[0]), "the first add must not land");
        assert!(!file_set_serves(&resident, &added[0]));
        assert_eq!(resident.db.snapshot().generation, before, "no generation moved");
    }

    #[cfg(unix)]
    #[test]
    fn a_pause_on_a_walked_alias_defers_an_apply() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let base = dir.path();
        let root = base.join("ws");
        sample_workspace(&root);
        let mut resident = DiagnosticsState::build_resident_for_test(&root);
        let real = base.join("real");
        std::fs::create_dir_all(real.join("CommonModules/New/Ext")).unwrap();
        std::fs::write(
            real.join("CommonModules/New/Ext/Module.bsl"),
            "Процедура Н() КонецПроцедуры\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("Paused")).unwrap();
        std::os::unix::fs::symlink(&real, root.join("Paused/link")).unwrap();
        let walked = root.join("Paused/link/CommonModules/New/Ext/Module.bsl");
        let canonical = walked.canonicalize().unwrap();
        let key = canonical_key(&canonical);
        stdx::read_gate::register_gate(stdx::read_gate::PauseGate::with_ttl(
            &root.join("Paused"),
            std::time::Duration::ZERO,
        ));
        stdx::read_gate::pause(&root.join("Paused"), std::time::Duration::from_secs(60)).unwrap();
        let aliases = HashMap::from([(key.clone(), walked)]);
        let outcome = apply_resident_changes(
            &mut resident,
            &[],
            std::slice::from_ref(&key),
            &[],
            &[],
            &aliases,
            |_| None,
            &HashMap::new(),
            false,
        );
        stdx::read_gate::resume(&root.join("Paused")).unwrap();
        stdx::read_gate::unregister(&root.join("Paused"));
        assert_eq!(outcome, ApplyResidentOutcome::Deferred);
        assert!(!resident.by_path.contains_key(&key));
    }

    /// A file added after the load under a symlinked directory must inherit the walked
    /// spelling, or a pause on the workspace root would not cover its lazy disk read.
    #[cfg(unix)]
    #[test]
    fn an_added_file_through_a_symlinked_dir_inherits_the_walked_alias() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let base = dir.path();
        let root = base.join("ws");
        std::fs::create_dir_all(&root).unwrap();
        let real = base.join("real");
        super::super::test_support::write_common_module(
            &real,
            "Сервер",
            true,
            "&НаСервере\nФункция Ч() Экспорт КонецФункции",
        );
        std::os::unix::fs::symlink(real.join("CommonModules"), root.join("CommonModules")).unwrap();

        let mut resident = DiagnosticsState::build_resident_for_test(&root);
        // Created only after the initial walk, so the alias table cannot already hold it.
        let new_module = real.join("CommonModules/Новый/Ext/Module.bsl");
        std::fs::create_dir_all(new_module.parent().unwrap()).unwrap();
        std::fs::write(&new_module, "Процедура Н() КонецПроцедуры\n").unwrap();
        let key = canonical_key(&new_module);
        assert!(!resident.by_path.contains_key(&key), "the file must be genuinely new");
        assert!(
            !resident.db.disk_aliases().iter().any(|(path, _)| path == Path::new(&key)),
            "its alias cannot be known before the add"
        );
        let outcome = apply_resident_changes(
            &mut resident,
            &[],
            std::slice::from_ref(&key),
            &[],
            &[],
            &HashMap::new(),
            |_| None,
            &HashMap::new(),
            false,
        );
        assert!(matches!(outcome, ApplyResidentOutcome::Applied { .. }), "{outcome:?}");
        let id = resident.by_path[&key];
        let analysis = resident.analysis();
        let held = stdx::read_gate::assert_waits_for_pause(&root, move || {
            analysis.file_text(id).to_string()
        });
        assert!(held.contains("Процедура Н"), "{held}");
    }
}

#[cfg(test)]
mod trim_tests {
    use std::path::Path;

    use super::super::test_support::{
        join_load, module_path, staged_designer_fixture, wait_ready, write, write_common_module,
    };
    use super::super::{DiagnosticsState, ResidentOutcome, SweepOptions};
    use super::{Analysis, DiagnosticsResident, FileId};
    use crate::cancel::RequestCancel;

    /// More modules than the sweep window of syntax trees (`parse_query`'s sweep cap is
    /// 64), so a sweep that does not trim leaves a count the assertion can see.
    const MODULES: usize = 100;

    fn workspace_with_modules(root: &Path) {
        workspace_with_n_modules(root, MODULES);
    }

    fn workspace_with_n_modules(root: &Path, n: usize) {
        for i in 0..n {
            write_common_module(
                root,
                &format!("Модуль{i}"),
                true,
                "&НаСервере\nФункция Считать() Экспорт Возврат 1; КонецФункции",
            );
        }
    }

    fn module_ids(resident: &DiagnosticsResident, root: &Path, n: usize) -> Vec<vfs::FileId> {
        (0..n)
            .map(|i| {
                resident
                    .file_id_for(&module_path(root, &format!("Модуль{i}")))
                    .expect("every written module is a resident file")
            })
            .collect()
    }

    /// The candidates `resolve` answers for the method every module exports.
    fn resolve_candidates(resident: &DiagnosticsResident) -> serde_json::Value {
        let source = crate::graph_query::GraphNameSource::absent(ide::ProviderState::NotReady);
        let (mut body, _) = crate::tools::graph::resolve(
            resident.db(),
            ide::ProviderState::Answered,
            &source,
            None,
            "Считать",
            2 * MODULES,
        );
        body["candidates"].take()
    }

    fn ready_state(root: &Path) -> DiagnosticsState {
        let state = DiagnosticsState::for_workspace(root.to_path_buf());
        state.ensure_loading();
        wait_ready(&state);
        state
    }

    /// A resident that is ready because its loader was joined, not because a poll saw it
    /// ready: no wall-clock deadline decides when the stand is up.
    fn joined_state(root: &Path) -> DiagnosticsState {
        let state = DiagnosticsState::for_workspace(root.to_path_buf());
        join_load(&state);
        state
    }

    /// Live memos of the ingredient whose output type name contains `output`: salsa
    /// names an ingredient's row by its output type, not by the query.
    fn memos(resident: &mut DiagnosticsResident, output: &str) -> usize {
        resident
            .db_mut()
            .memory_report()
            .into_iter()
            .filter(|(name, ..)| name.contains(output))
            .map(|(_, count, ..)| count)
            .sum()
    }

    /// Heap bytes the resident's syntax trees hold. Eviction drops a memo's value and
    /// keeps its slot, so the live count never moves; the trees' heap does.
    fn syntax_tree_bytes(resident: &mut DiagnosticsResident) -> usize {
        heap_bytes(resident.db_mut(), "syntax::Parse<")
    }

    /// Heap bytes the memos of the ingredient named by `output` hold.
    fn heap_bytes(db: &mut ide::RootDatabaseImpl, output: &str) -> usize {
        db.memory_report()
            .into_iter()
            .filter(|(name, ..)| name.contains(output))
            .map(|(.., heap)| heap.unwrap_or(0))
            .sum()
    }

    fn ready<T>(outcome: ResidentOutcome<T>) -> T {
        match outcome {
            ResidentOutcome::Ready(value, _) => value,
            _ => panic!("the resident is ready"),
        }
    }

    fn sweep_all() -> SweepOptions {
        SweepOptions { min_severity: ide::SeverityBucket::Hint, codes: Vec::new(), max_files: 1000 }
    }

    /// A workspace sweep leaves at most the sweep window of syntax trees resident:
    /// every swept module was parsed, and without the final deep trim all of them
    /// would still be memoised (the count would equal the module count).
    #[test]
    fn a_sweep_trims_the_swept_syntax_trees_down_to_the_sweep_window() {
        let dir = stdx::test_temp::tempdir().unwrap();
        workspace_with_modules(dir.path());
        let state = ready_state(dir.path());

        // The positive control: served one by one, every module's tree stays within
        // the interactive window, so all of them are resident before the sweep.
        for i in 0..MODULES {
            let config = ready(state.read(|resident, _| resident.config().clone()));
            let _ = state.read(|resident, _| {
                let file_id = resident.file_id_for(&module_path(dir.path(), &format!("Модуль{i}")));
                let analysis = resident.analysis();
                file_id.map(|file_id| analysis.diagnostics(file_id, &config).len())
            });
        }
        let before = ready(state.read_mut(|resident, _| {
            (memos(resident, "syntax::Parse<"), syntax_tree_bytes(resident))
        }));
        assert_eq!(before.0, MODULES, "the control: every module was parsed");
        assert!(before.1 > 0, "the control: the trees hold heap");

        let (swept, after) = ready(state.read_mut(|resident, _| {
            let config = resident.config().clone();
            let sweep =
                resident.workspace_aggregates(&config, &sweep_all(), &RequestCancel::default());
            (sweep.files_swept, syntax_tree_bytes(resident))
        }));
        assert_eq!(swept, MODULES, "every module was swept");
        // The modules are identical, so the trees weigh the same: at most the sweep
        // window of 64 out of 100 trees is still held, within one tree of slack.
        assert!(
            after > 0 && after <= before.1 * 65 / 100,
            "a sweep keeps at most the sweep window of syntax trees: {after} of {} bytes",
            before.1
        );
    }

    /// The warm-up memoises both halves of the name indexes for every resident file,
    /// from a resident that held none of them, without materialising `ModuleInterface`
    /// or `SymbolTree` across the whole workspace.
    #[test]
    fn warm_name_indexes_memoises_both_halves_for_every_file() {
        let dir = stdx::test_temp::tempdir().unwrap();
        workspace_with_modules(dir.path());
        let state = ready_state(dir.path());

        let before = ready(state.read_mut(|resident, _| {
            (memos(resident, "ItemTree>"), memos(resident, "FileNameUsage>"))
        }));
        assert_eq!(before, (0, 0), "the control: a fresh resident holds neither index");

        let after = ready(state.read_mut(|resident, _| {
            resident.warm_name_indexes(&RequestCancel::default());
            (
                memos(resident, "ItemTree>"),
                memos(resident, "FileNameUsage>"),
                memos(resident, "SymbolTree>"),
                memos(resident, "ModuleInterface>"),
            )
        }));
        assert_eq!(
            after,
            (MODULES, MODULES, 0, 0),
            "every file's item tree and name set, without symbol trees or module interfaces"
        );
    }

    /// The `module_members` warm-up memoises the item tree of every resident file and
    /// nothing of the name sets, symbol trees, or module interfaces: the name sets are
    /// `references`' alone, and skipping `SymbolTree`/`ModuleInterface` avoids parsing
    /// doc comments and pinning per-method metadata across the whole workspace.
    #[test]
    fn warm_module_members_memoises_symbol_trees_and_no_name_sets() {
        let dir = stdx::test_temp::tempdir().unwrap();
        workspace_with_modules(dir.path());
        let state = joined_state(dir.path());

        let before = ready(state.read_mut(|resident, _| {
            (memos(resident, "ItemTree>"), memos(resident, "FileNameUsage>"))
        }));
        assert_eq!(before, (0, 0), "the control: a fresh resident holds neither index");

        let after = ready(state.read_mut(|resident, _| {
            resident.warm_module_members(&RequestCancel::default());
            (
                memos(resident, "ItemTree>"),
                memos(resident, "FileNameUsage>"),
                memos(resident, "SymbolTree>"),
                memos(resident, "ModuleInterface>"),
            )
        }));
        assert_eq!(
            after,
            (MODULES, 0, 0, 0),
            "every file's item tree, no name set, no symbol tree or module interface"
        );
    }

    /// The chunked warm-up never holds more than the interactive window of syntax
    /// trees, even over a workspace wider than the window and than one chunk. Measured
    /// inside the `read_mut` closure, before the read's own trim would hide a warm-up
    /// that did not trim between its chunks.
    #[test]
    fn warm_module_members_keeps_at_most_the_interactive_window_of_syntax_trees() {
        // Wider than `parse_query`'s interactive cap (512) and than one sweep chunk
        // (500 files), so the warm-up runs three chunks and an untrimmed one shows.
        const WIDE: usize = 1100;
        const PARSE_WINDOW: usize = 512;
        let dir = stdx::test_temp::tempdir().unwrap();
        workspace_with_n_modules(dir.path(), WIDE);

        // The control: one unchunked warm-up inside one read holds every tree.
        let state = joined_state(dir.path());
        let (all, bytes_all) = ready(state.read_mut(|resident, _| {
            let all = module_ids(resident, dir.path(), WIDE);
            resident.analysis().warm_module_members(&all);
            (memos(resident, "syntax::Parse<"), syntax_tree_bytes(resident))
        }));
        assert_eq!(all, WIDE, "the control: every module was parsed");
        assert!(bytes_all > 0, "the control: the trees hold heap");

        // A fresh resident, or the item trees would already be memoised and the
        // chunked warm-up would parse nothing.
        let state = joined_state(dir.path());
        let (item_trees, bytes_chunked) = ready(state.read_mut(|resident, _| {
            resident.warm_module_members(&RequestCancel::default());
            (memos(resident, "ItemTree>"), syntax_tree_bytes(resident))
        }));
        assert_eq!(item_trees, WIDE, "every file's item tree is memoised");
        // The modules are identical, so the trees weigh the same: at most the window
        // of them is still held, within one tree of slack.
        assert!(
            bytes_chunked <= bytes_all * (PARSE_WINDOW + 1) / WIDE,
            "the warm-up keeps at most the interactive window of syntax trees: \
             {bytes_chunked} of {bytes_all} bytes"
        );
    }

    /// `resolve` answers the same candidates, in the same order with the same fields,
    /// whether the item trees were warmed first or the fold parsed them itself.
    #[test]
    fn resolve_candidates_do_not_depend_on_the_warm_up() {
        let dir = stdx::test_temp::tempdir().unwrap();
        workspace_with_modules(dir.path());
        let state = joined_state(dir.path());

        let cold = ready(state.read(|resident, _| resolve_candidates(resident)));
        let methods = cold
            .as_array()
            .expect("candidates is an array")
            .iter()
            .filter(|candidate| candidate["category"] == "module_method")
            .count();
        assert_eq!(methods, MODULES, "the control: every module's method is a candidate");

        let warm = ready(state.read_mut(|resident, _| {
            resident.warm_module_members(&RequestCancel::default());
            resolve_candidates(resident)
        }));
        assert_eq!(serde_json::to_string(&warm).unwrap(), serde_json::to_string(&cold).unwrap());
    }

    /// A warm-up whose cancellation was requested before it started memoises nothing
    /// and leaves the resident usable: a follow-up with a fresh token registry warms
    /// every file — cancellation touches only per-worker clone tokens, never the
    /// master db.
    #[test]
    fn a_pre_cancelled_warm_module_members_warms_nothing_and_leaves_the_resident_usable() {
        let dir = stdx::test_temp::tempdir().unwrap();
        workspace_with_modules(dir.path());
        let state = joined_state(dir.path());

        let cancelled = RequestCancel::default();
        cancelled.cancel_all();
        let warmed = ready(state.read_mut(|resident, _| {
            resident.warm_module_members(&cancelled);
            memos(resident, "ItemTree>")
        }));
        assert_eq!(warmed, 0, "a pre-cancelled warm-up memoises no item tree");

        let warmed = ready(state.read_mut(|resident, _| {
            resident.warm_module_members(&RequestCancel::default());
            memos(resident, "ItemTree>")
        }));
        assert_eq!(warmed, MODULES, "a fresh warm-up over the same resident completes");
    }

    /// One exported procedure and `n` modules calling it, each a module of its own: a
    /// stand the `references` walk enters file by file. `workspace_with_n_modules` will
    /// not do — its bodies call nothing, so a walk over it finds nothing to resolve.
    fn workspace_with_n_callers(root: &Path, n: usize) {
        write_common_module(
            root,
            "Объявление",
            true,
            "&НаСервере\nПроцедура ПриИзмененииПоля() Экспорт\nКонецПроцедуры\n",
        );
        for i in 0..n {
            write_common_module(
                root,
                &format!("Вызов{i:04}"),
                true,
                "&НаСервере\nПроцедура Тело() Экспорт\n    \
                 Объявление.ПриИзмененииПоля();\nКонецПроцедуры\n",
            );
        }
    }

    const DECLARED: &str = "Объявление.ПриИзмененииПоля";

    /// Callers of the declared procedure: with the declaration, 1101 candidate files —
    /// wider than two sweep chunks (500 files each) and than the interactive windows of
    /// syntax trees (512) and lowered bodies (128), so one trim short shows.
    const CALLERS: usize = 1100;
    const CANDIDATES: usize = CALLERS + 1;
    const CHUNK: usize = 500;

    /// The walk's request, as `ide` reads it: every candidate, the declaration included,
    /// and a cap above the tool's default so the stand is not cut at 2000.
    fn callers_request() -> ide::ReferencesRequest {
        ide::ReferencesRequest {
            anchor: ide::ReferenceAnchor::Name(DECLARED.to_owned()),
            anchor_files: None,
            area: ide::ReferenceArea::default(),
            kinds: None,
            include_declaration: true,
            max_files: 10_000,
        }
    }

    fn callers_params() -> crate::tools::references::Params<'static> {
        crate::tools::references::Params {
            symbol: Some(DECLARED),
            anchor_root_id: None,
            root_id: None,
            path: None,
            line: None,
            column: None,
            line_content: None,
            area_root_id: None,
            area_path_prefix: None,
            kinds: &[],
            include_declaration: Some(true),
            limit: None,
            max_files: Some(10_000),
            include_preview: None,
        }
    }

    /// The serial walk, inside one read: the control every chunked walk is measured against.
    fn serial_walk(
        state: &DiagnosticsState,
        request: &ide::ReferencesRequest,
    ) -> ide::ReferencesResult {
        ready(state.read(|resident, _| {
            resident.analysis().attached(|analysis| {
                ide::find_references_by_name(analysis.database(), request, &[])
            })
        }))
    }

    /// The chunked walk's three steps on one resident, with `sample` taken right after
    /// each chunk's handle drops and before the inter-chunk trim.
    fn chunked_walk<T>(
        resident: &mut DiagnosticsResident,
        cancel: &RequestCancel,
        request: &ide::ReferencesRequest,
        mut sample: impl FnMut(&mut ide::RootDatabaseImpl) -> T,
    ) -> (ide::ReferencesResult, Vec<T>) {
        let ide::Anchored::Walk(walk) = resident.with_request_handle(cancel, |_, analysis| {
            ide::anchor_references(analysis.database(), request, &[])
        }) else {
            panic!("the declared name anchors a walk");
        };
        let scanned = walk.scanned().to_vec();
        let mut samples = Vec::new();
        let per_file = resident.walk_files_in_chunks_with_probe(
            cancel,
            &scanned,
            |analysis, file_id| {
                ide::walk_reference_file(analysis.database(), file_id, walk.symbol(), request)
            },
            |db| samples.push(sample(db)),
        );
        let result = resident.with_request_handle(cancel, |_, analysis| {
            ide::finish_references(
                analysis.database(),
                walk,
                per_file.into_iter().flatten().collect(),
            )
        });
        (result, samples)
    }

    /// Inside the chunked walk, never more than the interactive window plus one chunk of
    /// syntax trees is held, and the trim comes once per chunk, not oftener. Sampled
    /// at the end of every chunk before its trim: the walk trims after its last chunk
    /// too, and a reading taken after it could not tell a trim between chunks from one
    /// trim at the end — or from one chunk.
    #[test]
    #[cfg_attr(
        windows,
        ignore = "waits on file-change events without a bound of its own, and a run under load on Windows outlasted any limit"
    )]
    fn references_walk_keeps_at_most_the_interactive_window_of_syntax_trees() {
        const PARSE_WINDOW: usize = 512;
        // Walking references moves the process-global span counter the cancellation
        // gates measure with; taking their gate keeps this test out of their numbers.
        let _serialised = crate::walk_probe::WALK_GATE.blocking_lock();
        let dir = stdx::test_temp::tempdir().unwrap();
        workspace_with_n_callers(dir.path(), CALLERS);
        let request = callers_request();

        // The control: the serial walk inside one read holds every tree until the read
        // ends.
        let state = joined_state(dir.path());
        let (scanned, parse_all) = ready(state.read_mut(|resident, _| {
            let result = resident.analysis().attached(|analysis| {
                ide::find_references_by_name(analysis.database(), &request, &[])
            });
            (result.files_scanned, heap_bytes(resident.db_mut(), "syntax::Parse<"))
        }));
        assert_eq!(scanned, CANDIDATES, "the control: every caller and the declaration");
        assert!(parse_all > 0, "the control: the trees hold heap");

        // A fresh resident, or the serial walk's memos would make the chunked one parse
        // nothing. Its name indexes are warmed first, as the handler warms them before
        // the read: cold, the anchor alone would fold them over every file's syntax tree
        // and the first chunk would start with the whole workspace live.
        let state = joined_state(dir.path());
        let cancel = RequestCancel::default();
        let (result, samples) = ready(state.read_mut(|resident, _| {
            resident.warm_name_indexes(&cancel);
            chunked_walk(resident, &cancel, &request, |db| heap_bytes(db, "syntax::Parse<"))
        }));
        assert_eq!(result.files_scanned, CANDIDATES);
        assert_eq!(samples.len(), CANDIDATES.div_ceil(CHUNK), "one pre-trim sample per chunk");
        let parse_peak = samples.iter().copied().max().unwrap();
        // The modules are alike, so the memos weigh alike: the peak stands at the end
        // of a chunk, when the window kept by the previous trim and the whole chunk are
        // live — within one memo of slack.
        assert!(
            parse_peak <= parse_all * (PARSE_WINDOW + CHUNK + 1) / CANDIDATES,
            "the walk keeps at most the window plus one chunk of syntax trees: \
             {parse_peak} of {parse_all} bytes"
        );
        // And not less: a trim after fewer files than a sweep chunk, or one that goes
        // down to the sweep caps, drops the memos a repeated request answers from, and
        // the request pays for them again. The peak alone cannot tell them apart — it
        // stands at the end of the first chunk, before any trim — but the end of the
        // second chunk holds the window the first trim kept plus that whole chunk.
        let after_two_chunks = samples[1];
        assert!(
            after_two_chunks >= parse_all * (PARSE_WINDOW + CHUNK - CHUNK / 10) / CANDIDATES,
            "the walk trims once per sweep chunk, on the interactive caps: \
             {after_two_chunks} of {parse_all} bytes at the end of the second chunk"
        );
    }

    /// The chunked walk answers what the serial walk answers, field by field, on a stand
    /// of three chunks: a chunk lost, or hits lost between chunks, changes the length.
    #[test]
    #[cfg_attr(
        windows,
        ignore = "waits on file-change events without a bound of its own, and a run under load on Windows outlasted any limit"
    )]
    fn references_walk_answers_the_same_as_the_serial_walk() {
        // Walking references moves the process-global span counter the cancellation
        // gates measure with; taking their gate keeps this test out of their numbers.
        let _serialised = crate::walk_probe::WALK_GATE.blocking_lock();
        let dir = stdx::test_temp::tempdir().unwrap();
        workspace_with_n_callers(dir.path(), CALLERS);
        let request = callers_request();
        let state = joined_state(dir.path());

        let serial = serial_walk(&state, &request);
        assert_eq!(serial.outcome, ide::ReferencesOutcome::Resolved);
        assert_eq!(serial.hits.len(), CANDIDATES, "the control: every call and the declaration");
        assert!(serial.files_scanned > 2 * CHUNK, "the control: the walk spans three chunks");

        let cancel = RequestCancel::default();
        let (chunked, _) =
            ready(state.read_mut(|resident, _| chunked_walk(resident, &cancel, &request, |_| ())));
        assert_eq!(chunked.hits, serial.hits);
        assert_eq!(chunked.per_file, serial.per_file);
        assert_eq!(chunked.files_scanned, serial.files_scanned);
        assert_eq!(chunked.files_capped, serial.files_capped);
        assert_eq!(chunked.declarations, serial.declarations);
        assert_eq!(chunked.outcome, serial.outcome);
    }

    /// The chunked walk answers what the serial walk answers for a method reached through
    /// a typed receiver: each caller's hit rests on inferring `Объект`, half of them from
    /// the catalog manager and half from the return type of a function in another module,
    /// which the walk does not enter. The callers span three chunks, so a hit lost to a
    /// trim between chunks changes the length.
    #[test]
    #[cfg_attr(
        windows,
        ignore = "waits on file-change events without a bound of its own, and a run under load on Windows outlasted any limit"
    )]
    fn references_walk_through_typed_receivers_answers_the_same_as_the_serial_walk() {
        const TYPED_CALLERS: usize = CALLERS;
        let _serialised = crate::walk_probe::WALK_GATE.blocking_lock();
        let dir = staged_designer_fixture();
        write(
            dir.path(),
            "Catalogs/Справочник1/Ext/ObjectModule.bsl",
            "Процедура ПодготовитьОбъект() Экспорт\nКонецПроцедуры\n",
        );
        write_common_module(
            dir.path(),
            "Фабрика",
            true,
            "&НаСервере\nФункция Создать() Экспорт\n    \
             Возврат Справочники.Справочник1.СоздатьЭлемент();\nКонецФункции\n",
        );
        for i in 0..TYPED_CALLERS {
            let receiver = if i % 2 == 0 {
                "Справочники.Справочник1.СоздатьЭлемент()"
            } else {
                "Фабрика.Создать()"
            };
            write_common_module(
                dir.path(),
                &format!("Типизированный{i:04}"),
                true,
                &format!(
                    "&НаСервере\nПроцедура Тело() Экспорт\n    Объект = {receiver};\n    \
                     Объект.ПодготовитьОбъект();\nКонецПроцедуры\n"
                ),
            );
        }
        let request = ide::ReferencesRequest {
            anchor: ide::ReferenceAnchor::Name(
                "Справочник.Справочник1.ПодготовитьОбъект".to_owned(),
            ),
            ..callers_request()
        };
        let state = joined_state(dir.path());

        let serial = serial_walk(&state, &request);
        assert_eq!(serial.outcome, ide::ReferencesOutcome::Resolved);
        assert_eq!(
            serial.hits.len(),
            TYPED_CALLERS + 1,
            "the control: every typed call, both routes, and the declaration"
        );
        assert!(serial.files_scanned > 2 * CHUNK, "the control: the walk spans three chunks");

        let cancel = RequestCancel::default();
        let (chunked, _) =
            ready(state.read_mut(|resident, _| chunked_walk(resident, &cancel, &request, |_| ())));
        assert_eq!(chunked.hits, serial.hits);
        assert_eq!(chunked.per_file, serial.per_file);
        assert_eq!(chunked.files_scanned, serial.files_scanned);
        assert_eq!(chunked.files_capped, serial.files_capped);
        assert_eq!(chunked.declarations, serial.declarations);
        assert_eq!(chunked.outcome, serial.outcome);
    }

    /// A sweep's final trim holds per-method inference to its sweep cap, and the
    /// interactive cap is back for what comes next. The stand infers more methods than
    /// the sweep cap and than half the interactive one, and fewer than the interactive
    /// one, so the control — the same inference trimmed on the interactive caps — keeps
    /// every method, and a final trim that kept the interactive window, a cap left shrunk
    /// after it, or a smaller interactive cap all show.
    #[test]
    fn a_sweeps_final_trim_holds_inference_to_the_sweep_cap_and_restores_the_interactive_one() {
        const FILES: usize = 1100;
        const METHODS_PER_FILE: usize = 4;
        const METHODS: usize = FILES * METHODS_PER_FILE;
        const INFER_SWEEP: usize = 2048;
        const INFER_INTERACTIVE: usize = 8192;
        const _: () = assert!(INFER_SWEEP < METHODS && METHODS < INFER_INTERACTIVE);
        const _: () = assert!(METHODS > INFER_INTERACTIVE / 2);
        const INFERENCE: &str = "BodyInferenceResult";

        let dir = stdx::test_temp::tempdir().unwrap();
        let body: String = (0..METHODS_PER_FILE)
            .map(|i| {
                format!(
                    "Функция Метод{i}(Параметр) Экспорт\n    Значение = Параметр + 1;\n    \
                     Возврат Значение;\nКонецФункции\n"
                )
            })
            .collect();
        for i in 0..FILES {
            write_common_module(dir.path(), &format!("Модуль{i:04}"), true, &body);
        }
        let infer_all = |resident: &DiagnosticsResident| {
            let mut files: Vec<FileId> = resident.by_path.values().copied().collect();
            files.sort_by_key(|id| id.0);
            let analysis: Analysis = resident.analysis();
            files.iter().map(|&id| analysis.database().prime_module_inference(id, 0)).sum::<usize>()
        };

        let state = joined_state(dir.path());
        let (inferred, inference_all, inference_kept) = ready(state.read_mut(|resident, _| {
            let inferred = infer_all(resident);
            let inference_all = heap_bytes(resident.db_mut(), INFERENCE);
            resident.trim_between_chunks();
            (inferred, inference_all, heap_bytes(resident.db_mut(), INFERENCE))
        }));
        assert_eq!(inferred, METHODS, "the control: every method of the stand is inferred");
        assert!(inference_all > 0, "the control: the inference holds heap");
        assert_eq!(
            inference_kept, inference_all,
            "the control: the interactive cap keeps every method of the stand"
        );

        let state = joined_state(dir.path());
        let (inference_swept, inference_again) = ready(state.read_mut(|resident, _| {
            infer_all(resident);
            resident.trim_swept();
            let inference_swept = heap_bytes(resident.db_mut(), INFERENCE);

            infer_all(resident);
            resident.trim_between_chunks();
            (inference_swept, heap_bytes(resident.db_mut(), INFERENCE))
        }));
        // The methods are alike, so their inference weighs alike — within one of slack.
        assert!(
            inference_swept <= inference_all * (INFER_SWEEP + 1) / METHODS,
            "the sweep's final trim leaves at most the sweep cap of inference: \
             {inference_swept} of {inference_all} bytes"
        );
        assert_eq!(
            inference_again, inference_all,
            "after the sweep the interactive cap keeps every method again"
        );
    }

    /// A sweep's trim clears the parser's node cache on the thread that runs it and on
    /// every worker of its pool.
    ///
    /// The cache keeps a strong reference to every token and small node it has handed
    /// out and never evicts, so a thread that parsed a chunk's files pins their green
    /// storage until the cache is cleared; the workers parse the chunk, the calling
    /// thread parses the rest, and the trim is where the sweep lets go of both. The probe
    /// parses one text and keeps hold of the first token it got: while the cache stands a
    /// second parse of the text hands out that very token, and once the cache is cleared
    /// it builds a new one. The control is the same two parses with no trim between them.
    #[test]
    fn a_sweeps_trim_clears_the_node_caches_of_its_thread_and_of_its_pool() {
        const TEXT: &str = "Процедура Проба() КонецПроцедуры";
        let first_token = || {
            parser::parse_with_shared_cache(TEXT)
                .syntax_node()
                .first_token()
                .expect("the text has a token")
                .green()
                .to_owned()
        };
        fn same<T: std::ops::Deref>(a: &T, b: &T) -> bool {
            std::ptr::eq(&**a, &**b)
        }

        let dir = stdx::test_temp::tempdir().unwrap();
        write_common_module(
            dir.path(),
            "Модуль",
            true,
            "Процедура Выполнить() Экспорт\nКонецПроцедуры",
        );
        let state = joined_state(dir.path());
        ready(state.read_mut(|resident, _| {
            let pool = resident.sweep_pool.get_or_init(super::build_sweep_pool);
            let thread_held = first_token();
            let pool_held = pool.broadcast(|_| first_token());
            let thread_again = first_token();
            let pool_again = pool.broadcast(|_| first_token());
            assert!(same(&thread_held, &thread_again), "the control: the thread's cache stands");
            assert!(
                pool_held.iter().zip(&pool_again).all(|(held, again)| same(held, again)),
                "the control: the cache of every worker stands",
            );

            resident.trim_swept();

            let pool = resident.sweep_pool.get().expect("the pool was raised above");
            assert!(
                !same(&thread_held, &first_token()),
                "the trim left the node cache of the thread that ran it",
            );
            let pool_after = pool.broadcast(|_| first_token());
            assert_eq!(pool_after.len(), pool_held.len());
            let kept =
                pool_held.iter().zip(&pool_after).filter(|(held, after)| same(*held, *after));
            assert_eq!(kept.count(), 0, "the trim left the node cache of a worker of the pool",);
        }));
    }

    /// A `references` call whose cancellation was requested before it started unwinds
    /// with the request's own cancellation, memoises no syntax tree, and leaves the
    /// resident usable: the same resident answers the next call in full.
    #[test]
    #[cfg_attr(
        windows,
        ignore = "waits on file-change events without a bound of its own, and a run under load on Windows outlasted any limit"
    )]
    fn a_pre_cancelled_references_walk_unwinds_and_leaves_the_resident_usable() {
        use std::panic::AssertUnwindSafe;
        // Walking references moves the process-global span counter the cancellation
        // gates measure with; taking their gate keeps this test out of their numbers.
        let _serialised = crate::walk_probe::WALK_GATE.blocking_lock();
        let dir = stdx::test_temp::tempdir().unwrap();
        workspace_with_n_callers(dir.path(), CALLERS);
        let state = joined_state(dir.path());
        let params = callers_params();

        let before = ready(state.read_mut(|resident, _| memos(resident, "syntax::Parse<")));
        let cancelled = RequestCancel::default();
        cancelled.cancel_all();
        let unwound = salsa::Cancelled::catch(AssertUnwindSafe(|| {
            state.read_mut(|resident, _| {
                crate::tools::references::answer(resident, &cancelled, &params, 6000, &[])
                    .map(|_| ())
            })
        }));
        assert!(
            matches!(unwound, Err(salsa::Cancelled::Local)),
            "a pre-cancelled call unwinds with the request's own cancellation"
        );
        let after = ready(state.read_mut(|resident, _| memos(resident, "syntax::Parse<")));
        assert_eq!(after, before, "a pre-cancelled walk memoises no syntax tree");

        let answer = ready(state.read_mut(|resident, _| {
            crate::tools::references::answer(
                resident,
                &RequestCancel::default(),
                &params,
                6000,
                &[],
            )
        }))
        .expect("the same resident answers a fresh request");
        let body = crate::tools::references::finish(answer, 0, 0, false)
            .structured_content
            .expect("the answer is structured content");
        assert_eq!(body["outcome"], "resolved");
        assert_eq!(body["total"], CANDIDATES);
    }

    /// A cancellation raised while a file's job runs stops the walk at the next file
    /// boundary even though the job asks salsa nothing, so it never meets a query
    /// checkpoint of its own: the walk's checkpoint is all that keeps the rest of the
    /// chunk from running past the cancel. The control walks the same files uncancelled
    /// and enters every one, so a count of one is the cancel's doing. The jobs open no
    /// reference-walk span, which is why this test needs no gate on the span counter.
    #[test]
    fn a_cancel_raised_inside_a_job_stops_the_walk_at_the_next_file() {
        use std::panic::AssertUnwindSafe;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = stdx::test_temp::tempdir().unwrap();
        workspace_with_n_callers(dir.path(), 2);
        let state = joined_state(dir.path());

        let walk = |cancels: bool| {
            let cancel = RequestCancel::default();
            let entered = AtomicUsize::new(0);
            let total = AtomicUsize::new(0);
            let unwound = salsa::Cancelled::catch(AssertUnwindSafe(|| {
                state.read_mut(|resident, _| {
                    let mut files: Vec<_> = resident.by_path.values().copied().collect();
                    files.sort_by_key(|id| id.0);
                    total.store(files.len(), Ordering::SeqCst);
                    resident.walk_files_in_chunks(&cancel, &files, |_, _| {
                        entered.fetch_add(1, Ordering::SeqCst);
                        if cancels {
                            cancel.cancel_all();
                        }
                    })
                })
            }));
            (unwound.map(|_| ()), entered.into_inner(), total.into_inner())
        };

        let (uncancelled, entered, total) = walk(false);
        assert!(uncancelled.is_ok(), "the control walk completes");
        assert!(total >= 3, "the control: more than one file, so a boundary lies ahead");
        assert_eq!(entered, total, "the control: an uncancelled walk enters every file");

        let (cancelled, entered, _) = walk(true);
        assert!(
            matches!(cancelled, Err(salsa::Cancelled::Local)),
            "a cancel raised inside a job unwinds the walk with the request's cancellation"
        );
        assert_eq!(entered, 1, "the walk entered no file after the one that cancelled it");

        let (repeated, entered, total) = walk(false);
        assert!(repeated.is_ok(), "the same resident walks again after the cancel");
        assert_eq!(entered, total, "the repeated walk enters every file");
    }

    /// A request cancelled before it takes its handle runs nothing on it: the closure
    /// is not called and the call unwinds with the request's own cancellation. The
    /// control is the same call on a live request, which does run the closure — a closure
    /// skipped for another reason would not pass for the cancel's doing.
    #[test]
    fn a_request_cancelled_before_its_handle_is_taken_runs_nothing_on_it() {
        use std::cell::Cell;
        use std::panic::AssertUnwindSafe;
        let dir = stdx::test_temp::tempdir().unwrap();
        workspace_with_n_callers(dir.path(), 1);
        let state = joined_state(dir.path());

        let ran = Cell::new(false);
        let take_handle = |cancel: &RequestCancel| {
            ran.set(false);
            let outcome = salsa::Cancelled::catch(AssertUnwindSafe(|| {
                state.read(|resident, _| resident.with_request_handle(cancel, |_, _| ran.set(true)))
            }));
            (outcome.map(|_| ()), ran.get())
        };

        let (live, ran_live) = take_handle(&RequestCancel::default());
        assert!(live.is_ok(), "the control call completes");
        assert!(ran_live, "the control: a live request runs its closure on the handle");

        let cancelled = RequestCancel::default();
        cancelled.cancel_all();
        let (dead, ran_dead) = take_handle(&cancelled);
        assert!(
            matches!(dead, Err(salsa::Cancelled::Local)),
            "a request cancelled beforehand unwinds with its own cancellation"
        );
        assert!(!ran_dead, "nothing ran on a handle of a request that was already cancelled");
    }

    /// Every served read trims: the syntax trees of files read earlier fall out once
    /// more than the interactive window of them has been read.
    #[test]
    fn every_read_trims_the_caches() {
        let dir = stdx::test_temp::tempdir().unwrap();
        workspace_with_modules(dir.path());
        let state = ready_state(dir.path());

        // The probe is a read of its own: it sees the trims of the reads BEFORE it,
        // and its own trim runs only after it returned.
        let trims = ready(state.read(|resident, _| resident.read_trims));
        assert_eq!(trims, 0, "a fresh resident has trimmed nothing before its first read");
        for _ in 0..3 {
            let _ = state.read(|_, _| ());
        }
        let trims = ready(state.read(|resident, _| resident.read_trims));
        assert_eq!(trims, 4, "one trim per read, after the read: the first probe and three more");
    }

    /// A sweep with nothing to sweep still returns: the author pass makes its db
    /// clone only where the pool consumes it, so the deep trim at the end finds no
    /// live handle. Run on its own thread so a regression fails the test instead of
    /// hanging the suite.
    #[test]
    fn an_empty_sweep_returns_through_its_final_trim() {
        let dir = stdx::test_temp::tempdir().unwrap();
        workspace_with_modules(dir.path());
        let state = std::sync::Arc::new(ready_state(dir.path()));

        let (done, finished) = std::sync::mpsc::channel();
        let sweeping = std::sync::Arc::clone(&state);
        std::thread::spawn(move || {
            let empty = SweepOptions {
                min_severity: ide::SeverityBucket::Hint,
                codes: Vec::new(),
                max_files: 0,
            };
            let out = sweeping.read_mut(|resident, _| {
                let config = resident.config().clone();
                resident
                    .workspace_aggregates(&config, &empty, &RequestCancel::default())
                    .files_swept
            });
            let _ = done.send(matches!(out, ResidentOutcome::Ready(0, _)));
        });
        match finished
            .recv_timeout(test_utils::wait::hang_guard(std::time::Duration::from_secs(120)))
        {
            Ok(returned) => assert!(returned, "the empty sweep reports zero files swept"),
            Err(_) => {
                panic!("the empty sweep did not return: its final trim waits on a live db handle")
            }
        }
    }

    #[test]
    fn parallel_walk_matches_serial_walk_and_honors_cancel() {
        use std::panic::AssertUnwindSafe;

        let dir = stdx::test_temp::tempdir().unwrap();
        workspace_with_n_callers(dir.path(), 20);
        let state = joined_state(dir.path());
        let request = callers_request();

        let serial = serial_walk(&state, &request);
        let parallel = ready(state.read_mut(|resident, _| {
            let cancel = RequestCancel::default();
            resident.warm_name_indexes(&cancel);
            let ide::Anchored::Walk(walk) = resident.with_request_handle(&cancel, |_, analysis| {
                ide::anchor_references(analysis.database(), &request, &[])
            }) else {
                panic!("the declared name anchors a walk");
            };
            let per_file =
                resident.walk_files_in_chunks_parallel(&cancel, walk.scanned(), |analysis, id| {
                    ide::walk_reference_file(analysis.database(), id, walk.symbol(), &request)
                });
            resident.with_request_handle(&cancel, |_, analysis| {
                ide::finish_references(
                    analysis.database(),
                    walk,
                    per_file.into_iter().flatten().collect(),
                )
            })
        }));
        assert_eq!(parallel.outcome, serial.outcome);
        assert_eq!(parallel.hits, serial.hits);
        assert_eq!(parallel.per_file, serial.per_file);

        let cancelled = RequestCancel::default();
        cancelled.cancel_all();
        let unwound = salsa::Cancelled::catch(AssertUnwindSafe(|| {
            state.read_mut(|resident, _| {
                let mut files: Vec<_> = resident.by_path.values().copied().collect();
                files.sort_by_key(|id| id.0);
                resident.walk_files_in_chunks_parallel(&cancelled, &files, |_, _| 1usize)
            })
        }));
        assert!(matches!(unwound, Err(salsa::Cancelled::Local)));
    }
}

#[cfg(test)]
mod finality_tests {
    use super::super::test_support::{
        finality_add_phantom, finality_ready_state, finality_unscope, finality_workspace,
        FinalityForm,
    };
    use super::super::{ResidentOutcome, SweepOptions, WorkspaceSweep};

    fn sweep(root: &std::path::Path) -> WorkspaceSweep {
        let state = finality_ready_state(root);
        let outcome = state.read_mut(|resident, _| {
            resident.workspace_aggregates(
                &resident.config().clone(),
                &SweepOptions {
                    min_severity: ide::SeverityBucket::Hint,
                    codes: Vec::new(),
                    max_files: 100,
                },
                &crate::cancel::RequestCancel::default(),
            )
        });
        state.shutdown();
        match outcome {
            ResidentOutcome::Ready(sweep, _) => sweep,
            _ => panic!("expected a ready sweep"),
        }
    }

    fn self_assigns(sweep: &WorkspaceSweep) -> usize {
        sweep.aggregates.iter().find(|a| a.code == "SelfAssign").map_or(0, |a| a.count)
    }

    /// The counterexample on the workspace sweep and its statistics: with a and b recorded
    /// and the diff scope on b and c, the aggregate counts c alone; an `Unsuppressed`
    /// partition and a project without a baseline count b and c.
    #[test]
    fn finality_scoped_baseline() {
        let count =
            |form, recorded| self_assigns(&sweep(finality_workspace(form, recorded).path()));
        assert_eq!(count(FinalityForm::Off, 0), 2, "control: b and c are in the scope");
        assert_eq!(count(FinalityForm::V1, 0), 2, "control: nothing recorded");
        assert_eq!(count(FinalityForm::V1, 2), 1, "v1");
        assert_eq!(count(FinalityForm::Set, 2), 1, "partition set");
        assert_eq!(count(FinalityForm::Unsuppressed, 2), 2, "Unsuppressed");
    }

    /// The sweep's summary counts the whole classified set of the swept files — a and b
    /// known, c new — under a scope that shows c alone, and resolves nothing; unscoped,
    /// the same workspace is fully covered and resolves the recorded occurrence the text
    /// no longer produces.
    #[test]
    fn finality_scoped_coverage() {
        let dir = finality_workspace(FinalityForm::V1, 2);
        finality_add_phantom(dir.path());
        let scoped = sweep(dir.path());
        assert_eq!(self_assigns(&scoped), 1);
        assert_eq!(scoped.baseline.known, Some(2), "{:?}", scoped.baseline);
        assert!(!scoped.baseline.complete);
        assert_eq!(scoped.baseline.resolved, Some(0));

        finality_unscope(dir.path());
        let whole = sweep(dir.path());
        assert!(whole.baseline.complete, "control: {:?}", whole.baseline);
        assert_eq!(whole.baseline.resolved, Some(1), "control: {:?}", whole.baseline);
        assert_eq!(scoped.baseline.new, whole.baseline.new, "the summary counts the whole set");
    }
}
