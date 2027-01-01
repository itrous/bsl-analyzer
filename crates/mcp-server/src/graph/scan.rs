use std::collections::HashMap;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use project_model::SourceSet;

use crate::graph_query::GraphDb;

/// One graph-relevant file's identity: canonical `/`-normalised path, source
/// metadata captured during enumeration, and the complete content hash read by
/// that same scan. Graph freshness uses `content_hash`; metadata remains available
/// to diagnostics and unread reporting.
#[derive(Clone)]
pub(crate) struct FileStat {
    pub(crate) path: String,
    /// The physical canonical path used to read the bytes. Kept separately from the
    /// rendered string so a non-UTF8 path is still attributed through the walk's exact
    /// spellings when a root is resolved.
    pub(crate) canonical: PathBuf,
    /// The spelling through which the walk reached the file. A symlink may lead outside
    /// every canonical root; `WorkspaceRoots::root_of` then uses this spelling to retain
    /// the file under the declared root that actually walked to it.
    pub(crate) walked: PathBuf,
    pub(super) mtime: u128,
    pub(crate) len: u64,
    /// The hash read during the owning scan. Keeping it with the stat means
    /// the verdict and the persisted fingerprint describe the same bytes.
    pub(crate) content_hash: Option<[u8; 32]>,
    /// The stat identity `content_hash` was taken under, persisted so a later process can
    /// reuse the hash without reading the file.
    pub(crate) stat: super::content_hash::StatIdentity,
    /// When the bytes behind `content_hash` were read; `None` when they were not.
    pub(crate) observed_at_ns: Option<u128>,
    /// UTF-8 revision computed from the same bytes for `.bsl` files.
    pub(crate) text_revision: Option<super::content_hash::TextRevision>,
    /// Whether this scan observed an ordinary-form `Form.json` older than its `Form.bin`.
    /// Captured with the snapshot so one row never changes its fingerprint mid-pass.
    pub(crate) sidecar_stale: bool,
}

impl FileStat {
    /// A row built without touching disk, for tests about what a consumer DOES with
    /// stats rather than how they are produced.
    #[cfg(test)]
    pub(crate) fn for_test(path: &str, mtime: u128, len: u64) -> FileStat {
        FileStat {
            path: path.to_string(),
            canonical: PathBuf::from(path),
            walked: PathBuf::from(path),
            mtime,
            len,
            content_hash: None,
            stat: super::content_hash::StatIdentity { len, mtime_ns: mtime, change: None },
            observed_at_ns: None,
            text_revision: None,
            sidecar_stale: false,
        }
    }

    /// The per-file fingerprint stored in (and compared against) the `files` table.
    /// Must stay deterministic across runs so a reload's recomputed value matches the
    /// stored one for an unchanged file. Real files use their complete byte hash;
    /// the metadata fallback exists only for synthetic diagnostic fixtures and for
    /// reporting an unreadable file as changed rather than silently unchanged.
    pub(crate) fn fingerprint(&self) -> u64 {
        let hash = self.persisted_content_hash();
        if self.sidecar_stale {
            let mut stale = blake3::Hasher::new();
            stale.update(b"ordinary-form-sidecar-stale-v1\0");
            stale.update(&hash);
            return u64::from_le_bytes(
                stale.finalize().as_bytes()[..8].try_into().expect("blake3 digest >= 8 bytes"),
            );
        }
        digest_fingerprint(&hash)
    }

    /// The complete BLAKE3 digest used by the portable graph fingerprint. It is
    /// the result of the owning scan; do not re-read an unreadable or synthetic
    /// row here, because that would make the verdict and fingerprint describe
    /// different observations of the tree.
    pub(crate) fn content_hash(&self) -> Option<[u8; 32]> {
        self.content_hash
    }

    /// The complete digest persisted for this row, including a distinct marker for a
    /// file whose bytes could not be read. The marker is derived here so every writer
    /// uses the same observation without reaching into the stat fields.
    pub(crate) fn persisted_content_hash(&self) -> [u8; 32] {
        self.content_hash.unwrap_or_else(|| {
            let mut hasher = blake3::Hasher::new();
            hasher.update(b"bsl-analyzer-unreadable-file\0");
            hasher.update(&self.mtime.to_le_bytes());
            hasher.update(&self.len.to_le_bytes());
            *hasher.finalize().as_bytes()
        })
    }

    /// The observation behind `content_hash`, for a row whose bytes this scan actually read.
    pub(crate) fn persisted_observation(&self) -> Option<super::content_hash::Observation> {
        Some(super::content_hash::Observation {
            stat: self.stat,
            hash: self.content_hash?,
            observed_at_ns: self.observed_at_ns?,
            text_revision: self.text_revision,
        })
    }

    /// The durable key for this scan row. Both spellings are required: the canonical
    /// spelling decides ownership when the target lies under a registered root, while
    /// the walked spelling is the only usable identity for a target outside all roots.
    pub(crate) fn key(&self, roots: &bsl_search::WorkspaceRoots) -> Option<bsl_search::FileKey> {
        roots.root_of(&self.walked, &self.canonical)
    }
}

/// The fingerprint [`FileStat::fingerprint`] gives a readable file holding `bytes`.
pub(crate) fn ordinary_sidecar_is_stale(path: &Path, sidecar_mtime_ns: u128) -> bool {
    bsl_metadata::xml_parser::ordinary_sidecar_is_stale_at(path, sidecar_mtime_ns)
}

#[cfg(test)]
pub(crate) fn fingerprint_of_bytes(bytes: &[u8]) -> u64 {
    digest_fingerprint(blake3::hash(bytes).as_bytes())
}

/// The drift fingerprint of `bytes`, just read from `canonical`.
pub(crate) fn fingerprint_of_read(canonical: &Path, bytes: &[u8]) -> u64 {
    digest_fingerprint(&hash_of_read(canonical, bytes))
}

pub(crate) fn hash_of_read(canonical: &Path, bytes: &[u8]) -> [u8; 32] {
    let hash = *blake3::hash(bytes).as_bytes();
    super::content_hash::forget_if_outdated(canonical, &hash);
    hash
}

fn digest_fingerprint(hash: &[u8; 32]) -> u64 {
    u64::from_le_bytes(hash[..8].try_into().expect("blake3 yields >= 8 bytes"))
}

/// The drift fingerprint of a single file on disk, matching the per-file value
/// the stats scan produces, or `None` if it is absent or not a regular file.
/// Lets the event-driven drift path re-stat only the changed paths instead of
/// walking the whole workspace — events are hints, this stat is the truth.
pub(crate) fn file_fingerprint(path: &Path) -> Option<u64> {
    file_fingerprint_aliased(path, path)
}

