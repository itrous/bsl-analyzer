use std::{
    error::Error,
    path::{Path, PathBuf},
};

use vfs::FileId;

/// User-facing CLI error whose `Debug` delegates to `Display`, matching `SourceSetArgsError`,
/// so `main() -> Result` prints a readable sentence instead of a quoted/escaped `String`.
pub(super) struct AnalyzeArgError(pub(super) String);

impl std::fmt::Display for AnalyzeArgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::fmt::Debug for AnalyzeArgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl Error for AnalyzeArgError {}

pub(super) enum TargetFilter {
    Paths(PathTargetFilter),
    OnlyExternals,
}

impl TargetFilter {
    pub(super) fn narrows_project(&self, has_non_external_roots: bool) -> bool {
        match self {
            Self::Paths(filter) => filter.narrows_project,
            Self::OnlyExternals => has_non_external_roots,
        }
    }

    pub(super) fn targeted_roots(&self) -> &[PathBuf] {
        match self {
            Self::Paths(filter) => &filter.targeted_roots,
            Self::OnlyExternals => &[],
        }
    }
}

/// Path-based filter selecting which files of the resolved project receive diagnostics
/// (`--target <PATH>` or `-s <subdir>` under a discovered config that declares a root).
/// Full project metadata and disk-backed files stay loaded so cross-module resolution works.
pub(super) struct PathTargetFilter {
    /// `(root_idx, walked_prefix)` pairs matched only against files yielded by the same
    /// source root, so a `..`-escaped path from another root can never match by raw prefix.
    match_prefixes: Vec<(usize, PathBuf)>,
    /// Configured root paths directly targeted or contained within the selected targets,
    /// resolved by deepest canonical ownership so a nested target never claims an enclosing
    /// symlinked root.
    targeted_roots: Vec<PathBuf>,
    /// True when at least one project source root is not fully covered by the selected
    /// targets, so the run cannot claim full-project coverage for baselines.
    narrows_project: bool,
}

impl PathTargetFilter {
    pub(super) fn matches(&self, root_idx: usize, path: &Path) -> bool {
        self.match_prefixes.iter().any(|(prefix_root, prefix)| {
            *prefix_root == root_idx && stdx::path_exclusion::strip_within(path, prefix).is_some()
        })
    }
}

fn resolve_root_pairs(source_roots: &[PathBuf]) -> Vec<(&PathBuf, Option<PathBuf>)> {
    source_roots
        .iter()
        .map(|root| (root, stdx::path_exclusion::resolve_as_far_as_it_goes(root)))
        .collect()
}

/// Computes `(root_idx, walked_prefix)` pairs for one resolved target by comparing
/// canonical paths (with Windows verbatim prefixes stripped via
/// `stdx::path_exclusion::resolve`), so raw `..` segments or symlinks cannot claim
/// unrelated subtrees or match the same file twice.
fn walk_entries_for_resolved(
    resolved_target: &Path,
    root_pairs: &[(&PathBuf, Option<PathBuf>)],
) -> Vec<(usize, PathBuf)> {
    let mut entries = Vec::new();
    for (root_idx, (root, resolved_root)) in root_pairs.iter().enumerate() {
        let Some(resolved_root) = resolved_root.as_deref() else { continue };
        let candidate = if let Some(suffix) =
            stdx::path_exclusion::strip_within(resolved_target, resolved_root)
        {
            Some(if suffix.as_os_str().is_empty() { (*root).clone() } else { root.join(suffix) })
        } else if stdx::path_exclusion::strip_within(resolved_root, resolved_target).is_some() {
            Some((*root).clone())
        } else {
            None
        };
        if let Some(walked) = candidate {
            let entry = (root_idx, walked);
            if !entries.contains(&entry) {
                entries.push(entry);
            }
        }
    }
    entries
}

fn is_target_excluded(
    resolved_target: &Path,
    walk_entries: &[(usize, PathBuf)],
    walked_exclusions: &project_model::ExcludedPaths,
) -> bool {
    walked_exclusions.is_excluded_resolved(resolved_target)
        || (!walk_entries.is_empty()
            && walk_entries
                .iter()
                .all(|(_, prefix)| walked_exclusions.is_excluded_resolved(prefix)))
}

