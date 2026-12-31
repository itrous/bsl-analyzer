use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use ide::ModuleId;
use rustc_hash::FxHashMap;
use vfs::FileId;

/// Marker error returned by `compute_body_patch_with_metadata` when a patch cannot reproduce
/// what a full rebuild would write. Nothing failed: the same reload builds the graph anew.
/// An ordinary error here would end the reload and its retries, leaving the graph stale.
#[derive(Debug)]
pub(crate) struct FullRebuildRequired {
    reason_code: &'static str,
    detail: String,
}

impl FullRebuildRequired {
    pub(super) fn error(reason_code: &'static str, detail: impl Into<String>) -> anyhow::Error {
        anyhow::Error::new(Self { reason_code, detail: detail.into() })
    }
}

impl std::fmt::Display for FullRebuildRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for FullRebuildRequired {}

/// Why the patch behind `error` gave way to a full rebuild, or the error itself when the
/// patch failed for another reason.
pub(crate) fn full_rebuild_reason(error: anyhow::Error) -> anyhow::Result<&'static str> {
    let required = error.downcast::<FullRebuildRequired>()?;
    tracing::info!("incremental reload: {required}; full rebuild");
    Ok(required.reason_code)
}

/// A changed module's recomputed body-free profile: its signature hash plus the
/// resolvable-name surface a caller-delta eligibility check needs — the lowercased
/// names of its exported methods, and whether any two methods fold to the same name
/// (a collision makes "exported name" != "resolvable name", since resolution is
/// first-wins).
pub struct ModuleProfile {
    pub sig_hash: u64,
    pub exported_lower: BTreeSet<String>,
    /// Every declared method name folded per character (matching `NormName`), including
    /// non-exported declarations that can shadow a lower-priority body in an extension overlay.
    pub declared_lower: BTreeSet<String>,
    pub has_collision: bool,
    /// The module's bytes could not be read. Not a property of its declarations —
    /// which is exactly why the caller-delta cannot work with it, see
    /// `caller_delta_plan`.
    pub unread: bool,
}

impl ModuleProfile {
    pub(crate) fn removed() -> Self {
        Self {
            sig_hash: 0,
            exported_lower: BTreeSet::new(),
            declared_lower: BTreeSet::new(),
            has_collision: false,
            unread: false,
        }
    }
}

/// Verify that every profiled module kept the same readability (`unread`) on the actual
/// patch reprojection pass as it had when `caller_delta_plan` decided eligibility.
pub(super) fn ensure_readability_matches_profiles(
    expected_profiles: Option<&FxHashMap<String, ModuleProfile>>,
    unread: &BTreeSet<PathBuf>,
) -> anyhow::Result<()> {
    if let Some(profiles) = expected_profiles {
        if !profiles
            .iter()
            .all(|(path, profile)| unread.contains(Path::new(path)) == profile.unread)
        {
            return Err(FullRebuildRequired::error(
                "readability_changed_during_patch",
                "module readability changed between profiling and patch reprojection",
            ));
        }
    }
    Ok(())
}

/// Recompute each module at `changed_paths`'s profile, for the incremental
/// eligibility checks (sig drift, and the caller-delta resolvable-name surface).
/// Builds a tiny resident index over only those modules — these reads are a module's
/// own item-tree + dispatch, no cross-module data — so it stays cheap. Keyed by
/// canonical path.
///
/// `files` is the operation's ALREADY-SCANNED enumeration: profiling must judge the
/// same universe the eligibility diff saw, not a fresh walk that may already differ.
#[cfg(test)]
pub fn recompute_module_profiles(
    project: &crate::graph::ProjectSnapshot,
    files: &[(FileId, PathBuf)],
    changed_paths: &[PathBuf],
) -> anyhow::Result<FxHashMap<String, ModuleProfile>> {
    recompute_module_profiles_aliased(
        project,
        files,
        changed_paths,
        &std::collections::HashMap::new(),
    )
}

/// [`recompute_module_profiles`] retaining the scanned walked spellings for gated reads.
pub fn recompute_module_profiles_aliased(
    project: &crate::graph::ProjectSnapshot,
    files: &[(FileId, PathBuf)],
    changed_paths: &[PathBuf],
    aliases: &std::collections::HashMap<PathBuf, PathBuf>,
) -> anyhow::Result<FxHashMap<String, ModuleProfile>> {
    use ide::graph_index::GraphIndex;

    let source_root = crate::graph::build_source_root(files);

    let changed_set: std::collections::HashSet<&Path> =
        changed_paths.iter().map(|p| p.as_path()).collect();
    let changed: Vec<(ModuleId, PathBuf)> = files
        .iter()
        .filter(|(_, p)| changed_set.contains(p.as_path()))
        .map(|(f, p)| (ModuleId::new(*f), p.clone()))
        .collect();

    let batch_files: Vec<(FileId, PathBuf)> =
        changed.iter().map(|(m, p)| (m.file_id, p.clone())).collect();
    // Profiling only compares signature hashes; the unread report belongs to the
    // passes that publish rows, not here.
    let db = crate::graph::input::db_for_files_aliased(
        &source_root,
        &batch_files,
        &project.configs,
        None,
        aliases,
    )
    .db;
    let modules: Vec<ModuleId> = changed.iter().map(|(m, _)| *m).collect();
    let index = GraphIndex::build(&db, &modules);

    let mut out = FxHashMap::default();
    for (module, path) in &changed {
        let Some(sig_hash) = index.module_sig_hash(*module) else {
            continue;
        };
        let methods = index.module_methods(*module).unwrap_or_default();
        let mut declared_lower = BTreeSet::new();
        let mut exported_lower = BTreeSet::new();
        let mut has_collision = false;
        for (name, exp) in &methods {
            let lower = stdx::case::fold_lower_per_char(name);
            if *exp {
                exported_lower.insert(lower.clone());
            }
            if !declared_lower.insert(lower) {
                has_collision = true;
            }
        }
        out.insert(
            path.to_string_lossy().into_owned(),
            ModuleProfile {
                sig_hash,
                exported_lower,
                declared_lower,
                has_collision,
                unread: index.is_unread(*module).unwrap_or(false),
            },
        );
    }

    Ok(out)
}
