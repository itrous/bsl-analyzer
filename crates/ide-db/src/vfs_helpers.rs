use std::path::{Path, PathBuf};

use vfs::FileId;

use crate::{DirConfigRootCache, RootDatabase, RootDatabaseImpl};

pub fn get_file_path(db: &dyn RootDatabase, file_id: FileId) -> Option<PathBuf> {
    let db_impl = db.as_any().downcast_ref::<RootDatabaseImpl>()?;
    db_impl.get_file_path(file_id)
}

pub(crate) fn find_configuration_root(db: &dyn RootDatabase, file_path: &Path) -> Option<PathBuf> {
    let db_impl = db.as_any().downcast_ref::<RootDatabaseImpl>()?;
    db_impl.find_configuration_root(file_path)
}

pub(crate) fn indexed_metadata_reference_file_id(
    rdb: &RootDatabaseImpl,
    config_root: &str,
    kind: bsl_types::kind::MetadataReferenceKind,
    name: &str,
) -> Option<FileId> {
    use bsl_types::kind::MetadataReferenceKind;
    let listing = rdb.metadata_listing(config_root)?;
    match kind {
        MetadataReferenceKind::Role => {
            crate::metadata::resolve_role(rdb, listing, name.to_string()).and_then(|_| {
                crate::metadata::role_index(rdb, listing).lookup(name).map(|ids| ids.main)
            })
        }
        MetadataReferenceKind::EventSubscription => {
            crate::metadata::resolve_event_subscription(rdb, listing, name.to_string())
                .and_then(|_| crate::metadata::event_subscription_index(rdb, listing).lookup(name))
        }
        MetadataReferenceKind::ScheduledJob => {
            crate::metadata::resolve_scheduled_job(rdb, listing, name.to_string())
                .and_then(|_| crate::metadata::scheduled_job_index(rdb, listing).lookup(name))
        }
        MetadataReferenceKind::HttpService => {
            crate::metadata::resolve_http_service(rdb, listing, name.to_string())
                .and_then(|_| crate::metadata::http_service_index(rdb, listing).lookup(name))
        }
        MetadataReferenceKind::WebService => {
            crate::metadata::resolve_web_service(rdb, listing, name.to_string())
                .and_then(|_| crate::metadata::web_service_index(rdb, listing).lookup(name))
        }
        MetadataReferenceKind::Subsystem => {
            crate::metadata::resolve_subsystem(rdb, listing, name.to_string())
                .and_then(|_| crate::metadata::subsystem_index(rdb, listing).lookup(name))
        }
    }
}

/// Whether `dir` holds a configuration's markers: a `CommonModules/` directory or a
/// root descriptor (`Configuration.xml` or `Configuration/Configuration.mdo`).
pub(crate) fn is_configuration_root(dir: &Path) -> bool {
    if dir.join("CommonModules").is_dir() {
        tracing::debug!(?dir, "Found configuration root via CommonModules/");
        return true;
    }
    if bsl_metadata::source_layout::is_configuration_root_dir(dir) {
        tracing::debug!(?dir, "Found configuration root via descriptor");
        return true;
    }
    false
}

/// Cached directory-to-configuration-root walk shared across database clones/batches.
pub(crate) fn find_configuration_root_cached(
    cache: &DirConfigRootCache,
    file_path: &Path,
) -> Option<PathBuf> {
    walk_cached(cache, file_path).0
}

pub(crate) fn walk_cached(cache: &DirConfigRootCache, file_path: &Path) -> (Option<PathBuf>, bool) {
    let Some(mut current) = file_path.parent() else { return (None, false) };
    let mut cached = false;
    if let Some(hit) = cache.get(current) {
        return (hit.value().clone(), true);
    }
    let mut climbed = Vec::new();
    let found = loop {
        if let Some(hit) = cache.get(current) {
            cached = true;
            break hit.value().clone();
        }
        climbed.push(current.to_path_buf());
        if is_configuration_root(current) {
            break Some(current.to_path_buf());
        }
        current = match current.parent() {
            Some(parent) if parent != current => parent,
            _ => break None,
        };
    };
    for dir in climbed {
        cache.insert(dir, found.clone());
    }
    (found, cached)
}