fn format_roots(roots: &[PathBuf]) -> String {
    roots.iter().map(|root| root.display().to_string()).collect::<Vec<_>>().join(", ")
}

fn config_label(discovered_config_path: &Option<PathBuf>, project_root: &Path) -> String {
    discovered_config_path
        .as_deref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| project_root.display().to_string())
}

fn source_dir_conflict_error(
    source_dir: &Path,
    discovered_config_path: &Option<PathBuf>,
    project_root: &Path,
    proj_config: &project_model::ProjectConfig,
    source_roots: &[PathBuf],
    external_problem: bsl_metadata::ExternalRootProblem,
) -> String {
    let declared_root = proj_config
        .configuration_root
        .as_deref()
        .map(|root| format!("[source].root = \"{root}\""))
        .or_else(|| {
            proj_config.configuration_dependency.as_ref().map(|dep| match dep.version.as_deref() {
                Some(version) => format!("[source.configuration] ({}/{version})", dep.id),
                None => format!("[source.configuration] ({})", dep.id),
            })
        })
        .unwrap_or_else(|| "[source]".to_string());
    let detail = match external_problem {
        bsl_metadata::ExternalRootProblem::ObjectDirMissing { object } => format!(
            " (found external object XML for '{object}', but directory '{object}/' is missing)"
        ),
        bsl_metadata::ExternalRootProblem::AmbiguousObjectXml => {
            " (directory contains multiple XML files; expected a single external object export)"
                .to_string()
        }
        bsl_metadata::ExternalRootProblem::ObjectElementMissing => {
            " (XML file under this directory has no object element under MetaDataObject)"
                .to_string()
        }
        _ => String::new(),
    };
    format!(
        "source directory {} is outside the source roots configured in {} ({}, roots: [{}]){detail}. \
         Point -s at a directory inside those roots or at an external EPF/ERF export directory, \
         or run from the project root with --external NAME=PATH --target PATH.",
        source_dir.display(),
        config_label(discovered_config_path, project_root),
        declared_root,
        format_roots(source_roots),
    )
}

fn build_path_target_filter(
    resolved_targets: &[PathBuf],
    root_pairs: &[(&PathBuf, Option<PathBuf>)],
) -> PathTargetFilter {
    let mut match_prefixes = Vec::new();
    let mut targeted_roots = Vec::new();
    for resolved_target in resolved_targets {
        for entry in walk_entries_for_resolved(resolved_target, root_pairs) {
            if !match_prefixes.contains(&entry) {
                match_prefixes.push(entry);
            }
        }
        let mut deepest_owner: Option<(usize, &PathBuf)> = None;
        for (root, resolved_root) in root_pairs {
            let Some(resolved_root) = resolved_root.as_deref() else { continue };
            if stdx::path_exclusion::strip_within(resolved_root, resolved_target).is_some()
                && !targeted_roots.contains(*root)
            {
                targeted_roots.push((*root).clone());
            }
            if stdx::path_exclusion::strip_within(resolved_target, resolved_root).is_some() {
                let len = resolved_root.as_os_str().len();
                if deepest_owner.is_none_or(|(best_len, _)| len >= best_len) {
                    deepest_owner = Some((len, *root));
                }
            }
        }
        if let Some((_, owner)) = deepest_owner {
            if !targeted_roots.contains(owner) {
                targeted_roots.push(owner.clone());
            }
        }
    }
    let narrows_project = root_pairs.iter().any(|(_, resolved_root)| {
        !resolved_root.as_deref().is_some_and(|resolved_root| {
            resolved_targets.iter().any(|resolved_target| {
                stdx::path_exclusion::strip_within(resolved_root, resolved_target).is_some()
            })
        })
    });
    PathTargetFilter { match_prefixes, targeted_roots, narrows_project }
}