pub(crate) fn file_fingerprint_aliased(canonical: &Path, walked: &Path) -> Option<u64> {
    let meta = std::fs::metadata(canonical).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let sidecar_stale = project_model::file_role::is_form_sidecar_path(walked)
        && ordinary_sidecar_is_stale(walked, mtime);
    Some(
        FileStat {
            path: String::new(),
            canonical: PathBuf::new(),
            walked: PathBuf::new(),
            mtime,
            len: meta.len(),
            content_hash: stdx::read_gate::read_aliased(canonical, walked)
                .ok()
                .map(|bytes| hash_of_read(canonical, &bytes)),
            stat: super::content_hash::StatIdentity::of(&meta),
            observed_at_ns: None,
            text_revision: None,
            sidecar_stale,
        }
        .fingerprint(),
    )
}

/// Enumerate every graph-relevant file (`.bsl` sources + `.xml` metadata descriptors)
/// under the scan roots, once. Covers both extensions because graph resolution
/// depends on configuration visibility registered from the metadata, not only on
/// module text. Captures the complete content hash in the same observation as the
/// walk and mirrors the loader's scan roots and symlink/canonicalization policy so
/// it compares the same file universe (otherwise it would report phantom drift).
/// Retained as the test-side wrapper (production callers derive the roots from an
/// explicit `ProjectSnapshot` so stats and topology come from one project state).
#[cfg(test)]
pub(crate) fn scan_file_stats(workspace_root: &Path) -> Vec<FileStat> {
    scan_stats_over_roots(&super::input::scan_roots(workspace_root)).0
}

/// The scan over an explicit set of roots (each a directory, or occasionally a
/// single file for a misconfigured extension path), projected into stats shape —
/// together with the verdict of the walk that produced them.
///
/// The verdict is returned, not dropped, because the rows alone cannot be told
/// apart from a shorter tree: a caller reconciling a store against them would
/// read a subtree it could not enter as a batch of deletions.
///
/// One call is one traversal (parallel across top-level directories inside
/// [`SourceSet::scan`]). An operation with several passes over the same universe
/// must take ONE `SourceSet` and project it instead of calling this per pass.
/// Test-side wrapper: production always states its exclusions, so the form that
/// narrows by nothing is not reachable there by construction.
#[cfg(test)]
pub(crate) fn scan_stats_over_roots(
    roots: &[PathBuf],
) -> (Vec<FileStat>, super::universe::ScanVerdict) {
    scan_stats_over_roots_excluding(roots, &[])
}

/// [`scan_stats_over_roots`] without descending into `excluded`.
#[cfg(test)]
pub(crate) fn scan_stats_over_roots_excluding(
    roots: &[PathBuf],
    excluded: &[PathBuf],
) -> (Vec<FileStat>, super::universe::ScanVerdict) {
    let (stats, verdict, _) =
        scan_stats_in_scope(roots, excluded, &project_model::ExcludedPaths::default());
    (stats, verdict)
}

/// [`scan_stats_over_roots`] over one project snapshot's scope: its roots, less its
/// cache holes and the directories its user excluded.
#[allow(dead_code, reason = "test helper kept beside the production stats scan")]
pub(crate) fn scan_stats_over_project(
    project: &super::input::ProjectSnapshot,
) -> (Vec<FileStat>, super::universe::ScanVerdict) {
    let (stats, verdict, _) = scan_stats_with_targets_over_project(project);
    (stats, verdict)
}

pub(crate) fn scan_stats_with_targets_over_project(
    project: &super::input::ProjectSnapshot,
) -> (Vec<FileStat>, super::universe::ScanVerdict, HashMap<String, String>) {
    scan_stats_in_scope(&project.scan_roots, &project.excluded, &project.user_excluded)
}

fn scan_stats_in_scope(
    roots: &[PathBuf],
    excluded: &[PathBuf],
    user_excluded: &project_model::ExcludedPaths,
) -> (Vec<FileStat>, super::universe::ScanVerdict, HashMap<String, String>) {
    let set = SourceSet::scan_in_scope(roots, excluded, user_excluded);
    let scan = super::universe::file_stats_with_content_errors(&set, roots);
    let metadata_targets = super::universe::metadata_targets(&set);
    (
        scan.stats,
        super::universe::ScanVerdict::of(&set).with_content_unreadable(scan.content_unreadable),
        metadata_targets,
    )
}

/// A cheap fingerprint of the workspace identity: the order-independent fold of
/// every graph-relevant file's `(root_id, path, content_hash)` plus the extension-topology
/// hash. Test-side wrapper — production callers scan a universe explicitly and
/// fold it with [`fingerprint_of_project`], so the verdict of the same scan stays in hand.
#[cfg(test)]
pub(super) fn workspace_fingerprint(workspace_root: &Path) -> crate::graph_db::GraphFp {
    let cache = crate::cache::WorkspaceCacheLayout::for_workspace(workspace_root);
    cache.ensure().expect("test cache directory is creatable");
    let excluded: Vec<PathBuf> = cache.exclusions(workspace_root);
    workspace_fingerprint_over(&super::input::ProjectSnapshot::load_excluding(
        workspace_root,
        &excluded,
    ))
}

/// The fingerprint over an already-loaded project snapshot. Test-side companion
/// of [`workspace_fingerprint`] — production brackets scan a universe explicitly
/// and fold it with [`fingerprint_of_project`], keeping the same scan's verdict in hand.
#[cfg(test)]
pub(crate) fn workspace_fingerprint_over(
    project: &super::input::ProjectSnapshot,
) -> crate::graph_db::GraphFp {
    let (stats, _) = scan_stats_over_roots_excluding(&project.scan_roots, &project.excluded);
    fingerprint_of_project(
        &stats,
        project,
        bsl_platform::PlatformDataInner::instance().snapshot_fingerprint(),
    )
    .expect("test project scan has owned readable files")
}

/// Fingerprint the graph input in its durable address space. Physical paths are
/// deliberately not part of this value: a graph published for one checkout can
/// be checked against the same tree after it has moved. Every field is length
/// prefixed so root and path boundaries cannot collide. `None` means that a
/// source is outside the supplied root table; an unreadable source receives a
/// distinct marker and the scan verdict keeps the result incomplete.
pub(crate) fn portable_fingerprint_of(
    stats: &[FileStat],
    roots: Option<&bsl_search::WorkspaceRoots>,
    topology: u64,
    platform_help: u64,
) -> Option<crate::graph_db::GraphFp> {
    let roots = roots?;
    let mut entries: Vec<(String, String, [u8; 32])> = stats
        .iter()
        .map(|stat| {
            let key = stat.key(roots)?;
            let hash = stat.persisted_content_hash();
            Some((key.root_id, key.path, hash))
        })
        .collect::<Option<Vec<_>>>()?;
    entries.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"bsl-analyzer-portable-files-v1\0");
    for (root_id, path, hash) in entries {
        update_len_prefixed(&mut hasher, root_id.as_bytes());
        update_len_prefixed(&mut hasher, path.as_bytes());
        hasher.update(&hash);
    }
    let digest = hasher.finalize();
    Some(crate::graph_db::GraphFp {
        files: u64::from_le_bytes(
            digest.as_bytes()[..8].try_into().expect("blake3 yields >= 8 bytes"),
        ),
        topology,
        platform_help,
    })
}