/// [`RootDatabaseImpl::find_configuration_root`] for many files in one pass: each
/// directory the walk climbs is settled once and answered from `known` afterwards.
/// Valid while the tree does not change, which is why `known` lives no longer than the pass.
pub(crate) fn find_configuration_root_in_pass(
    file_path: &Path,
    known: &mut rustc_hash::FxHashMap<PathBuf, Option<PathBuf>>,
    hits: &mut usize,
) -> Option<PathBuf> {
    let mut climbed = Vec::new();
    let mut current = file_path.parent()?;
    let found = loop {
        if let Some(answer) = known.get(current) {
            *hits += 1;
            break answer.clone();
        }
        climbed.push(current.to_path_buf());
        if is_configuration_root(current) {
            break Some(current.to_path_buf());
        }
        current = match current.parent() {
            Some(parent) if parent != current => parent,
            _ => break None,
        };
    };
    for dir in climbed {
        known.insert(dir, found.clone());
    }
    found
}

/// Fast path-prefix check equivalent to [`std::path::Path::starts_with`] without
/// component iteration on normal Unix paths.
pub(crate) fn path_starts_with_fast(path: &Path, root: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let path_bytes = path.as_os_str().as_bytes();
        let root_bytes = root.as_os_str().as_bytes();
        let common = path_bytes
            .iter()
            .zip(root_bytes.iter())
            .position(|(a, b)| a != b)
            .unwrap_or_else(|| path_bytes.len().min(root_bytes.len()));
        if common == root_bytes.len() {
            if root_bytes.is_empty()
                || root_bytes.last() == Some(&b'/')
                || common == path_bytes.len()
                || path_bytes[common] == b'/'
            {
                return true;
            }
            if common > 0 && path_bytes[common - 1] != b'/' {
                return false;
            }
        } else if common < path_bytes.len() && common > 0 && path_bytes[common - 1] != b'/' {
            return false;
        }
    }
    path.starts_with(root)
}

/// Longest matching byte length among `configured` and `canonical` for `path`,
/// skipping the second check when both spellings are equal.
pub(crate) fn match_root_prefix_len(
    path: &Path,
    configured: &Path,
    canonical: &Path,
) -> Option<usize> {
    let mut best = path_starts_with_fast(path, configured).then_some(configured.as_os_str().len());
    if canonical != configured && path_starts_with_fast(path, canonical) {
        let len = canonical.as_os_str().len();
        best = Some(best.map_or(len, |prev| prev.max(len)));
    }
    best
}

fn snapshot_root_index(
    snap: &crate::metadata::WorkspaceConfigsSnapshot,
    root: &Path,
) -> Option<usize> {
    snap.paths.iter().enumerate().find_map(|(idx, (_, configured))| {
        let canonical = snap.canonical_paths.get(idx).map(PathBuf::as_path);
        let walked = snap.walked_paths.get(idx).map(PathBuf::as_path);
        (configured.as_path() == root || canonical == Some(root) || walked == Some(root))
            .then_some(idx)
    })
}

/// Distinct spellings recorded in `snapshot` for `root` (the requested spelling first,
/// followed by configured, precomputed canonical, and walked spellings when different).
pub(crate) fn root_path_candidates<'a>(
    snapshot: Option<&'a crate::metadata::WorkspaceConfigsSnapshot>,
    root: &'a Path,
) -> Vec<&'a Path> {
    let mut out = vec![root];
    let Some(snap) = snapshot else {
        return out;
    };
    let Some(idx) = snapshot_root_index(snap, root) else {
        return out;
    };
    let mut push_unique = |p: &'a Path| {
        if !p.as_os_str().is_empty() && !out.contains(&p) {
            out.push(p);
        }
    };
    push_unique(snap.paths[idx].1.as_path());
    if let Some(p) = snap.canonical_paths.get(idx) {
        push_unique(p.as_path());
    }
    if let Some(p) = snap.walked_paths.get(idx) {
        push_unique(p.as_path());
    }
    out
}