#[allow(
    clippy::too_many_arguments,
    reason = "each input is a separate fact about where the config came from"
)]
pub(super) fn resolve_target_filter(
    source_dir: &Path,
    project_root: &Path,
    discovered_config_path: &Option<PathBuf>,
    discovered_with_declared_root: bool,
    no_externals: bool,
    raw_targets: &[PathBuf],
    only_externals: bool,
    proj_config: &mut project_model::ProjectConfig,
    project: &mut project_model::Project,
) -> Result<Option<TargetFilter>, Box<dyn Error + Send + Sync>> {
    // Normalize through `stdx::path_exclusion::resolve` so Windows paths drop the `\\?\`
    // verbatim prefix and match `resolve_as_far_as_it_goes` on source roots.
    let resolved_source_dir =
        stdx::path_exclusion::resolve(source_dir).unwrap_or_else(|_| source_dir.to_path_buf());

    if project_root != source_dir {
        let source_roots = project.source_roots();
        let pairs = resolve_root_pairs(&source_roots);
        let walked_exclusions = project.source_exclusions().respelled_under(&source_roots);
        let source_entries = walk_entries_for_resolved(&resolved_source_dir, &pairs);
        if is_target_excluded(&resolved_source_dir, &source_entries, &walked_exclusions) {
            if raw_targets.is_empty() && !only_externals {
                return Err(Box::new(AnalyzeArgError(format!(
                    "source directory {} is excluded by [source].exclude / [source].exclude_globs in {}",
                    source_dir.display(),
                    config_label(discovered_config_path, project_root),
                ))));
            }
        } else if discovered_with_declared_root && source_entries.is_empty() {
            match project_model::classify_external_root_in_scope(
                source_dir,
                project.source_exclusions(),
            ) {
                Ok(_) => {
                    if no_externals {
                        if raw_targets.is_empty() && !only_externals {
                            return Err(Box::new(AnalyzeArgError(format!(
                                "source directory {} is an external data processor/report, which conflicts with --no-externals",
                                source_dir.display(),
                            ))));
                        }
                    } else {
                        proj_config.extra_external = Some(source_dir.to_path_buf());
                        *project =
                            project_model::Project::with_config(project_root, proj_config.clone())?;
                    }
                }
                Err(problem) => {
                    if raw_targets.is_empty() && !only_externals {
                        return Err(Box::new(AnalyzeArgError(source_dir_conflict_error(
                            source_dir,
                            discovered_config_path,
                            project_root,
                            proj_config,
                            &source_roots,
                            problem,
                        ))));
                    }
                }
            }
        }
    }

    let source_roots = project.source_roots();
    let pairs = resolve_root_pairs(&source_roots);
    if only_externals {
        if project.external_roots_with_kind().is_empty() {
            project.warn_about_external_discovery_rejections();
            let summary = project.external_discovery_summary();
            let rejected_detail = if summary.rejected_count > 0 {
                let items: Vec<String> = summary
                    .examples
                    .iter()
                    .map(|r| format!("{} ({})", r.relative_path.display(), r.reason.code()))
                    .collect();
                format!(" Auto-discovered candidates rejected: {}.", items.join(", "))
            } else {
                String::new()
            };
            return Err(Box::new(AnalyzeArgError(format!(
                "--only-externals: no active external data processors or reports found.{rejected_detail} \
                 Declare them with --external NAME=PATH or [source].externals."
            ))));
        }
        return Ok(Some(TargetFilter::OnlyExternals));
    }
    if !raw_targets.is_empty() {
        let walked_exclusions = project.source_exclusions().respelled_under(&source_roots);
        let mut resolved_targets = Vec::with_capacity(raw_targets.len());
        for raw in raw_targets {
            if raw.as_os_str().is_empty() {
                return Err(Box::new(AnalyzeArgError(
                    "--target: path must not be empty".to_string(),
                )));
            }
            let joined = if raw.is_absolute() { raw.clone() } else { source_dir.join(raw) };
            let resolved_target = stdx::path_exclusion::resolve(&joined)
                .map_err(|e| AnalyzeArgError(format!("--target {}: {e}", raw.display())))?;
            if !resolved_target.is_dir()
                && !(resolved_target.is_file()
                    && project_model::is_bsl_source_path(&resolved_target))
            {
                return Err(Box::new(AnalyzeArgError(format!(
                    "--target {}: expected a directory or BSL source file",
                    raw.display()
                ))));
            }
            let walk_entries = walk_entries_for_resolved(&resolved_target, &pairs);
            if is_target_excluded(&resolved_target, &walk_entries, &walked_exclusions) {
                return Err(Box::new(AnalyzeArgError(format!(
                    "--target {}: path is excluded by [source].exclude / [source].exclude_globs",
                    raw.display()
                ))));
            }
            if walk_entries.is_empty() {
                return Err(Box::new(AnalyzeArgError(format!(
                    "--target {}: path is outside the project's source roots ([{}]). \
                     Declare external objects with --external NAME=PATH or [source].externals.",
                    raw.display(),
                    format_roots(&source_roots),
                ))));
            }
            resolved_targets.push(resolved_target);
        }
        return Ok(Some(TargetFilter::Paths(build_path_target_filter(&resolved_targets, &pairs))));
    }

    if discovered_with_declared_root {
        let entries = walk_entries_for_resolved(&resolved_source_dir, &pairs);
        if entries.is_empty() {
            return Err(Box::new(AnalyzeArgError(format!(
                "source directory {} is excluded or outside the active source roots in {}",
                source_dir.display(),
                config_label(discovered_config_path, project_root),
            ))));
        }
        return Ok(Some(TargetFilter::Paths(build_path_target_filter(
            &[resolved_source_dir],
            &pairs,
        ))));
    }

    Ok(None)
}