pub(crate) fn fingerprint_of_project(
    stats: &[FileStat],
    project: &super::input::ProjectSnapshot,
    platform_help: u64,
) -> Option<crate::graph_db::GraphFp> {
    fingerprint_with_dependencies(stats, project, platform_help).map(|(fingerprint, _)| fingerprint)
}

pub(super) fn fingerprint_with_dependencies(
    stats: &[FileStat],
    project: &super::input::ProjectSnapshot,
    platform_help: u64,
) -> Option<(crate::graph_db::GraphFp, Option<[u8; 32]>)> {
    let fingerprint = portable_fingerprint_of(
        stats,
        project.search_roots.as_ref(),
        project.portable_topology,
        platform_help,
    )?;
    let dependencies = if project.semantic_dependency_roots().is_empty() {
        None
    } else {
        Some(semantic_dependency_fingerprint(project)?)
    };
    Some((with_dependency_fingerprint(fingerprint, dependencies), dependencies))
}

pub(super) fn with_dependency_fingerprint(
    mut fingerprint: crate::graph_db::GraphFp,
    dependencies: Option<[u8; 32]>,
) -> crate::graph_db::GraphFp {
    if let Some(dependencies) = dependencies {
        let mut hash = blake3::Hasher::new();
        hash.update(b"graph-subjects-and-semantic-dependencies-v1\0");
        hash.update(&fingerprint.files.to_le_bytes());
        hash.update(&dependencies);
        fingerprint.files = u64::from_le_bytes(
            hash.finalize().as_bytes()[..8].try_into().expect("digest has at least eight bytes"),
        );
    }
    fingerprint
}

/// Byte freshness of owner dependencies. These inputs never acquire graph file keys.
pub(crate) fn semantic_dependency_fingerprint(
    project: &super::input::ProjectSnapshot,
) -> Option<[u8; 32]> {
    let roots = project.semantic_dependency_roots();
    let mut hash = blake3::Hasher::new();
    hash.update(b"semantic-owner-inputs-v1\0");
    if roots.is_empty() {
        return Some(*hash.finalize().as_bytes());
    }
    let set = SourceSet::scan_in_scope(&roots, &project.excluded, &project.user_excluded);
    if !set.clean() {
        return None;
    }
    let content = super::universe::file_stats_with_content_errors(&set, &roots);
    if content.content_unreadable != 0 {
        return None;
    }
    let mut entries = content
        .stats
        .into_iter()
        .map(|stat| {
            let (index, root) = roots
                .iter()
                .enumerate()
                .filter(|(_, root)| stat.walked.starts_with(root))
                .max_by_key(|(_, root)| root.components().count())?;
            let relative =
                stat.walked.strip_prefix(root).ok()?.to_string_lossy().replace('\\', "/");
            Some((index, relative, stat.content_hash()?))
        })
        .collect::<Option<Vec<_>>>()?;
    entries.sort_by(|left, right| (&left.0, &left.1).cmp(&(&right.0, &right.1)));
    for (index, path, content) in entries {
        hash.update(&(index as u64).to_le_bytes());
        update_len_prefixed(&mut hash, path.as_bytes());
        hash.update(&content);
    }
    Some(*hash.finalize().as_bytes())
}

fn update_len_prefixed(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

/// Stable 64-bit hash of a snapshot's extension-topology fingerprint. BLAKE3 of
/// the full hex digest (not `DefaultHasher`), so the value persisted in a graph's
/// meta survives a toolchain upgrade. `None` — legacy path-only registration or
/// the invalid-project fallback — hashes as the empty input, distinct from every
/// real digest.
pub(crate) fn topology_u64(configs: &ide::WorkspaceConfigsSnapshot) -> u64 {
    topology_hex_u64(configs.fingerprint.as_deref().unwrap_or(""))
}

/// Check the topology of a graph against the project snapshot used by a transition witness.
/// Keeping the project load outside this predicate lets callers that already loaded it compare
/// against one topology/root snapshot, so a configuration edit cannot land between two
/// independent loads and pair a graph with another generation's roots. The stale-transition
/// path deliberately allows file drift; providers that need a current graph use
/// [`graph_matches_live_project_strict`] instead.
pub(crate) fn graph_matches_live_project(
    graph: &GraphDb,
    project: &super::ProjectSnapshot,
) -> bool {
    let Ok((_, fingerprint, _)) = graph.freshness_token() else {
        return false;
    };
    project.validated
        && project.search_roots.is_some()
        && fingerprint.topology == project.portable_topology
}

/// A stale graph may tolerate source-file drift, but not a different platform-help
/// snapshot: its semantic answers were built from a different set of platform facts.
pub(crate) fn graph_matches_platform_help(graph: &GraphDb, platform_help: u64) -> bool {
    graph
        .freshness_token()
        .is_ok_and(|(_, fingerprint, _)| fingerprint.platform_help == platform_help)
}

/// Strict variant used before handing a cached graph to a long-lived search context provider.
/// The stale-transition path intentionally uses [`graph_matches_live_project`] to keep a
/// topology witness while a rebuild is being scheduled; a provider must prove the complete
/// current byte fingerprint and reject a force-stale publication instead.
pub(crate) fn graph_matches_live_project_strict(
    graph: &GraphDb,
    project: &super::ProjectSnapshot,
    platform_help: u64,
) -> bool {
    let Ok((_, fingerprint, force_stale)) = graph.freshness_token() else {
        return false;
    };
    if force_stale || !project.validated || project.search_roots.is_none() {
        return false;
    }
    let universe = super::universe::ScannedUniverse::scan_project(project);
    if !universe.clean() {
        return false;
    }
    let Some(current) = fingerprint_of_project(&universe.stats, project, platform_help) else {
        return false;
    };
    current == fingerprint
}

/// The BLAKE3-based 64-bit fold shared by every consumer that reduces the
/// topology hex digest to one word (graph freshness, broker identity), so the
/// same topology always reduces to the same value everywhere.
pub(crate) fn topology_hex_u64(hex: &str) -> u64 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(hex.as_bytes());
    let bytes = hasher.finalize();
    u64::from_le_bytes(bytes.as_bytes()[..8].try_into().expect("blake3 yields >= 8 bytes"))
}