/// Resolve a configuration-level module (`SessionModule.bsl`, `ManagedApplicationModule.bsl`, …)
/// under `config_root` in its active storage format (`Designer` or `Edt`), matching conventional
/// segments case-insensitively and honouring the snapshot's precomputed root spellings.
///
/// When `METADATA_SOURCE_ROOT` is populated it is authoritative (no live-disk fallback);
/// otherwise format detection falls back to `ScopedFs` honouring `[source].exclude` on the
/// snapshot's pinned canonical root so retargeting a symlink after registration cannot shift it.
pub(crate) fn resolve_config_module_file(
    db: &dyn RootDatabase,
    source_root_id: base_db::SourceRootId,
    config_root: &Path,
    name: bsl_conventions::ConventionalName,
) -> Option<FileId> {
    let source_root = db.try_source_root_input(source_root_id)?;
    let snapshot = crate::metadata::WorkspaceConfigsInput::try_get(db).map(|i| i.snapshot(db));
    let candidates = root_path_candidates(snapshot.as_deref(), config_root);
    let format = if let Some(meta_root) = db.try_source_root_input(base_db::METADATA_SOURCE_ROOT) {
        candidates.iter().find_map(|cand_root| {
            bsl_metadata::source_layout::active_root_format_with_probe(cand_root, |cand, modes| {
                base_db::resolve_vfs_path_ci_query(
                    db,
                    meta_root,
                    cand.to_string_lossy().into_owned(),
                    modes,
                )
                .is_some()
            })
        })?
    } else {
        let disk_root = snapshot
            .as_deref()
            .and_then(|snap| {
                snapshot_root_index(snap, config_root)
                    .and_then(|idx| snap.canonical_paths.get(idx).map(PathBuf::as_path))
            })
            .unwrap_or(config_root);
        let mut exclusions =
            snapshot.as_ref().map(|s| s.source_exclusions.clone()).unwrap_or_default();
        if !exclusions.is_empty() {
            let aliases: Vec<(PathBuf, PathBuf)> = candidates
                .iter()
                .filter(|&&alias| alias != disk_root)
                .map(|&alias| (disk_root.to_path_buf(), alias.to_path_buf()))
                .collect();
            if !aliases.is_empty() {
                exclusions = exclusions.with_root_aliases(&aliases);
            }
        }
        let scoped = bsl_metadata::ScopedFs::new(&exclusions);
        bsl_metadata::source_layout::detect_root_format_in(disk_root, &scoped)
    };
    candidates.into_iter().find_map(|cand_root| {
        let (candidate, modes) = bsl_metadata::source_layout::application_module_candidate(
            cand_root,
            format,
            name.canonical(),
        );
        base_db::resolve_vfs_path_ci_query(
            db,
            source_root,
            candidate.to_string_lossy().into_owned(),
            modes,
        )
    })
}

/// Longest matching component count among `configured` and `canonical` for `path`,
/// skipping the second check when both spellings are equal.
pub(crate) fn match_root_prefix_components(
    path: &Path,
    configured: &Path,
    canonical: &Path,
) -> Option<usize> {
    let mut best = path_starts_with_fast(path, configured).then(|| configured.components().count());
    if canonical != configured && path_starts_with_fast(path, canonical) {
        let count = canonical.components().count();
        best = Some(best.map_or(count, |prev| prev.max(count)));
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_starts_with_fast_matches_std_starts_with() {
        let cases = [
            "",
            "/",
            "/a",
            "/a/",
            "/a/b",
            "/a/b/",
            "/a/b/c",
            "/a/bc",
            "/a/b/.",
            "/a/./b",
            "/a//b",
            "/a/b..",
            "/a/b..c",
            "/a/b..d",
            "/opt/erp/src/cf",
            "/opt/erp/src/cf/Catalogs/X/Ext/ObjectModule.bsl",
            "/opt/erp/src/cfe/Ext1",
            "/opt/erp/src/cfe/Ext1/CommonModules/M/Ext/Module.bsl",
            "rel/a/b",
            "rel/a",
            "rel/ab",
            "./rel/a",
        ];
        for p in &cases {
            for r in &cases {
                let path = Path::new(p);
                let root = Path::new(r);
                assert_eq!(
                    path_starts_with_fast(path, root),
                    path.starts_with(root),
                    "mismatch for path={p:?} root={r:?}"
                );
            }
        }
    }
}