pub(super) fn select_only_externals_files(
    project: &project_model::Project,
    source_roots: &[PathBuf],
    all_file_ids: &[(FileId, PathBuf)],
    file_root_indices: &[usize],
    scope: Option<&base_db::AnalysisScope>,
) -> Vec<(FileId, PathBuf)> {
    let external_resolved: rustc_hash::FxHashSet<PathBuf> = project
        .external_roots_with_kind()
        .into_iter()
        .filter_map(|(root, _)| stdx::path_exclusion::resolve_as_far_as_it_goes(&root))
        .collect();
    let mut resolved_roots: Vec<(PathBuf, usize, bool)> = Vec::with_capacity(source_roots.len());
    let mut external_root_indices: rustc_hash::FxHashSet<usize> = rustc_hash::FxHashSet::default();
    for (idx, root) in source_roots.iter().enumerate() {
        let Some(resolved) = stdx::path_exclusion::resolve_as_far_as_it_goes(root) else {
            continue;
        };
        let is_external = external_resolved.contains(&resolved);
        if is_external {
            external_root_indices.insert(idx);
        }
        let depth = resolved.components().count();
        resolved_roots.push((resolved, depth, is_external));
    }
    let owner_in_resolved = |candidate: &Path| -> Option<bool> {
        resolved_roots
            .iter()
            .filter(|(root, _, _)| stdx::path_exclusion::strip_within(candidate, root).is_some())
            .max_by_key(|(_, depth, is_external)| (*depth, *is_external))
            .map(|(_, _, is_external)| *is_external)
    };

    let mut filtered: Vec<(FileId, PathBuf)> = Vec::new();
    let mut seen_resolved: rustc_hash::FxHashMap<PathBuf, (usize, (bool, bool))> =
        rustc_hash::FxHashMap::default();
    for (entry, &root_idx) in all_file_ids.iter().zip(file_root_indices.iter()) {
        let resolved = stdx::path_exclusion::resolve(&entry.1).unwrap_or_else(|_| entry.1.clone());
        let from_external_root = external_root_indices.contains(&root_idx);
        let owner_is_external = owner_in_resolved(&resolved)
            .or_else(|| {
                entry.1.ancestors().skip(1).find_map(|ancestor| {
                    let resolved_ancestor = stdx::path_exclusion::resolve(ancestor).ok()?;
                    owner_in_resolved(&resolved_ancestor)
                })
            })
            .unwrap_or(from_external_root);
        if !owner_is_external {
            continue;
        }
        let rank = (scope.is_some_and(|s| s.is_file_in_scope(&entry.1)), from_external_root);
        match seen_resolved.entry(resolved) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                let idx = filtered.len();
                filtered.push(entry.clone());
                slot.insert((idx, rank));
            }
            std::collections::hash_map::Entry::Occupied(mut slot) => {
                let (idx, best_rank) = slot.get_mut();
                if rank > *best_rank {
                    filtered[*idx] = entry.clone();
                    *best_rank = rank;
                }
            }
        }
    }
    filtered
}