/// Granular drift between a built graph's stored per-file fingerprints and the
/// current on-disk state. The body-only fast path acts on this; today it is computed
/// for observability while the full rebuild still runs.
pub(crate) struct WorkspaceDiff {
    pub(crate) added: Vec<String>,
    pub(crate) removed: Vec<String>,
    pub(crate) modified: Vec<String>,
}

/// None means a removal cannot be attributed to its stored root. Never publish
/// a point patch against a different file in that case.
pub(crate) fn classify_changes_with_roots(
    stored: &std::collections::HashMap<bsl_search::FileKey, [u8; 32]>,
    current: &[FileStat],
    roots: Option<&bsl_search::WorkspaceRoots>,
) -> Option<WorkspaceDiff> {
    let mut added = Vec::new();
    let mut modified = Vec::new();
    let mut seen = HashSet::with_capacity(current.len());
    let mut walked_alias_keys = HashSet::new();
    for stat in current {
        let Some(key) = roots.and_then(|roots| stat.key(roots)) else {
            added.push(stat.path.clone());
            continue;
        };
        if let Some(roots) = roots {
            if !stdx::path_exclusion::same_path_ignoring_windows_verbatim(
                &stat.walked,
                &stat.canonical,
            ) {
                if let Some(walked_key) = roots.root_of(&stat.walked, &stat.walked) {
                    if walked_key != key {
                        walked_alias_keys.insert(walked_key);
                    }
                }
            }
        }
        let hash = stat.persisted_content_hash();
        seen.insert(key.clone());
        match stored.get(&key) {
            None => added.push(stat.path.clone()),
            Some(fp) if *fp != hash => modified.push(stat.path.clone()),
            Some(_) => {}
        }
    }
    let mut removed = Vec::new();
    for key in stored.keys().filter(|key| !seen.contains(*key)) {
        if let Some(roots) = roots {
            // A removed file replaced by a symlink/junction that wins a live target's
            // walked spelling changes that target's logical module/form ID while keeping
            // its physical FileKey and content hash unchanged; fall back to a full rebuild.
            if walked_alias_keys.contains(key) {
                return None;
            }
            // Patch identities must keep the scan's canonical spelling even after a
            // case-only rename on Windows/macOS, and never resolve into a different root.
            let walked = roots.resolve_walked(key)?;
            let text = walked.to_str()?;
            if roots.root_of(&walked, &walked).as_ref() != Some(key) {
                return None;
            }
            removed.push(text.to_owned());
        } else {
            removed.push(key.path.clone());
        }
    }
    added.sort();
    modified.sort();
    removed.sort();
    Some(WorkspaceDiff { added, removed, modified })
}

pub(super) fn relative_event_path(
    path: &Path,
    workspace_root: &Path,
    roots: Option<&bsl_search::WorkspaceRoots>,
) -> String {
    if let Some(relative) = stdx::path_exclusion::strip_within(path, workspace_root).or_else(|| {
        roots
            .and_then(|roots| stdx::path_exclusion::strip_within(path, roots.workspace_canonical()))
    }) {
        return relative.to_string_lossy().replace('\\', "/");
    }
    let Some(key) =
        roots.and_then(|roots| roots.root_of(path, path).or_else(|| roots.key_of_path(path)))
    else {
        return "<unregistered>".to_owned();
    };
    if let Some(declared_rel) = roots.and_then(|roots| roots.declared_rel_from_workspace(&key)) {
        return declared_rel;
    }
    let root_id = if key.root_id.is_empty() { "configuration" } else { &key.root_id };
    format!("{root_id}/{}", key.path.replace('\\', "/"))
}

impl WorkspaceDiff {
    pub(crate) fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.modified.is_empty()
    }

    /// Whether any changed file is `.xml` metadata. Metadata drift can change
    /// configuration visibility for *any* module, so it forces a full rebuild — no
    /// fast path is sound for it.
    #[cfg(test)]
    pub(crate) fn touches_metadata(&self) -> bool {
        self.added
            .iter()
            .chain(&self.removed)
            .chain(&self.modified)
            .any(|p| bsl_conventions::str_has_extension(p, bsl_conventions::XML_EXTENSION))
    }
}

/// Computes a semantic structure hash of an XML document, ignoring elements
/// like `<Version>` and `<Comment>`, XML comments, and indentation between elements.
#[cfg(test)]
pub(crate) fn xml_semantic_hash(xml_text: &str) -> [u8; 32] {
    match stream_xml_semantic_hash(std::io::Cursor::new(xml_text.as_bytes())) {
        Ok(hash) => hash,
        Err(_) => *blake3::hash(xml_text.as_bytes()).as_bytes(),
    }
}

#[cfg(test)]
pub(crate) fn xml_semantic_hash_u64(xml_text: &str) -> u64 {
    let hash = xml_semantic_hash(xml_text);
    u64::from_le_bytes(hash[..8].try_into().expect("blake3 hash >= 8 bytes"))
}

pub(crate) fn xml_semantic_hash_file(path: &Path) -> Option<[u8; 32]> {
    xml_semantic_hash_file_aliased(path, path)
}

/// Stream-hash an XML file without buffering the whole file or building a DOM.
/// Returns `None` if the file cannot be read or is not valid UTF-8, matching
/// `String::from_utf8(read_aliased(...))`. Malformed valid-UTF-8 XML falls back
/// to the raw BLAKE3 hash of the file bytes.
pub(crate) fn xml_semantic_hash_file_aliased(canonical: &Path, walked: &Path) -> Option<[u8; 32]> {
    let file = stdx::read_gate::open_aliased_settled(canonical, walked).ok()?;
    let mut validator = Utf8ValidatingReader::new(file);
    let result = {
        let reader = std::io::BufReader::with_capacity(64 * 1024, &mut validator);
        stream_xml_semantic_hash(reader)
    };
    if validator.saw_invalid_utf8 {
        return None;
    }
    match result {
        Ok(hash) => Some(hash),
        Err(StreamHashError::Io) => None,
        Err(StreamHashError::MalformedXml) => {
            // Cold path: re-read and stream BLAKE3 while verifying full-file UTF-8.
            let file = stdx::read_gate::open_aliased_settled(canonical, walked).ok()?;
            hash_raw_utf8_file(file)
        }
    }
}

/// The persisted `sig_hash` of every XML entry of `stats`, by stats index (`None` for
/// a non-XML entry or an unreadable file), each equal to [`xml_semantic_hash_file`]
/// of that entry. Streaming XML hashing uses only a fixed-size buffer per worker (no DOM),
/// so all pool workers stay busy while still scheduling largest files first.
pub(crate) fn xml_sig_hashes(stats: &[FileStat]) -> Vec<Option<u64>> {
    xml_sig_hashes_within(stats, u64::MAX)
}

fn xml_sig_hashes_within(stats: &[FileStat], bytes_in_flight: u64) -> Vec<Option<u64>> {
    let xml: Vec<usize> = (0..stats.len())
        .filter(|&index| {
            bsl_conventions::str_has_extension(&stats[index].path, bsl_conventions::XML_EXTENSION)
        })
        .collect();
    let sizes: Vec<u64> = xml.iter().map(|&index| stats[index].len).collect();
    let hashed = super::byte_budget::map_largest_first(&sizes, bytes_in_flight, |at| {
        xml_semantic_hash_file_aliased(&stats[xml[at]].canonical, &stats[xml[at]].walked)
            .map(|h| u64::from_le_bytes(h[..8].try_into().expect("blake3 hash >= 8 bytes")))
    });
    let mut hashes = vec![None; stats.len()];
    for (at, hash) in hashed.into_iter().enumerate() {
        hashes[xml[at]] = hash;
    }
    hashes
}

#[cfg(test)]
mod sig_hash_tests {
    use super::*;

    /// Parallel hashing is a scheduling change only: every entry's `sig_hash` equals
    /// the sequential per-file hash, at the entry's own index, with a file larger than
    /// the whole byte cap, an unreadable entry (a directory) and non-XML rows mixed in.
    #[test]
    fn parallel_sig_hashes_equal_sequential_ones_in_stats_order() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let mut stats = Vec::new();
        for i in 0..45u32 {
            let path = dir.path().join(format!("Obj{i}.xml"));
            // Sizes from a few bytes to ~10 KB, not monotone in the index.
            let body = "<Item attr=\"v\">текст</Item>".repeat(((i * 7) % 45) as usize * 8 + 1);
            let xml = format!("<MetaDataObject><Properties><Name>N{i}</Name><Version>{i}</Version></Properties>{body}</MetaDataObject>");
            std::fs::write(&path, &xml).unwrap();
            stats.push(FileStat::for_test(path.to_str().unwrap(), 0, xml.len() as u64));
            if i % 9 == 0 {
                let module = dir.path().join(format!("M{i}.bsl"));
                std::fs::write(&module, "Процедура П() КонецПроцедуры").unwrap();
                stats.push(FileStat::for_test(module.to_str().unwrap(), 0, 10));
            }
        }
        let unreadable = dir.path().join("Dir.xml");
        std::fs::create_dir(&unreadable).unwrap();
        stats.insert(7, FileStat::for_test(unreadable.to_str().unwrap(), 0, 1));

        let largest = stats.iter().map(|s| s.len).max().unwrap();
        assert!(largest > 1024, "the fixture must hold a file larger than the cap");
        let parallel = xml_sig_hashes_within(&stats, 1024);

        let sequential: Vec<Option<u64>> = stats
            .iter()
            .map(|stat| {
                bsl_conventions::str_has_extension(&stat.path, bsl_conventions::XML_EXTENSION)
                    .then(|| xml_semantic_hash_file(&stat.canonical))
                    .flatten()
                    .map(|h| u64::from_le_bytes(h[..8].try_into().unwrap()))
            })
            .collect();
        assert_eq!(parallel.len(), stats.len());
        assert_eq!(parallel, sequential);
        assert_eq!(parallel[7], None, "the directory entry hashes to nothing");
        assert!(parallel.iter().filter(|h| h.is_some()).count() == 45);
        assert!(
            parallel.iter().filter_map(|h| *h).collect::<std::collections::HashSet<_>>().len() > 40,
            "distinct files hash differently, so a row written to a wrong index is visible"
        );
    }
}

enum StreamHashError {
    Io,
    MalformedXml,
}

/// Streaming UTF-8 validator wrapping a `Read` source so invalid UTF-8 anywhere
/// in a file (even inside ignored comments) is detected without buffering the whole file.
struct Utf8ValidatingReader<R> {
    inner: R,
    pending: [u8; 4],
    pending_len: usize,
    saw_invalid_utf8: bool,
}

impl<R> Utf8ValidatingReader<R> {
    fn new(inner: R) -> Self {
        Self { inner, pending: [0; 4], pending_len: 0, saw_invalid_utf8: false }
    }

    fn validate_chunk(&mut self, chunk: &[u8]) -> bool {
        let mut slice = chunk;
        if self.pending_len > 0 {
            let need = (4 - self.pending_len).min(slice.len());
            self.pending[self.pending_len..self.pending_len + need].copy_from_slice(&slice[..need]);
            let combined_len = self.pending_len + need;
            match std::str::from_utf8(&self.pending[..combined_len]) {
                Ok(_) => {
                    self.pending_len = 0;
                    slice = &slice[need..];
                }
                Err(e) if e.valid_up_to() > 0 => {
                    let consumed_from_chunk = e.valid_up_to().saturating_sub(self.pending_len);
                    self.pending_len = 0;
                    slice = &slice[consumed_from_chunk..];
                }
                Err(e) if e.error_len().is_none() => {
                    self.pending_len = combined_len;
                    return true;
                }
                Err(_) => {
                    self.saw_invalid_utf8 = true;
                    return false;
                }
            }
        }
        match std::str::from_utf8(slice) {
            Ok(_) => true,
            Err(e) if e.error_len().is_none() => {
                let tail = &slice[e.valid_up_to()..];
                self.pending[..tail.len()].copy_from_slice(tail);
                self.pending_len = tail.len();
                true
            }
            Err(_) => {
                self.saw_invalid_utf8 = true;
                false
            }
        }
    }
}

impl<R: std::io::Read> std::io::Read for Utf8ValidatingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n == 0 {
            if self.pending_len > 0 {
                self.saw_invalid_utf8 = true;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "truncated UTF-8 sequence",
                ));
            }
            return Ok(0);
        }
        if !self.validate_chunk(&buf[..n]) {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid UTF-8"));
        }
        Ok(n)
    }
}

fn hash_raw_utf8_file(file: std::fs::File) -> Option<[u8; 32]> {
    use std::io::Read as _;
    let mut reader = Utf8ValidatingReader::new(file);
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    if reader.saw_invalid_utf8 {
        return None;
    }
    Some(*hasher.finalize().as_bytes())
}

struct XmlElementFrame {
    is_properties: bool,
    has_element_child: bool,
    /// Whitespace-only text chunks seen before any child element of this frame.
    /// Dropped as indentation if a child element arrives; flushed as leaf text on `</End>`.
    pending_ws: Vec<String>,
}

fn is_xml_ws(text: &str) -> bool {
    text.bytes().all(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n')) || text.trim().is_empty()
}

fn flush_text_buf(
    text_buf: &mut String,
    stack: &mut [XmlElementFrame],
    skip_depth: usize,
    hasher: &mut blake3::Hasher,
) -> Result<(), StreamHashError> {
    if text_buf.is_empty() {
        return Ok(());
    }
    if skip_depth > 0 {
        text_buf.clear();
        return Ok(());
    }
    let Some(frame) = stack.last_mut() else {
        let ws = is_xml_ws(text_buf);
        text_buf.clear();
        return if ws { Ok(()) } else { Err(StreamHashError::MalformedXml) };
    };
    if is_xml_ws(text_buf) {
        if !frame.has_element_child {
            frame.pending_ws.push(std::mem::take(text_buf));
        } else {
            text_buf.clear();
        }
    } else {
        for ws in frame.pending_ws.drain(..) {
            hasher.update(b"T");
            hash_xml_part(&ws, hasher);
        }
        hasher.update(b"T");
        hash_xml_part(text_buf, hasher);
        text_buf.clear();
    }
    Ok(())
}

fn resolve_ns_str(ns: quick_xml::name::ResolveResult<'_>) -> Result<&str, StreamHashError> {
    match ns {
        quick_xml::name::ResolveResult::Bound(ns) => {
            std::str::from_utf8(ns.into_inner()).map_err(|_| StreamHashError::MalformedXml)
        }
        quick_xml::name::ResolveResult::Unbound => Ok(""),
        quick_xml::name::ResolveResult::Unknown(_) => Err(StreamHashError::MalformedXml),
    }
}

fn stream_xml_semantic_hash<R: std::io::BufRead>(
    mut input: R,
) -> Result<[u8; 32], StreamHashError> {
    use quick_xml::events::Event;

    // Strip optional UTF-8 BOM so it is not treated as non-whitespace text before root.
    if input.fill_buf().is_ok_and(|peek| peek.starts_with(b"\xEF\xBB\xBF")) {
        input.consume(3);
    }

    let mut reader = quick_xml::NsReader::from_reader(input);
    reader.config_mut().check_end_names = true;

    let mut hasher = blake3::Hasher::new();
    let mut buf = Vec::with_capacity(4096);
    let mut stack: Vec<XmlElementFrame> = Vec::with_capacity(16);
    let mut text_buf = String::new();
    let mut attrs_buf: Vec<(String, String, String)> = Vec::new();
    let mut skip_depth: usize = 0;
    let mut root_elements: usize = 0;

    loop {
        buf.clear();
        let (ns, event) = match reader.read_resolved_event_into(&mut buf) {
            Ok(pair) => pair,
            Err(quick_xml::Error::Io(_)) => return Err(StreamHashError::Io),
            Err(_) => return Err(StreamHashError::MalformedXml),
        };
        match event {
            Event::Start(ref e) | Event::Empty(ref e) => {
                let is_empty = matches!(event, Event::Empty(_));
                flush_text_buf(&mut text_buf, &mut stack, skip_depth, &mut hasher)?;
                if skip_depth > 0 {
                    if !is_empty {
                        skip_depth += 1;
                    }
                    continue;
                }
                let ns_uri = resolve_ns_str(ns)?;
                let local_name = e.local_name();
                let local = std::str::from_utf8(local_name.into_inner())
                    .map_err(|_| StreamHashError::MalformedXml)?;
                if stack.is_empty() {
                    root_elements += 1;
                    if root_elements > 1 {
                        return Err(StreamHashError::MalformedXml);
                    }
                }
                let parent_is_properties = stack.last().is_some_and(|f| f.is_properties);
                if let Some(parent) = stack.last_mut() {
                    parent.has_element_child = true;
                    parent.pending_ws.clear();
                }
                if parent_is_properties
                    && (local.eq_ignore_ascii_case("Version")
                        || local.eq_ignore_ascii_case("Comment"))
                {
                    if !is_empty {
                        skip_depth = 1;
                    }
                    continue;
                }
                hasher.update(b"E+");
                hash_xml_part(ns_uri, &mut hasher);
                hash_xml_part(local, &mut hasher);

                attrs_buf.clear();
                for attr_res in e.attributes() {
                    let attr = attr_res.map_err(|_| StreamHashError::MalformedXml)?;
                    let key_bytes = attr.key.as_ref();
                    if key_bytes == b"xmlns" || key_bytes.starts_with(b"xmlns:") {
                        continue;
                    }
                    let (attr_ns, attr_local) = reader.resolver().resolve_attribute(attr.key);
                    let attr_ns_str = resolve_ns_str(attr_ns)?;
                    let attr_local_str = std::str::from_utf8(attr_local.into_inner())
                        .map_err(|_| StreamHashError::MalformedXml)?;
                    let val = attr.unescape_value().map_err(|_| StreamHashError::MalformedXml)?;
                    attrs_buf.push((
                        attr_ns_str.to_owned(),
                        attr_local_str.to_owned(),
                        val.into_owned(),
                    ));
                }
                if attrs_buf.len() > 1 {
                    attrs_buf.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                    // Reject duplicate `(ns, local_name)` attributes, matching roxmltree.
                    for pair in attrs_buf.windows(2) {
                        if pair[0].0 == pair[1].0 && pair[0].1 == pair[1].1 {
                            return Err(StreamHashError::MalformedXml);
                        }
                    }
                }
                for (a_ns, a_name, a_val) in &attrs_buf {
                    hasher.update(b"A");
                    hash_xml_part(a_ns, &mut hasher);
                    hash_xml_part(a_name, &mut hasher);
                    hash_xml_part(a_val, &mut hasher);
                }

                if is_empty {
                    hasher.update(b"E-");
                } else {
                    stack.push(XmlElementFrame {
                        is_properties: local.eq_ignore_ascii_case("Properties"),
                        has_element_child: false,
                        pending_ws: Vec::new(),
                    });
                }
            }
            Event::End(_) => {
                flush_text_buf(&mut text_buf, &mut stack, skip_depth, &mut hasher)?;
                if skip_depth > 0 {
                    skip_depth -= 1;
                    continue;
                }
                let Some(frame) = stack.pop() else {
                    return Err(StreamHashError::MalformedXml);
                };
                if !frame.has_element_child {
                    for ws in frame.pending_ws {
                        hasher.update(b"T");
                        hash_xml_part(&ws, &mut hasher);
                    }
                }
                hasher.update(b"E-");
            }
            Event::Text(t) => {
                if skip_depth == 0 {
                    let content = t.xml10_content().map_err(|_| StreamHashError::MalformedXml)?;
                    text_buf.push_str(&content);
                }
            }
            Event::CData(c) => {
                if skip_depth == 0 {
                    let content = c.xml10_content().map_err(|_| StreamHashError::MalformedXml)?;
                    text_buf.push_str(&content);
                }
            }
            Event::GeneralRef(r) => {
                if skip_depth == 0 {
                    if let Some(ch) =
                        r.resolve_char_ref().map_err(|_| StreamHashError::MalformedXml)?
                    {
                        text_buf.push(ch);
                    } else {
                        let name = r.decode().map_err(|_| StreamHashError::MalformedXml)?;
                        let resolved = quick_xml::escape::resolve_xml_entity(&name)
                            .ok_or(StreamHashError::MalformedXml)?;
                        text_buf.push_str(resolved);
                    }
                }
            }
            Event::Comment(_) => {
                // Comments split adjacent text nodes in DOM representation.
                flush_text_buf(&mut text_buf, &mut stack, skip_depth, &mut hasher)?;
            }
            Event::Decl(_) | Event::PI(_) | Event::DocType(_) => {}
            Event::Eof => {
                flush_text_buf(&mut text_buf, &mut stack, skip_depth, &mut hasher)?;
                if !stack.is_empty() || skip_depth != 0 || root_elements != 1 {
                    return Err(StreamHashError::MalformedXml);
                }
                break;
            }
        }
    }

    Ok(*hasher.finalize().as_bytes())
}

fn hash_xml_part(value: &str, hasher: &mut blake3::Hasher) {
    hasher.update(&(value.len() as u64).to_le_bytes());
    hasher.update(value.as_bytes());
}

/// Classify per-file drift between the stored fingerprint map (read from a built
/// graph's `files` table) and the current on-disk stats. A path present only on disk
/// is `added`, present only in the store is `removed`, present in both with a
/// different fingerprint is `modified`.
pub(crate) fn classify_changes(
    stored: &std::collections::HashMap<String, u64>,
    current: &[FileStat],
) -> WorkspaceDiff {
    let mut added = Vec::new();
    let mut modified = Vec::new();
    let mut seen: HashSet<&str> = HashSet::with_capacity(current.len());

    for stat in current {
        seen.insert(stat.path.as_str());
        match stored.get(&stat.path) {
            None => added.push(stat.path.clone()),
            Some(&fp) if fp != stat.fingerprint() => modified.push(stat.path.clone()),
            Some(_) => {}
        }
    }
    let mut removed: Vec<String> =
        stored.keys().filter(|p| !seen.contains(p.as_str())).cloned().collect();

    added.sort();
    modified.sort();
    removed.sort();
    WorkspaceDiff { added, removed, modified }
}

#[cfg(test)]
mod diff_tests {
    use super::*;

    #[test]
    fn removed_module_cannot_silently_move_to_a_nested_root() {
        use bsl_search::WorkspaceRoots;
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ext = root.join("ext");
        let nested = ext.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        let cf = root.join("cf");
        std::fs::create_dir_all(&cf).unwrap();
        let (previous, _) = WorkspaceRoots::build(&root, &cf, std::slice::from_ref(&ext));
        for rel in ["Module.bsl", "Form.xml"] {
            let path = nested.join(rel);
            let key = previous.root_of(&path, &path).unwrap();
            let stored = std::collections::HashMap::from([(key, [0; 32])]);
            let (current, rejected) =
                WorkspaceRoots::build(&root, &cf, &[ext.clone(), nested.clone()]);
            assert!(rejected.is_empty());
            assert!(
                classify_changes_with_roots(&stored, &[], Some(&current)).is_none(),
                "removed {rel} must refuse attribution when intercepted by a nested root"
            );
        }
    }

    #[test]
    fn removed_file_winning_live_walked_alias_forces_full_rebuild() {
        use bsl_search::WorkspaceRoots;
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (roots, rejected) = WorkspaceRoots::build(&root, &root, &[]);
        assert!(rejected.is_empty());

        let removed_path = root.join("CommonModules/A/Ext/Module.bsl");
        let live_path = root.join("CommonModules/Jobs/Ext/Module.bsl");
        let removed_key = roots.root_of(&removed_path, &removed_path).unwrap();
        let live_key = roots.root_of(&live_path, &live_path).unwrap();
        let live_hash = [7u8; 32];
        let stored =
            std::collections::HashMap::from([(removed_key, [1u8; 32]), (live_key, live_hash)]);
        let current = vec![FileStat {
            walked: removed_path,
            content_hash: Some(live_hash),
            ..FileStat::for_test(&live_path.to_string_lossy(), 0, 0)
        }];
        assert!(
            classify_changes_with_roots(&stored, &current, Some(&roots)).is_none(),
            "removed key reclaimed as live target's walked alias must force a full rebuild"
        );
    }

    #[test]
    fn metadata_drift_is_seen_in_any_extension_spelling() {
        let diff = WorkspaceDiff {
            added: vec!["cfg/Meta.XML".to_string()],
            removed: Vec::new(),
            modified: Vec::new(),
        };
        assert!(diff.touches_metadata(), "верхнерегистровый .XML — тоже дрейф метаданных");
    }

    #[test]
    fn xml_semantic_hash_ignores_version_and_comment() {
        let xml1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject>
    <Configuration>
        <Properties>
            <Name>TestConfig</Name>
            <Version>1.0.0.1</Version>
            <Comment>Initial release</Comment>
        </Properties>
    </Configuration>
</MetaDataObject>"#;

        let xml2 = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject>
    <Configuration>
        <Properties>
            <Name>TestConfig</Name>
            <Version>1.0.0.2</Version>
            <Comment>Hotfix release with updated comment</Comment>
        </Properties>
    </Configuration>
</MetaDataObject>"#;

        assert_eq!(xml_semantic_hash(xml1), xml_semantic_hash(xml2));
        assert_eq!(xml_semantic_hash_u64(xml1), xml_semantic_hash_u64(xml2));
    }

    #[test]
    fn xml_semantic_hash_detects_structural_changes() {
        let xml1 =
            r#"<Configuration><Properties><Name>Config1</Name></Properties></Configuration>"#;
        let xml2 =
            r#"<Configuration><Properties><Name>Config2</Name></Properties></Configuration>"#;
        assert_ne!(xml_semantic_hash(xml1), xml_semantic_hash(xml2));
    }

    #[test]
    fn xml_semantic_hash_ignores_comments_and_formatting() {
        let xml1 =
            r#"<Configuration><Properties><Name>Config1</Name></Properties></Configuration>"#;
        let xml2 = r#"<Configuration>
    <!-- some XML comment -->
    <Properties>
        <Name>Config1</Name>
    </Properties>
</Configuration>"#;
        assert_eq!(xml_semantic_hash(xml1), xml_semantic_hash(xml2));
    }

    /// The metadata parser reads element text verbatim, so whitespace inside a leaf
    /// value is a different name, code or data path, not formatting.
    #[test]
    fn xml_semantic_hash_keeps_whitespace_inside_leaf_text() {
        let base = r#"<Catalog><Properties><Name>Товары</Name></Properties></Catalog>"#;
        for edited in [
            r#"<Catalog><Properties><Name>Товары </Name></Properties></Catalog>"#,
            r#"<Catalog><Properties><Name> Товары</Name></Properties></Catalog>"#,
            "<Catalog><Properties><Name>\n    Товары\n</Name></Properties></Catalog>",
        ] {
            assert_ne!(xml_semantic_hash(base), xml_semantic_hash(edited), "{edited}");
        }
        assert_ne!(
            xml_semantic_hash(r#"<Catalog><Properties><Name/></Properties></Catalog>"#),
            xml_semantic_hash(r#"<Catalog><Properties><Name> </Name></Properties></Catalog>"#),
        );
    }

    #[test]
    fn xml_semantic_hash_keeps_tree_boundaries_and_namespaces() {
        assert_ne!(xml_semantic_hash("<A><B/></A>"), xml_semantic_hash("<A/><B/>"));
        assert_ne!(
            xml_semantic_hash("<A xmlns='urn:one'/>"),
            xml_semantic_hash("<A xmlns='urn:two'/>")
        );
    }

    #[test]
    fn streaming_xml_hash_matches_roxmltree_reference() {
        fn roxmltree_ref(xml_text: &str) -> [u8; 32] {
            fn walk(node: bsl_metadata::roxmltree::Node<'_, '_>, hasher: &mut blake3::Hasher) {
                if node.is_element() {
                    let tag = node.tag_name().name();
                    if node.parent().is_some_and(|parent| {
                        parent.is_element()
                            && parent.tag_name().name().eq_ignore_ascii_case("Properties")
                            && (tag.eq_ignore_ascii_case("Version")
                                || tag.eq_ignore_ascii_case("Comment"))
                    }) {
                        return;
                    }
                    hasher.update(b"E+");
                    hash_xml_part(node.tag_name().namespace().unwrap_or(""), hasher);
                    hash_xml_part(tag, hasher);
                    let mut attrs: Vec<_> = node.attributes().collect();
                    attrs.sort_by_key(|a| (a.namespace().unwrap_or(""), a.name()));
                    for attr in attrs {
                        hasher.update(b"A");
                        hash_xml_part(attr.namespace().unwrap_or(""), hasher);
                        hash_xml_part(attr.name(), hasher);
                        hash_xml_part(attr.value(), hasher);
                    }
                } else if node.is_text() {
                    if let Some(text) = node.text() {
                        let indentation = text.trim().is_empty()
                            && node
                                .parent()
                                .is_some_and(|parent| parent.children().any(|c| c.is_element()));
                        if !indentation {
                            hasher.update(b"T");
                            hash_xml_part(text, hasher);
                        }
                    }
                }
                for child in node.children() {
                    if child.is_comment() {
                        continue;
                    }
                    walk(child, hasher);
                }
                if node.is_element() {
                    hasher.update(b"E-");
                }
            }
            let Ok(doc) = bsl_metadata::roxmltree::Document::parse(xml_text) else {
                return *blake3::hash(xml_text.as_bytes()).as_bytes();
            };
            let mut hasher = blake3::Hasher::new();
            walk(doc.root(), &mut hasher);
            *hasher.finalize().as_bytes()
        }

        let cases = [
            "\u{feff}<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n<MetaDataObject xmlns=\"http://v8.1c.ru/8.3/MDClasses\" xmlns:v8=\"http://v8.1c.ru/8.1/data/core\" version=\"2.17\">\r\n\t<Catalog uuid=\"abc\">\r\n\t\t<Properties>\r\n\t\t\t<Name>Товары &amp; Услуги &#x410;</Name>\r\n\t\t\t<Version>1.2.3</Version>\r\n\t\t\t<Comment>ignored</Comment>\r\n\t\t\t<Empty/>\r\n\t\t\t<Spaces>   </Spaces>\r\n\t\t</Properties>\r\n\t</Catalog>\r\n</MetaDataObject>",
            "<Root b=\"2\" a=\"1\" xmlns:x=\"urn:x\" x:k=\"v\"><!-- c --><Leaf>a<!-- c -->b</Leaf><![CDATA[raw <tag>]]></Root>",
            "<A><B/></A>",
            "<A/><B/>",
            "<Unclosed><Child>",
            "<Dup a=\"1\" a=\"2\"/>",
            "<Unbound:Tag/>",
            "plain non-xml",
        ];
        for xml in &cases {
            assert_eq!(xml_semantic_hash(xml), roxmltree_ref(xml), "mismatch on: {xml}");
        }

        let dir = stdx::test_temp::tempdir().unwrap();
        let bad_utf8 = dir.path().join("bad.xml");
        std::fs::write(&bad_utf8, b"<Root><!-- \xFF\xFE --></Root>").unwrap();
        assert_eq!(xml_semantic_hash_file(&bad_utf8), None);
    }

    #[test]
    fn edt_ordinary_sidecar_fingerprint_tracks_oform_staleness() {
        use std::time::Duration;

        let dir = stdx::test_temp::tempdir().unwrap();
        let form_dir = dir.path().join("CommonForms/F");
        std::fs::create_dir_all(&form_dir).unwrap();
        let json = form_dir.join("Form.json");
        let oform = form_dir.join("Form.oform");
        std::fs::write(&json, r#"{"schema":2,"form":{"boundHandlers":[]}}"#).unwrap();
        std::fs::write(&oform, b"bin").unwrap();

        let t100 = UNIX_EPOCH + Duration::from_secs(100);
        let t200 = UNIX_EPOCH + Duration::from_secs(200);
        let t300 = UNIX_EPOCH + Duration::from_secs(300);
        std::fs::File::options().write(true).open(&json).unwrap().set_modified(t100).unwrap();
        std::fs::File::options().write(true).open(&oform).unwrap().set_modified(t200).unwrap();
        let stale_fp = file_fingerprint(&json).unwrap();

        std::fs::File::options().write(true).open(&json).unwrap().set_modified(t300).unwrap();
        let fresh_fp = file_fingerprint(&json).unwrap();
        assert_ne!(stale_fp, fresh_fp);
    }
}
