use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    sync::{atomic::AtomicUsize, Arc},
};

use clap::ValueEnum;
use ide_db::metadata;

struct BatchVfs(std::cell::RefCell<vfs::Vfs>);

impl ide_host_core::VfsWrite for BatchVfs {
    fn with_write<R>(&self, f: impl FnOnce(&mut vfs::Vfs) -> R) -> R {
        f(&mut self.0.borrow_mut())
    }
}

#[derive(Debug, Clone, Default, ValueEnum)]
pub enum OutputFormat {
    #[default]
    Console,
    /// One JSON event per line. Finding coordinates are 0-based (lines and columns, columns
    /// in characters, range end exclusive); see docs/CI_REPORTERS.md.
    Jsonl,
}

struct FileTiming {
    path: PathBuf,
    duration: std::time::Duration,
}

struct ProfilingStats {
    diagnostic_name: String,
    total: std::time::Duration,
    count: usize,
    max: std::time::Duration,
    max_file: PathBuf,
}

impl ProfilingStats {
    fn from_timings(diagnostic_name: String, timings: Vec<FileTiming>) -> Option<Self> {
        if timings.is_empty() {
            return None;
        }

        let total: std::time::Duration = timings.iter().map(|t| t.duration).sum();
        let count = timings.len();
        let max_timing = timings.iter().max_by_key(|t| t.duration)?;

        Some(Self {
            diagnostic_name,
            total,
            count,
            max: max_timing.duration,
            max_file: max_timing.path.clone(),
        })
    }

    fn average(&self) -> std::time::Duration {
        if self.count == 0 {
            std::time::Duration::ZERO
        } else {
            self.total / self.count as u32
        }
    }

    fn print(&self) {
        println!();
        println!("=== Diagnostic Profiling: {} ===", self.diagnostic_name);
        println!("Files analyzed: {}", self.count);
        println!("Total time:     {:.3}ms", self.total.as_secs_f64() * 1000.0);
        println!("Average time:   {:.3}ms", self.average().as_secs_f64() * 1000.0);
        println!("Max time:       {:.3}ms", self.max.as_secs_f64() * 1000.0);
        println!("Max file:       {}", self.max_file.display());
    }
}

/// Source bytes one analysis chunk may hold beside its file cap. The chunk's
/// working set (syntax trees, lowered bodies, inference) scales with its bytes,
/// so this is what bounds the peak when a run of giant modules shares a chunk.
const CHUNK_BYTES: u64 = 32 << 20;

#[derive(Clone, Copy)]
enum FileErrorKind {
    Read,
    Analysis,
}

struct FileError {
    message: String,
    kind: FileErrorKind,
}

impl FileError {
    fn read(message: impl Into<String>) -> Self {
        Self { message: message.into(), kind: FileErrorKind::Read }
    }

    fn analysis(message: impl Into<String>) -> Self {
        Self { message: message.into(), kind: FileErrorKind::Analysis }
    }
}

/// Best-effort human-readable message from a caught panic payload.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "panic during analysis".to_string()
    }
}

/// CLI inputs selecting the analysis scope, applied in priority order:
/// `--diff-filter` JSON > `--git-diff <ref>` > `--changed-files` > `[analysis].diff_base`.
/// (`--git-diff` and `--changed-files` are mutually exclusive at the clap level:
/// two competing explicit sources are an input error, not a silent preference.)
struct ScopeCliArgs {
    incremental: bool,
    changed_files: Option<Vec<PathBuf>>,
    git_diff: Option<String>,
    diff_filter: Option<PathBuf>,
}

#[cfg(test)]
fn collect_bsl_files(source_roots: &[PathBuf]) -> Result<Vec<PathBuf>, walkdir::Error> {
    collect_bsl_files_in_scope(source_roots, &project_model::ExcludedPaths::default())
}

#[cfg(test)]
fn collect_bsl_files_in_scope(
    source_roots: &[PathBuf],
    exclusions: &project_model::ExcludedPaths,
) -> Result<Vec<PathBuf>, walkdir::Error> {
    Ok(collect_bsl_files_with_roots(source_roots, exclusions)?
        .into_iter()
        .map(|(_, path)| path)
        .collect())
}

/// The analysis file universe: every module body under the source roots paired with the
/// index of the root that yielded it; first spelling wins across overlapping roots.
/// A directory the project excluded is not entered, under whatever spelling the walk
/// reaches it, and a file an exclusion pattern matches is left out.
fn collect_bsl_files_with_roots(
    source_roots: &[PathBuf],
    exclusions: &project_model::ExcludedPaths,
) -> Result<Vec<(usize, PathBuf)>, walkdir::Error> {
    let exclusions = exclusions.respelled_under(source_roots);
    let colliding_edt =
        project_model::source_set::CollidingEdtFilter::new_in_scope(source_roots, &exclusions);
    let mut bsl_files = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (root_idx, root) in source_roots.iter().enumerate() {
        let mut resolved = project_model::ResolvedDirs::default();
        let walk =
            walkdir::WalkDir::new(root).follow_links(true).into_iter().filter_entry(|entry| {
                if entry.file_type().is_dir() || entry.depth() == 0 || entry.path_is_symlink() {
                    !exclusions.prunes_walked_dir(
                        entry.path(),
                        entry.path_is_symlink(),
                        &mut resolved,
                    )
                } else {
                    !exclusions.excludes_walked_file(entry.path(), &mut resolved)
                }
            });
        for entry in walk {
            let entry = entry?;
            if entry.file_type().is_file()
                && project_model::is_bsl_source_path(entry.path())
                && !colliding_edt.is_colliding_resolved(entry.path())
            {
                let path = entry.path().to_path_buf();
                if seen.insert(path.clone()) {
                    bsl_files.push((root_idx, path));
                }
            }
        }
    }
    Ok(bsl_files)
}

/// User-facing CLI error whose `Debug` delegates to `Display`, matching `SourceSetArgsError`,
/// so `main() -> Result` prints a readable sentence instead of a quoted/escaped `String`.
struct AnalyzeArgError(String);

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

enum TargetFilter {
    Paths(PathTargetFilter),
    OnlyExternals,
}

impl TargetFilter {
    fn narrows_project(&self, has_non_external_roots: bool) -> bool {
        match self {
            Self::Paths(filter) => filter.narrows_project,
            Self::OnlyExternals => has_non_external_roots,
        }
    }
}

/// Path-based filter selecting which files of the resolved project receive diagnostics
/// (`--target <PATH>` or `-s <subdir>` under a discovered config that declares a root).
/// Full project metadata and disk-backed files stay loaded so cross-module resolution works.
struct PathTargetFilter {
    /// `(root_idx, walked_prefix)` pairs matched only against files yielded by the same
    /// source root, so a `..`-escaped path from another root can never match by raw prefix.
    match_prefixes: Vec<(usize, PathBuf)>,
    /// True when at least one project source root is not fully covered by the selected
    /// targets, so the run cannot claim full-project coverage for baselines.
    narrows_project: bool,
}

impl PathTargetFilter {
    fn matches(&self, root_idx: usize, path: &Path) -> bool {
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
    for resolved_target in resolved_targets {
        for entry in walk_entries_for_resolved(resolved_target, root_pairs) {
            if !match_prefixes.contains(&entry) {
                match_prefixes.push(entry);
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
    PathTargetFilter { match_prefixes, narrows_project }
}

#[allow(clippy::too_many_arguments)]
fn resolve_target_filter(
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

#[allow(clippy::too_many_arguments)]
pub fn analyze(
    source_dir: PathBuf,
    workspace_dir: Option<PathBuf>,
    output_dir: Option<PathBuf>,
    config_path: Option<PathBuf>,
    reporters: Vec<String>,
    quiet: bool,
    incremental: bool,
    changed_files: Option<Vec<PathBuf>>,
    git_diff: Option<String>,
    workers: Option<usize>,
    format: OutputFormat,
    only_diagnostic: Option<String>,
    diff_filter_path: Option<PathBuf>,
    ignored_authors: Vec<String>,
    targets: Vec<PathBuf>,
    only_externals: bool,
    source_set: super::source_set::SourceSetArgs,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    analyze_salsa(
        source_dir,
        workspace_dir,
        output_dir,
        config_path,
        reporters,
        quiet,
        workers,
        format,
        only_diagnostic,
        ScopeCliArgs { incremental, changed_files, git_diff, diff_filter: diff_filter_path },
        ignored_authors,
        targets,
        only_externals,
        source_set,
        None,
    )
}

pub fn diagnostics_baseline(
    command: super::diagnostics_baseline::DiagnosticsBaselineCommand,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let args = command.common().clone();
    analyze_salsa(
        args.source_dir,
        None,
        None,
        args.config,
        Vec::new(),
        true,
        None,
        OutputFormat::Console,
        None,
        ScopeCliArgs { incremental: false, changed_files: None, git_diff: None, diff_filter: None },
        Vec::new(),
        Vec::new(),
        false,
        super::source_set::SourceSetArgs::default(),
        Some(command),
    )
}

/// The 1-based blame lines a diagnostic covers. Blame numbers lines as git does, by `\n`
/// alone, so `index` (of the blamed text) renumbers the diagnostic's LSP lines.
fn diagnostic_author_lines(
    index: &line_index::LineIndex,
    start_line: usize,
    end_line: usize,
    end_column: usize,
) -> (u32, u32) {
    let end_line = if end_line > start_line && end_column == 0 { end_line - 1 } else { end_line };
    (index.lf_line(start_line as u32) + 1, index.lf_line(end_line as u32) + 1)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CoverageProof {
    pub total: usize,
    pub analyzed: usize,
    pub failed: bool,
    pub incomplete: bool,
    pub unreadable: bool,
    pub cancelled: bool,
    pub truncated: bool,
    pub out_of_scope: bool,
    pub stale: bool,
    pub reload_incomplete: bool,
    pub selected_diagnostic: bool,
    pub author_filter: bool,
}

impl CoverageProof {
    pub fn require_full(&self) -> Result<(), String> {
        let full = self.analyzed == self.total
            && !self.failed
            && !self.incomplete
            && !self.unreadable
            && !self.cancelled
            && !self.truncated
            && !self.out_of_scope
            && !self.stale
            && !self.reload_incomplete
            && !self.selected_diagnostic
            && !self.author_filter;
        if full {
            Ok(())
        } else {
            Err(format!("full diagnostics coverage required: {self:?}"))
        }
    }
}

fn analysis_is_full(
    scope_active: bool,
    incremental: bool,
    selected_diagnostic: bool,
    author_filter: bool,
    has_errors: bool,
    has_incomplete_files: bool,
) -> bool {
    !scope_active
        && !incremental
        && !selected_diagnostic
        && !author_filter
        && !has_errors
        && !has_incomplete_files
}

/// Build the author filter from the CLI list (which replaces the config list,
/// mirroring how `--git-diff` overrides `[analysis].diff_base`). A configured
/// filter that cannot work — no repository, shallow clone, unborn HEAD — is a
/// hard error: silently reporting vendor findings would defeat the filter.
fn build_author_filter(
    source_dir: &Path,
    cli_authors: &[String],
    config_authors: &[String],
) -> Result<Option<Arc<vcs::AuthorFilter>>, Box<dyn Error + Send + Sync>> {
    let effective = if cli_authors.is_empty() { config_authors } else { cli_authors };
    if effective.is_empty() {
        return Ok(None);
    }
    let filter = vcs::AuthorFilter::new(source_dir, effective.to_vec())
        .map_err(|e| format!("author filter: {e}"))?;
    tracing::info!(
        authors = effective.len(),
        head = %filter.head_identity(),
        "author filter active"
    );
    Ok(Some(Arc::new(filter)))
}

/// Build the effective [`base_db::AnalysisScope`]. A configured-but-broken git
/// source (missing repo/ref) is a hard error: silently analyzing everything
/// would defeat the point of the filter in CI.
fn build_scope(
    source_dir: &Path,
    args: &ScopeCliArgs,
    config_diff_base: Option<&str>,
) -> Result<Option<Arc<base_db::AnalysisScope>>, Box<dyn Error + Send + Sync>> {
    use base_db::AnalysisScope;

    if let Some(path) = &args.diff_filter {
        let content = std::fs::read_to_string(path)?;
        let report: vcs::DiffReport = serde_json::from_str(&content)?;
        tracing::info!(
            path = %path.display(),
            files = report.files.len(),
            base = %report.base_ref,
            "analysis scope from external diff report"
        );
        return Ok(Some(Arc::new(AnalysisScope::from_relative_report(
            report.base_ref,
            report.files.into_iter().map(|(path, change)| (path, change.hunks)),
        ))));
    }

    if let Some(base) = &args.git_diff {
        return Ok(Some(Arc::new(scope_from_git(source_dir, base)?)));
    }

    if let Some(files) = &args.changed_files {
        // The scope matches by suffix, so a spelling the walk never produces matches
        // nothing. An absolute path written through a symlinked ancestor is one such
        // spelling (`/tmp` and `$TMPDIR` on macOS, a linked checkout in CI): the walk
        // reports the resolved path, and an incremental run would otherwise report
        // success over a file it never analyzed.
        //
        // The resolved spelling is ADDED, not substituted. Resolving in place anchors a
        // relative entry — the ordinary form, and what `git diff --name-only` prints — at
        // the process directory, which is not where the file being analyzed usually is;
        // that entry would then match nothing at all. Both spellings name the same file,
        // and the run counts walked files in scope rather than scope entries.
        let mut scope_paths = Vec::with_capacity(files.len());
        for path in files {
            scope_paths.push(path.clone());
            match path.canonicalize() {
                Ok(resolved) if resolved != *path => scope_paths.push(resolved),
                _ => {}
            }
        }
        return Ok(Some(Arc::new(AnalysisScope::from_whole_files("changed-files", scope_paths))));
    }

    if let Some(base) = config_diff_base {
        return Ok(Some(Arc::new(scope_from_git(source_dir, base)?)));
    }

    if args.incremental {
        tracing::warn!(
            "--incremental without --changed-files/--git-diff and no [analysis].diff_base: analyzing everything"
        );
    }

    Ok(None)
}

fn scope_from_git(
    source_dir: &Path,
    base: &str,
) -> Result<base_db::AnalysisScope, Box<dyn Error + Send + Sync>> {
    let diff = vcs::generate_workdir_diff_report(source_dir, base, true)
        .map_err(|e| format!("analysis scope from git ref '{base}' failed: {e}"))?;
    Ok(base_db::AnalysisScope::from_report(
        diff.report.base_ref,
        &diff.workdir,
        diff.report.files.into_iter().map(|(path, change)| (path, change.hunks)),
    ))
}

/// Default Rayon worker count when neither `--workers` nor `[analysis].workers` is set.
///
/// On Apple Silicon Macs, spawning Rayon workers across all P+E cores schedules large
/// straggler modules onto slower E-cores and inflates CPU time with little wall-time gain,
/// so default to the performance core count (`hw.perflevel0.logicalcpu`). Falls back to
/// Rayon's default (all logical CPUs) when the sysctl is unavailable (e.g. Intel Macs) or
/// on non-macOS platforms.
#[cfg(target_os = "macos")]
fn default_analysis_workers() -> Option<usize> {
    let mut count: u32 = 0;
    let mut size = std::mem::size_of::<u32>();
    // SAFETY: `hw.perflevel0.logicalcpu` is a standard Darwin sysctl returning a `u32`
    // performance-core count; `size` matches the destination buffer.
    let rc = unsafe {
        libc::sysctlbyname(
            c"hw.perflevel0.logicalcpu".as_ptr(),
            (&mut count as *mut u32).cast::<libc::c_void>(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && size == std::mem::size_of::<u32>() && count > 0).then_some(count as usize)
}

#[cfg(not(target_os = "macos"))]
fn default_analysis_workers() -> Option<usize> {
    None
}

fn rayon_env_workers() -> Option<usize> {
    std::env::var("RAYON_NUM_THREADS").ok()?.parse::<usize>().ok().filter(|w| *w > 0)
}

fn resolve_analysis_workers(
    cli_workers: Option<usize>,
    config_workers: Option<usize>,
    env_workers: Option<usize>,
    platform_default: Option<usize>,
) -> Option<usize> {
    cli_workers.filter(|w| *w > 0).or_else(|| config_workers.filter(|w| *w > 0)).or_else(|| {
        if env_workers.is_some() {
            None
        } else {
            platform_default.filter(|w| *w > 0)
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn analyze_salsa(
    source_dir: PathBuf,
    workspace_dir: Option<PathBuf>,
    output_dir: Option<PathBuf>,
    config_path: Option<PathBuf>,
    reporters: Vec<String>,
    quiet: bool,
    workers: Option<usize>,
    format: OutputFormat,
    only_diagnostic: Option<String>,
    scope_args: ScopeCliArgs,
    ignored_authors: Vec<String>,
    targets: Vec<PathBuf>,
    only_externals: bool,
    source_set: super::source_set::SourceSetArgs,
    baseline_command: Option<super::diagnostics_baseline::DiagnosticsBaselineCommand>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    use std::{
        panic::{catch_unwind, AssertUnwindSafe},
        sync::atomic::Ordering,
        time::Instant,
    };

    use base_db::SourceDatabase;
    use ide::jsonl::FileMetrics;
    use ide::{DiagnosticsConfig, DiagnosticsContext, RootDatabaseImpl};
    use ide_db::AnalysisProvider;
    use indicatif::{ProgressBar, ProgressStyle};
    use rayon::prelude::*;
    use vfs::FileId;

    use bsl_analyzer::reporters::{
        AnalysisResults, FailedFile, FailedFileKind, FileAnalysis, ReporterRegistry,
    };

    let _span = tracing::info_span!("cli_analyze").entered();

    let profiling_enabled = only_diagnostic.is_some();
    let jsonl = matches!(format, OutputFormat::Jsonl);

    tracing::info!("Analyzing project: {:?}", source_dir);
    tracing::info!("Reporters: {:?}", reporters);
    tracing::info!("Quiet mode: {}", quiet);
    if let Some(ref diag) = only_diagnostic {
        tracing::info!("Profiling diagnostic: {}", diag);
    }

    let start = Instant::now();
    let slab_verify = std::env::var("BSL_SLAB_VERIFY").is_ok_and(|v| v == "1");

    // Absolute walk paths are required for scope matching: a native git scope
    // keys files by absolute path, so a relative `-s .` would match nothing.
    let source_dir = source_dir
        .canonicalize()
        .map_err(|e| format!("source directory {}: {e}", source_dir.display()))?;

    let workspace_dir = workspace_dir.unwrap_or_else(|| source_dir.clone());
    let output_dir = output_dir.unwrap_or_else(|| PathBuf::from("."));

    tracing::info!("Loading project configuration");
    let (mut proj_config, discovered_config_path) = if let Some(ref cfg) = config_path {
        (project_model::ProjectConfig::load_from_file(cfg)?, None)
    } else {
        // `--source-dir` usually points at the configuration root inside a project
        // while the config sits at the project root; `load` looks in one directory
        // only and would silently run on defaults here.
        match project_model::ProjectConfig::discover(&source_dir)? {
            Some((config, path)) => {
                tracing::info!(path = %path.display(), "Using project configuration");
                (config, Some(path))
            }
            None => {
                tracing::info!("No project configuration found, using defaults");
                (project_model::ProjectConfig::default(), None)
            }
        }
    };

    // Configure the global rayon pool before any rayon use (metadata bootstrap and the
    // per-chunk `par_iter` both draw from it): its workers analyse the files, so they
    // get the same stack as the thread `run` executes on, and `--workers` /
    // `[analysis].workers` / `RAYON_NUM_THREADS` / platform default sizes it.
    let mut pool = rayon::ThreadPoolBuilder::new().stack_size(crate::ANALYSIS_STACK_BYTES);
    if let Some(w) = resolve_analysis_workers(
        workers,
        proj_config.analysis.workers,
        rayon_env_workers(),
        default_analysis_workers(),
    ) {
        pool = pool.num_threads(w);
    }
    if let Err(e) = pool.build_global() {
        return Err(format!("failed to configure the analysis thread pool: {e}").into());
    }

    // A discovered config's relative paths mean "relative to the config file", wherever `-s` points.
    let project_root = discovered_config_path
        .as_deref()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| source_dir.clone());

    // Record whether the discovered config file itself declared a base root BEFORE
    // applying CLI overrides, so an explicit `--configuration-root` on top of an empty
    // parent `bsl-analyzer.toml` does not implicitly narrow away CLI `--external`/`--extension`
    // roots outside `-s`.
    let discovered_with_declared_root = project_root != source_dir
        && (proj_config.configuration_root.is_some()
            || proj_config.configuration_dependency.is_some());

    // Applied before anything reads the config: `resolve_configuration_path` and
    // database setup below run on this value, and the path the first produces
    // becomes the interned configuration input the diagnostics resolve through.
    super::source_set::rebase_override(
        source_set.resolve(&source_dir)?,
        &source_dir,
        &project_root,
    )?
    .apply_to(&mut proj_config);
    if project_root != source_dir
        && proj_config.configuration_root.is_none()
        && proj_config.configuration_dependency.is_none()
    {
        // Without a declared root the project would search from the config's directory
        // and could adopt a configuration that is not under `-s`. One sitting in `-s`
        // is declared as the root. One nested under `-s` is the same two-level search
        // the model used to run from `-s`; only when that search finds nothing is `-s`
        // anchored, so a configuration beside it is not substituted and the walk does
        // not widen to all of `-s`.
        // A root is a string in the config; a directory whose name is not UTF-8 is
        // anchored by its path instead, since a lossy spelling names another directory.
        let declare_root =
            |config: &mut project_model::ProjectConfig, dir: &Path, relative: &Path| {
                match super::source_set::slash_path(relative) {
                    Some(root) => config.configuration_root = Some(root),
                    None => config.source_anchor = Some(dir.to_path_buf()),
                }
            };
        if let Ok(relative) = source_dir.strip_prefix(&project_root) {
            if super::source_set::directory_has_configuration_xml(&source_dir) {
                declare_root(&mut proj_config, &source_dir, relative);
            } else if let Some(found) =
                proj_config.main_configuration_from(&source_dir, &project_root)?
            {
                if let Ok(nested) = found.strip_prefix(&project_root) {
                    declare_root(&mut proj_config, &found, nested);
                }
            } else {
                // An extension under `-s` must still be named: anchoring `-s`
                // itself would hide it, because `-s` holds no Configuration.xml.
                proj_config.anchored_extension =
                    proj_config.extension_from(&source_dir, &project_root)?;
                proj_config.source_anchor = Some(source_dir.clone());
            }
        }
    }

    // Scope the file walk to the configuration source root (+ extension/external roots)
    // instead of the raw `-s` dir, so vendored/build copies such as `.build/vendor` are
    // not analyzed as a duplicate configuration. Built and validated before walking files
    // and loading metadata so a conflicting `-s` or mistyped `--target` fails fast.
    let mut project = project_model::Project::with_config(&project_root, proj_config.clone())?;
    let target_filter = resolve_target_filter(
        &source_dir,
        &project_root,
        &discovered_config_path,
        discovered_with_declared_root,
        source_set.no_externals,
        &targets,
        only_externals,
        &mut proj_config,
        &mut project,
    )?;

    bsl_analyzer::help_bootstrap::bootstrap_for_config(&proj_config, &project_root);

    let scope = build_scope(&source_dir, &scope_args, proj_config.analysis.diff_base.as_deref())?;
    let author_filter =
        build_author_filter(&source_dir, &ignored_authors, &proj_config.analysis.ignored_authors)?;

    let configuration_path = proj_config.resolve_configuration_path(&project_root)?;

    project.warn_about_external_discovery_rejections();
    if baseline_command.is_some() && project.diagnostics_baseline()?.is_none() {
        return Err("[diagnostics.baseline].path is not configured".into());
    }
    if let Some(command) = &baseline_command {
        command.preflight(&project)?;
    }
    // Validate and retain one immutable snapshot before JSONL can emit its start event.
    // A malformed configured file therefore fails the run without a partial report.
    let loaded_baseline = if baseline_command.is_none() {
        let snapshot =
            ide_host_core::diagnostics_baseline::DiagnosticsBaselineSnapshot::load(&project);
        if let ide_host_core::diagnostics_baseline::DiagnosticsBaselineSnapshot::Error {
            detail,
            ..
        } = &snapshot
        {
            return Err(detail.clone().into());
        }
        Some(snapshot)
    } else {
        None
    };
    // Deliberately not gated on `--quiet`: this explains why the findings that
    // follow are wrong, and suppressing it leaves the run looking merely broken.
    for notice in [
        project.standalone_extension_notice(),
        project.standalone_external_notice(),
        project.legacy_extension_scope_warning(),
    ]
    .into_iter()
    .flatten()
    {
        eprintln!("warning: {notice}");
    }
    let source_roots = project.source_roots();

    tracing::info!("Creating database");
    let mut db = RootDatabaseImpl::default();
    ide_host_core::apply_project_to_db(&mut db, &project);

    // Register the base + extension configuration roots (with their dependency
    // topology) so per-file resolution — and the `&ИзменениеИКонтроль` effective
    // merge (`effective_target` → `pair_base_module_path`) — can pair an extension
    // module to its base. Mirrors the LSP workspace loader; without this
    // `all_config_paths` is empty and extension merging silently never activates.
    let workspace_configs = ide_db::metadata::WorkspaceConfigsSnapshot::from_project(&project);
    let has_non_external_roots =
        workspace_configs.has_base() || !project.extension_paths().is_empty();
    db.set_workspace_configs_snapshot(workspace_configs);

    tracing::info!("Finding BSL files in {:?}", source_roots);
    let bsl_files = collect_bsl_files_with_roots(&source_roots, project.source_exclusions())?;

    tracing::info!(
        "Found {} BSL files across {} source root(s)",
        bsl_files.len(),
        source_roots.len()
    );

    tracing::info!("Loading files into database");
    let mut all_file_ids: Vec<(FileId, PathBuf)> = Vec::with_capacity(bsl_files.len());
    let mut file_root_indices: Vec<usize> = Vec::with_capacity(bsl_files.len());
    let vfs = BatchVfs(std::cell::RefCell::new(vfs::Vfs::default()));

    for (root_idx, path) in &bsl_files {
        let file_id = vfs.0.borrow_mut().alloc_file_id(vfs::VfsPath::from(path.clone()));
        all_file_ids.push((file_id, path.clone()));
        file_root_indices.push(*root_idx);
    }

    let narrowed_by_target =
        target_filter.as_ref().is_some_and(|filter| filter.narrows_project(has_non_external_roots));
    let mut file_ids: Vec<(FileId, PathBuf)> = match target_filter.as_ref() {
        Some(TargetFilter::Paths(filter)) => {
            let filtered: Vec<_> = all_file_ids
                .iter()
                .zip(file_root_indices.iter())
                .filter(|((_, path), &root_idx)| filter.matches(root_idx, path))
                .map(|(entry, _)| entry.clone())
                .collect();
            if narrowed_by_target {
                tracing::info!("Target scope: {} of {} files", filtered.len(), all_file_ids.len());
                if !quiet && !jsonl {
                    println!("Target scope: {} of {} files", filtered.len(), all_file_ids.len());
                }
            }
            filtered
        }
        Some(TargetFilter::OnlyExternals) => {
            let external_resolved: rustc_hash::FxHashSet<PathBuf> = project
                .external_roots_with_kind()
                .into_iter()
                .filter_map(|(root, _)| stdx::path_exclusion::resolve_as_far_as_it_goes(&root))
                .collect();
            let mut resolved_roots: Vec<(PathBuf, usize, bool)> =
                Vec::with_capacity(source_roots.len());
            let mut external_root_indices: rustc_hash::FxHashSet<usize> =
                rustc_hash::FxHashSet::default();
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
                    .filter(|(root, _, _)| {
                        stdx::path_exclusion::strip_within(candidate, root).is_some()
                    })
                    .max_by_key(|(_, depth, is_external)| (*depth, *is_external))
                    .map(|(_, _, is_external)| *is_external)
            };

            let mut filtered: Vec<(FileId, PathBuf)> = Vec::new();
            let mut seen_resolved: rustc_hash::FxHashMap<PathBuf, (usize, (bool, bool))> =
                rustc_hash::FxHashMap::default();
            for (entry, &root_idx) in all_file_ids.iter().zip(file_root_indices.iter()) {
                let resolved =
                    stdx::path_exclusion::resolve(&entry.1).unwrap_or_else(|_| entry.1.clone());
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
                let rank = (
                    scope.as_ref().is_some_and(|s| s.is_file_in_scope(&entry.1)),
                    from_external_root,
                );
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
            if narrowed_by_target {
                tracing::info!("Target scope: {} of {} files", filtered.len(), all_file_ids.len());
                if !quiet && !jsonl {
                    println!("Target scope: {} of {} files", filtered.len(), all_file_ids.len());
                }
            }
            filtered
        }
        None => all_file_ids.clone(),
    };

    if let Some(ref scope) = scope {
        let before = file_ids.len();
        file_ids.retain(|(_, path)| scope.is_file_in_scope(path));
        tracing::info!(
            "Analysis scope (base '{}'): {} of {} files",
            scope.base_ref(),
            file_ids.len(),
            before
        );
        if !quiet && !jsonl {
            println!(
                "Analysis scope (base '{}'): {} of {} files",
                scope.base_ref(),
                file_ids.len(),
                before
            );
        }
    }

    let source_root_id = base_db::SourceRootId(0);
    db.set_source_root(source_root_id, ide_host_core::build_source_root(&[]));

    // Disk-backed: record each file's content revision and drop the text (re-read on
    // demand by `file_text_query` under the salsa LRU, verified against the revision),
    // via the shared resident-load primitive. An unreadable file is registered as an
    // unreadable input and its error is carried on that file's own event, so the rest of
    // the project is still analyzed instead of aborting the run.
    let unreadable =
        ide_host_core::register_files_disk_backed(&mut db, source_root_id, &all_file_ids);
    let protected_binary_modules: std::collections::HashSet<PathBuf> = all_file_ids
        .iter()
        .filter(|(file_id, _)| db.file_is_protected(*file_id))
        .map(|(_, path)| path.clone())
        .collect();
    let mut unreadable_errors = std::collections::HashMap::new();
    for (path, error) in unreadable {
        if protected_binary_modules.contains(&path) {
            tracing::debug!(path = %path.display(), "skipping password-protected binary BSL module");
            continue;
        }
        let message = format!("failed to read BSL file {}: {error}", path.display());
        unreadable_errors.insert(path, message);
    }
    let (all_file_ids, file_ids) = if protected_binary_modules.is_empty() {
        (all_file_ids, file_ids)
    } else {
        let keep = |(_, path): &(FileId, PathBuf)| !protected_binary_modules.contains(path);
        (
            all_file_ids.into_iter().filter(keep).collect(),
            file_ids.into_iter().filter(keep).collect(),
        )
    };
    for (_, path) in &file_ids {
        if let Some(message) = unreadable_errors.get(path) {
            eprintln!("warning: {message}");
        }
    }
    // Owner headers and semantic dependency bodies must use the subjects' FileId space.
    ide_host_core::bootstrap_metadata_substrate(&mut db, &vfs);
    let file_set_arc = {
        use base_db::SourceDatabase;

        Arc::new(db.source_root_input(source_root_id).root(&db).file_set().clone())
    };
    ide::warm_batch_config_roots(&db, &file_ids);

    tracing::info!(
        "Files loaded, starting parallel diagnostics (threads: {})",
        rayon::current_num_threads()
    );

    let progress = if !quiet && !jsonl {
        let pb = ProgressBar::new(file_ids.len() as u64);
        pb.set_style(
            ProgressStyle::default_bar()
                .template("[{elapsed_precise}] [{bar:40.cyan/blue}] {pos}/{len} ({percent}%) {msg}")
                .unwrap()
                .progress_chars("#>-"),
        );
        Some(pb)
    } else {
        None
    };

    let diagnostics = project.diagnostics_rules_json();
    let mut config = DiagnosticsConfig::from_project_file(
        &diagnostics,
        proj_config.output.resolve_locale().unwrap_or_default(),
        proj_config.config_file_path(),
    );

    if let Some(ref diag_name) = only_diagnostic {
        if let Err(message) = config.apply_cli_filters(std::slice::from_ref(diag_name), &[]) {
            eprintln!("Error: {message}");
            // Argument misuse is not an analysis failure, and the runtime's Debug print of a
            // returned error would mangle the multi-line hint.
            std::process::exit(2);
        }
    }

    config.scope = scope.clone();
    // The baseline numbers repeated findings over the whole file, so under a scope it is
    // handed every finding and the scope's lines are cut after the classification.
    config.defer_scope_line_gate = scope.is_some()
        && loaded_baseline.as_ref().is_some_and(|snapshot| snapshot.affects_diagnostics());
    // No reporter of this run shows a fix.
    config.quick_fixes = false;

    tracing::info!(
        disabled = config.disabled.len(),
        only_enabled = ?config.only_enabled.as_ref().map(|v| v.len()),
        params = config.parameters.len(),
        locale = ?config.locale,
        "Loaded DiagnosticsConfig"
    );
    let config = Arc::new(config);
    let processed = Arc::new(AtomicUsize::new(0));
    // Author-filter accounting. Blame errors other than the tolerated
    // not-in-HEAD class are fatal for the run (a partially filtered report is
    // worse than a failed one), but rayon workers cannot abort the pool —
    // the first error is parked here and re-raised after the chunk loop.
    let author_seen = AtomicUsize::new(0);
    let author_dropped = AtomicUsize::new(0);
    let author_blame_us = std::sync::atomic::AtomicU64::new(0);
    let author_fatal: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
    let progress_arc = Arc::new(progress);
    let workspace_dir_arc = Arc::new(workspace_dir.clone());
    // Process in chunks, trimming salsa's LRU caches and the parser's green-node
    // cache between chunks. A single-revision batch never trips salsa's automatic
    // (revision-boundary) eviction, so without this every file's heavy memos
    // (parse/HIR/inference) stay resident at once. Each query is trimmed only to
    // its own `lru` cap, so the durable cross-module currency (method return
    // types, generously capped) is largely retained while the heavy per-file
    // memos fall out once their chunk is done.
    // Chunk size is the peak-memory <-> wall-time knob (the in-chunk working set
    // is the peak, bounded only by this). On ERP 500 trims peak RSS ~25% vs 1000
    // (~6.0 GB vs ~8.1 GB) for ~+5% wall, so it is the default; override via
    // `BSL_SALSA_CHUNK` (larger = faster + more RSS, smaller = leaner + slower).
    // The count cap alone leaves the peak to chance: the working set scales with
    // the chunk's source bytes, and 500 files of a large configuration run from
    // under a megabyte to over a hundred, so a byte cap closes the chunks that a
    // run of giant modules would otherwise fill.
    let chunk_size = std::env::var("BSL_SALSA_CHUNK")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(500);
    let chunks = stdx::batch::chunks_by_budget(
        &file_ids,
        |(_, path)| std::fs::metadata(path).map(|m| m.len()).unwrap_or(0),
        stdx::batch::BatchBudget::files(chunk_size).with_bytes(CHUNK_BYTES),
    );
    // Only read complexity into the JSONL `metrics` field when BOTH complexity
    // diagnostics are enabled: then both queries are warm during the chunk and
    // reading them is a salsa cache hit (free). Requiring both (not either) is
    // deliberate — `module_cyclomatic_query` builds CFGs, so if only the
    // cognitive diagnostic ran the cyclomatic read would be a cold recompute.
    // When either is off (e.g. `--only-diagnostic`, or disabled in config) the
    // whole metrics block is skipped, keeping the run cost flat.
    let emit_metrics = jsonl
        && !config.is_disabled(ide::DiagnosticCode::CognitiveComplexity)
        && !config.is_disabled(ide::DiagnosticCode::CyclomaticComplexity);

    // The last member is the deferred scope's verdict per finding of the file, index-aligned
    // with its diagnostics; present only when the line gate was deferred.
    type FileResult = (
        Option<FileAnalysis>,
        Option<FileTiming>,
        Option<FileMetrics>,
        Option<FileError>,
        Option<Vec<bool>>,
        Option<ide::DiagnosticsCompleteness>,
    );
    let mut results: Vec<FileResult> = Vec::with_capacity(file_ids.len());
    let report_mem = std::env::var_os("BSL_MEM_REPORT").is_some();
    let chunk_profile = std::env::var_os("BSL_CHUNK_PROFILE").is_some();
    // For modules with >= N methods, warm body inference in parallel before
    // computing diagnostics, so a giant module does not stall its chunk
    // single-threaded. On by default: union ordering is deterministic, so the
    // output is identical, wall drops ~24% on large configs and peak RSS is
    // unchanged. `BSL_PRIME_GIANTS=<N>` overrides the threshold, `0` disables.
    let prime_giants: Option<usize> = match std::env::var("BSL_PRIME_GIANTS") {
        Ok(value) => value.parse::<usize>().ok().filter(|n| *n > 0),
        Err(_) => Some(700),
    };
    let num_chunks = chunks.len();

    // Form modules check method use against the handler names other modules bind by
    // string - a fold over every file of the source root. Built inside a chunk, that
    // fold runs on one worker while the chunk's form modules wait for it; built here,
    // its per-file work spreads over the pool. The candidates' trees fit the interactive
    // parse window, so only a deep trim drops them before the first chunk grows its own
    // working set.
    let has_form_target = file_ids.iter().any(|(_, path)| {
        metadata::get_module_type_from_uri(&path.to_string_lossy())
            == Some(bsl_metadata::ModuleType::FormModule)
    });
    let has_common_module_target = file_ids.iter().any(|(_, path)| {
        metadata::get_module_type_from_uri(&path.to_string_lossy())
            == Some(bsl_metadata::ModuleType::CommonModule)
    });
    let prime_bindings =
        has_form_target && config.any_enabled(ide::FOREIGN_HANDLER_BINDINGS_READERS);
    let prime_notify_module_names =
        has_common_module_target && config.any_enabled(&[ide::DiagnosticCode::UnusedParameters]);
    // A panic here (a file changed under the run) resurfaces in the chunk, where the
    // asking file's own boundary reports it, as it would without the warm-up.
    if !file_ids.is_empty()
        && (prime_bindings || prime_notify_module_names)
        && catch_unwind(AssertUnwindSafe(|| {
            if prime_bindings {
                db.prime_foreign_handler_bindings(source_root_id);
            }
            if prime_notify_module_names {
                db.prime_notify_module_names(source_root_id);
            }
        }))
        .is_ok()
    {
        db.enforce_lru_deep();
        syntax::clear_shared_node_cache();
        rayon::broadcast(|_| syntax::clear_shared_node_cache());
        profile::purge_allocator();
    }

    // The JSONL contract opens with a `start` event before any analysis. Salsa
    // emits the `file`/`done` events as a batch once the chunked run finishes
    // (it collects and evicts per chunk rather than emitting live), so only the
    // opener is hoisted here; content and ordering still mirror the JSONL contract.
    if jsonl {
        use ide::jsonl::StartEvent;

        println!("{}", serde_json::to_string(&StartEvent::new(file_ids.len()))?);
    }

    for (chunk_idx, &chunk) in chunks.iter().enumerate() {
        // Per-chunk timing to separate the parallel phase from the serial tail
        // (the slowest single file's straggler wait) and the single-threaded
        // `enforce_lru` trim — the two work-starvation sources between chunks.
        let max_file_us = std::sync::atomic::AtomicU64::new(0);
        let par_start = std::time::Instant::now();
        let mut chunk_results: Vec<FileResult> = {
            let config_path_input = configuration_path
                .as_ref()
                .map(|path| metadata::intern_configuration_path(&db, &path.to_string_lossy(), 0));
            chunk
                .par_iter()
                .map_with(db.clone(), |db_snapshot, (file_id, path)| {
                    if let Some(error) = unreadable_errors.get(path) {
                        let count = processed.fetch_add(1, Ordering::Relaxed) + 1;
                        if let Some(ref pb) = &*progress_arc {
                            pb.set_position(count as u64);
                            pb.set_message(format!(
                                "{:.0} files/sec",
                                count as f64 / start.elapsed().as_secs_f64()
                            ));
                        }
                        return (
                            None,
                            None,
                            None,
                            Some(FileError::read(error.clone())),
                            None,
                            None,
                        );
                    }
                    if let Some(min) = prime_giants {
                        db_snapshot.prime_module_inference(*file_id, min);
                    }
                    let provider = ide_db::SalsaProvider::with_file_set(
                        db_snapshot,
                        config_path_input,
                        Some(&file_set_arc),
                    );
                    let ctx = DiagnosticsContext::new(&config, *file_id, &provider);

                    let file_start = std::time::Instant::now();
                    // Standalone pass, then the `&ИзменениеИКонтроль` effective merge — both
                    // reuse the run-global `config_path_input` + `file_set` so the effective
                    // pass resolves metadata/cross-module context exactly as the standalone one.
                    let diagnostics = match catch_unwind(AssertUnwindSafe(|| {
                        let standalone = ide::compute_diagnostics(&ctx);
                        // Under `BSL_SLAB_VERIFY=1` the memoised assembly is run
                        // as well, so that its self-check covers every module of
                        // the configuration; the batch answer stays the standalone one.
                        if slab_verify {
                            let _ = ide::file_diagnostics(db_snapshot, *file_id, &config);
                        }
                        ide::apply_extension_merge(
                            db_snapshot,
                            *file_id,
                            &config,
                            config_path_input,
                            Some(&file_set_arc),
                            standalone,
                        )
                    })) {
                        Ok(diags) => diags,
                        Err(e) => {
                            let message = panic_message(e.as_ref());
                            tracing::error!("Panic analyzing {:?}: {}", path, message);
                            return (
                                None,
                                None,
                                None,
                                Some(FileError::analysis(message)),
                                None,
                                None,
                            );
                        }
                    };

                    let completeness =
                        ide::diagnostics_completeness(db_snapshot, *file_id, &config);

                    // Read the already-memoised complexity for the JSONL `metrics`
                    // field: when the complexity diagnostics are enabled they have
                    // just run, so these queries are warm here (a salsa cache hit).
                    // Computed before the per-chunk LRU eviction, since at the
                    // output stage the memos are gone. `emit_metrics` is false for
                    // non-JSONL output and when complexity is off, so neither the
                    // reporter path nor a filtered profiling run pays anything.
                    // Wrapped in its own panic boundary (like the diagnostics pass)
                    // so a query panic drops only this file's metrics, not the chunk.
                    let metrics = if emit_metrics {
                        catch_unwind(AssertUnwindSafe(|| {
                            let hir = provider.module_hir_metrics(*file_id);
                            let cyclomatic = provider.module_cyclomatic(*file_id);
                            FileMetrics {
                                functions: hir.len(),
                                complexity: cyclomatic.total(),
                                cognitive_complexity: hir.total_cognitive(),
                            }
                        }))
                        .ok()
                    } else {
                        None
                    };
                    let elapsed = file_start.elapsed();
                    max_file_us.fetch_max(elapsed.as_micros() as u64, Ordering::Relaxed);

                    let timing = if profiling_enabled {
                        Some(FileTiming { path: path.clone(), duration: elapsed })
                    } else {
                        None
                    };

                    let count = processed.fetch_add(1, Ordering::Relaxed) + 1;
                    if let Some(ref pb) = &*progress_arc {
                        pb.set_position(count as u64);
                        pb.set_message(format!(
                            "{:.0} files/sec",
                            count as f64 / start.elapsed().as_secs_f64()
                        ));
                    }

                    let (file_analysis, scope_mask) = if !diagnostics.is_empty() {
                        let file_text = match fs::read_to_string(path) {
                            Ok(text) => text,
                            Err(e) => {
                                tracing::warn!(
                                    "Failed to read file {:?} for diagnostic conversion: {}",
                                    path,
                                    e
                                );
                                return (
                                    None,
                                    timing,
                                    metrics,
                                    Some(FileError::read(format!(
                                        "failed to read file for diagnostic conversion: {e}"
                                    ))),
                                    None,
                                    Some(completeness),
                                );
                            }
                        };

                        let file_line_index = line_index::LineIndex::new(&file_text);

                        let diagnostic_outputs: Vec<_> = diagnostics
                            .iter()
                            .map(|d| d.to_output_with_index(&file_text, &file_line_index))
                            .collect();
                        // Only marked here, not removed: the baseline numbers findings over
                        // the whole file, and the mask is applied after it has.
                        let scope_mask = config.defer_scope_line_gate.then(|| {
                            diagnostics
                                .iter()
                                .map(|diagnostic| {
                                    ide::diagnostic_in_scope(
                                        config.scope.as_deref(),
                                        Some(path),
                                        &file_line_index,
                                        diagnostic,
                                    )
                                })
                                .collect::<Vec<_>>()
                        });

                        if diagnostic_outputs.is_empty() {
                            (None, None)
                        } else {
                            // Capture the source line per finding while the text is
                            // still hot (this pass runs in parallel across files),
                            // so reporters that need a line-shift-stable fingerprint
                            // do not re-read the file or rescan its text per finding.
                            let source_lines: Vec<_> = file_text.lines().collect();
                            let line_snippets: Vec<String> = diagnostic_outputs
                                .iter()
                                .map(|d| {
                                    ide::diagnostics_baseline::diagnostic_line_snippet(
                                        &source_lines,
                                        &file_line_index,
                                        d.start_line,
                                    )
                                })
                                .collect();
                            // Counted here, over the FULL set: suppression by the
                            // baseline removes entries later, and a reporter counting
                            // afterwards would give an active finding the ordinal — and
                            // so the fingerprint — of a suppressed one. A baseline
                            // classification replaces them with its own numbers.
                            let mut seen: std::collections::HashMap<(&str, &str), u32> =
                                std::collections::HashMap::new();
                            let occurrences: Vec<u32> = diagnostic_outputs
                                .iter()
                                .zip(line_snippets.iter())
                                .map(|(diagnostic, snippet)| {
                                    let ordinal = seen
                                        .entry((diagnostic.code.as_str(), snippet.as_str()))
                                        .or_insert(0);
                                    let current = *ordinal;
                                    *ordinal += 1;
                                    current
                                })
                                .collect();
                            let analysis = FileAnalysis {
                                path: path.clone(),
                                relative_path: path
                                    .strip_prefix(&*workspace_dir_arc)
                                    .unwrap_or(path)
                                    .to_path_buf(),
                                diagnostics: diagnostic_outputs,
                                line_snippets,
                                occurrences,
                            };
                            (Some(analysis), scope_mask)
                        }
                    } else {
                        (None, None)
                    };

                    (file_analysis, timing, metrics, None, scope_mask, Some(completeness))
                })
                .collect()
        };
        let par_wall = par_start.elapsed();
        results.append(&mut chunk_results);

        // Snapshot the salsa memory map at its high-water mark: the final chunk's
        // memos are all still live here, before the trim below evicts them. Without
        // this the only report (post-loop) reflects the post-eviction trough, which
        // understates the working set by an order of magnitude.
        if report_mem && chunk_idx + 1 == num_chunks {
            bsl_analyzer::mem_report::print_salsa_memory_report(
                &mut db,
                "PEAK (last chunk, pre-eviction)",
            );
            bsl_analyzer::mem_report::print_salsa_event_report(
                &db,
                "PEAK (last chunk, pre-eviction)",
            );
            bsl_analyzer::mem_report::print_salsa_key_event_report(
                &db,
                "PEAK (last chunk, pre-eviction)",
            );
        }

        // `config_path_input` (which borrows `&db`) is now out of scope, so the
        // exclusive `&mut db` borrow is free: trim the salsa memos beyond their
        // caps, then release the parser's thread-local green-node caches (which
        // salsa does not own) on the driver and every rayon worker.
        let evict_start = std::time::Instant::now();
        db.enforce_lru();
        syntax::clear_shared_node_cache();
        rayon::broadcast(|_| syntax::clear_shared_node_cache());
        profile::purge_allocator();
        if chunk_profile {
            eprintln!(
                "chunk {:>3}/{}: files={} par={:.2}s straggler_max={:.2}s evict={:.2}s",
                chunk_idx + 1,
                num_chunks,
                chunk.len(),
                par_wall.as_secs_f64(),
                max_file_us.load(Ordering::Relaxed) as f64 / 1e6,
                evict_start.elapsed().as_secs_f64(),
            );
        }
    }

    if let Some(ref pb) = &*progress_arc {
        pb.finish_with_message("Analysis complete");
    }

    let elapsed = start.elapsed();
    if slab_verify {
        eprintln!("slab verify mismatches: {}", ide::slab_verify_mismatches());
    }

    if report_mem {
        bsl_analyzer::mem_report::print_salsa_memory_report(&mut db, "TROUGH (post-eviction)");
        bsl_analyzer::mem_report::print_salsa_event_report(&db, "TROUGH (post-eviction)");
        // No per-key report here: eviction runs no new queries, so the hot keys are
        // identical to PEAK's, and the per-key decode is meaningful only at the peak
        // working set. Keeping it at PEAK also keeps the decode inside the single
        // revision that executed the keys, without depending on eviction leaving the
        // revision untouched.
    }

    // Results are appended chunk-by-chunk in `file_ids` order, and rayon's
    // indexed `par_iter().collect()` preserves within-chunk order, so
    // `file_analyses[i]` / `metrics_list[i]` / `errors_list[i]` correspond to
    // `file_ids[i]` — the JSONL path relies on this alignment to pair each file
    // with its metrics and error.
    let mut file_analyses: Vec<Option<FileAnalysis>> = Vec::with_capacity(results.len());
    let mut all_timings: Vec<FileTiming> = Vec::new();
    let mut metrics_list: Vec<Option<FileMetrics>> = Vec::with_capacity(results.len());
    let mut errors_list: Vec<Option<FileError>> = Vec::with_capacity(results.len());
    let mut scope_masks: Vec<Option<Vec<bool>>> = Vec::with_capacity(results.len());
    let mut completeness_list = Vec::with_capacity(results.len());
    for ((analysis, timing, metrics, error, scope_mask, completeness), (_, path)) in
        results.into_iter().zip(&file_ids)
    {
        file_analyses.push(analysis);
        if let Some(timing) = timing {
            all_timings.push(timing);
        }
        metrics_list.push(metrics);
        errors_list
            .push(error.or_else(|| unreadable_errors.get(path).cloned().map(FileError::read)));
        scope_masks.push(scope_mask);
        completeness_list.push(completeness);
    }

    let incomplete_files: Vec<_> = file_ids
        .iter()
        .zip(&completeness_list)
        .filter_map(|((_, path), completeness)| {
            completeness
                .as_ref()
                .and_then(|completeness| completeness.incomplete_reason())
                .map(|reason| (path.display().to_string(), reason))
        })
        .collect();
    if !jsonl {
        for (path, reason) in &incomplete_files {
            eprintln!(
                "warning: diagnostics for {path} are incomplete ({reason:?}); findings may be partial"
            );
        }
    }

    let scope_active = scope.is_some() || narrowed_by_target;

    let baseline_summary = if baseline_command.is_none() {
        let presentation_filter = scope_args.incremental || only_diagnostic.is_some();
        let full = analysis_is_full(
            scope_active,
            scope_args.incremental,
            only_diagnostic.is_some(),
            author_filter.is_some(),
            errors_list.iter().any(Option::is_some),
            !incomplete_files.is_empty(),
        );
        let coverage = if full {
            ide::diagnostics_baseline::DiagnosticsBaselineCoverage::Full
        } else {
            let completed_files = if scope_active || author_filter.is_some() || presentation_filter
            {
                std::collections::BTreeSet::new()
            } else {
                file_ids
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| {
                        errors_list[*index].is_none()
                            && completeness_list[*index]
                                .as_ref()
                                .is_none_or(|result| result.incomplete_reason().is_none())
                    })
                    .filter_map(|(_, (_, path))| path.strip_prefix(&source_dir).ok())
                    .map(|path| path.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/"))
                    .collect()
            };
            ide::diagnostics_baseline::DiagnosticsBaselineCoverage::Partial { completed_files }
        };
        let all_project_files = file_ids
            .iter()
            .filter_map(|(_, path)| path.strip_prefix(&source_dir).ok())
            .map(|path| path.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/"))
            .collect();
        let can_prove_partition_completion =
            !scope_active && !presentation_filter && author_filter.is_none();
        Some(super::diagnostics_baseline::classify_files_with_loaded(
            &project,
            &mut file_analyses,
            coverage,
            can_prove_partition_completion.then_some(&all_project_files),
            loaded_baseline.as_ref().expect("normal analysis loads one baseline snapshot"),
            config.defer_scope_line_gate.then_some(scope_masks.as_slice()),
        )?)
    } else {
        None
    };

    // Baseline classification deliberately precedes the author presentation filter.
    // Blame is expensive already, so the extra file read keeps the hot diagnostics path
    // simple while preserving the same parallelism for projects that enable the filter.
    if let Some(filter) = author_filter.as_deref() {
        file_analyses
            .par_iter_mut()
            .zip(file_ids.par_iter())
            .zip(errors_list.par_iter_mut())
            .for_each(|((analysis, (_, path)), error_slot)| {
                let Some(file) = analysis.as_mut() else { return };
                let bytes = match fs::read(path) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        let message =
                            format!("author filter: cannot read {}: {error}", path.display());
                        *analysis = None;
                        *error_slot = Some(FileError::read(message.clone()));
                        let mut fatal = author_fatal.lock().unwrap();
                        if fatal.is_none() {
                            *fatal = Some(message);
                        }
                        return;
                    }
                };
                let blame_start = std::time::Instant::now();
                let keep = match filter.lines_kept_cached(path, &bytes) {
                    Ok(keep) => keep,
                    Err(error) => {
                        let message = format!("author filter: {error}");
                        *analysis = None;
                        *error_slot = Some(FileError::analysis(message.clone()));
                        let mut fatal = author_fatal.lock().unwrap();
                        if fatal.is_none() {
                            *fatal = Some(message);
                        }
                        return;
                    }
                };
                author_blame_us
                    .fetch_add(blame_start.elapsed().as_micros() as u64, Ordering::Relaxed);
                let before = file.diagnostics.len();
                let line_index = line_index::LineIndex::new(&String::from_utf8_lossy(&bytes));
                let kept: Vec<_> = file
                    .diagnostics
                    .iter()
                    .map(|diagnostic| {
                        let (start, end) = diagnostic_author_lines(
                            &line_index,
                            diagnostic.start_line,
                            diagnostic.end_line,
                            diagnostic.end_column,
                        );
                        keep.range_survives(start, end)
                    })
                    .collect();
                file.retain_findings(|index| kept[index]);
                author_seen.fetch_add(before, Ordering::Relaxed);
                author_dropped.fetch_add(before - file.diagnostics.len(), Ordering::Relaxed);
                if file.diagnostics.is_empty() {
                    *analysis = None;
                }
            });
    }

    // Both the fatal verdict and the counters are read AFTER the filter pass that
    // produces them; reading them earlier reports an empty run and turns a
    // fail-closed abort into a report with silently missing findings.
    //
    // A fatal blame error aborts the run, but only AFTER the JSONL stream is
    // closed properly (`file` events + `done`): consumers must never see a
    // start-only stream. Per-file errors are already recorded in the results.
    let author_fatal_msg = author_fatal.lock().unwrap().take();
    if author_filter.is_some() && author_fatal_msg.is_none() {
        let seen = author_seen.load(Ordering::Relaxed);
        let dropped = author_dropped.load(Ordering::Relaxed);
        let blame_secs = author_blame_us.load(Ordering::Relaxed) as f64 / 1e6;
        tracing::info!(seen, dropped, blame_secs, "author filter applied");
        if !quiet && !jsonl {
            println!(
                "Author filter: dropped {dropped} of {seen} finding(s) (blame {blame_secs:.1}s)"
            );
        }
    }

    let total_diagnostics: usize =
        file_analyses.iter().flatten().map(|f| f.diagnostics.len()).sum();

    // JSONL emits one `file` event per analyzed file (clean files included),
    // closed by `done`, mirroring the `--format jsonl` contract (the `start`
    // event was already emitted before analysis). `metrics` carries the real
    // cyclomatic/cognitive complexity; `error` is set for files whose analysis
    // panicked or whose text could not be read (so a crashed file is not
    // silently reported as clean), and those are tallied into `done`'s
    // `failed_files`.
    if jsonl {
        use ide::jsonl::{DoneEvent, FileEvent};

        let mut failed_files = 0;
        for (i, (_, path)) in file_ids.iter().enumerate() {
            let diagnostics =
                file_analyses[i].as_ref().map(|f| f.diagnostics.clone()).unwrap_or_default();
            let error = errors_list[i].as_ref().map(|error| error.message.clone());
            if error.is_some() {
                failed_files += 1;
            }
            let file_event = FileEvent::new(
                path.display().to_string(),
                diagnostics,
                metrics_list[i].clone(),
                error,
            )
            .with_completeness(completeness_list[i]);
            println!("{}", serde_json::to_string(&file_event)?);
        }

        let done_event =
            DoneEvent::new(elapsed.as_secs_f64(), file_ids.len(), total_diagnostics, failed_files)
                .with_incomplete_files(incomplete_files.len())
                .with_baseline(baseline_summary.clone().unwrap_or_else(
                    ide::diagnostics_baseline::DiagnosticsBaselineSummary::disabled,
                ));
        println!("{}", serde_json::to_string(&done_event)?);

        if let Some(message) = author_fatal_msg {
            return Err(message.into());
        }
        if !incomplete_files.is_empty() {
            return Err(format!(
                "diagnostics incomplete for {} file(s); see each file event's completeness field",
                incomplete_files.len()
            )
            .into());
        }
        tracing::info!("JSONL analysis complete");
        return Ok(());
    }

    if let Some(message) = author_fatal_msg {
        return Err(message.into());
    }

    let all_diagnostics: Vec<FileAnalysis> = file_analyses.into_iter().flatten().collect();
    let failed_file_count = errors_list.iter().filter(|error| error.is_some()).count();

    if let Some(command) = baseline_command {
        let output_format = command.output_format();
        let proof = CoverageProof {
            total: all_file_ids.len(),
            analyzed: file_ids.len().saturating_sub(failed_file_count),
            failed: errors_list.iter().any(Option::is_some),
            incomplete: !incomplete_files.is_empty(),
            unreadable: !unreadable_errors.is_empty(),
            cancelled: false,
            truncated: false,
            out_of_scope: scope_active,
            stale: false,
            reload_incomplete: false,
            selected_diagnostic: only_diagnostic.is_some(),
            author_filter: author_filter.is_some(),
        };
        let result =
            super::diagnostics_baseline::apply(&project, &all_diagnostics, &proof, command)?;
        match output_format {
            super::diagnostics_baseline::DiagnosticsBaselineOutputFormat::Text => {
                println!("{result}");
            }
            super::diagnostics_baseline::DiagnosticsBaselineOutputFormat::Json => {
                println!("{}", serde_json::to_string(&result)?);
            }
        }
        if !result.success {
            return Err("diagnostics baseline differs from current diagnostics".into());
        }
        return Ok(());
    }

    let failed_files: Vec<FailedFile> = file_ids
        .iter()
        .zip(&errors_list)
        .filter_map(|((_, path), error)| {
            let error = error.as_ref()?;
            Some(FailedFile {
                relative_path: path.strip_prefix(&workspace_dir).unwrap_or(path).to_path_buf(),
                error: error.message.clone(),
                kind: match error.kind {
                    FileErrorKind::Read => FailedFileKind::Read,
                    FileErrorKind::Analysis => FailedFileKind::Analysis,
                },
            })
        })
        .collect();
    let files_analyzed = file_ids.len().saturating_sub(failed_file_count);
    let analysis_results = AnalysisResults {
        files_analyzed,
        files_with_issues: all_diagnostics.len(),
        total_diagnostics,
        elapsed_secs: elapsed.as_secs_f64(),
        diagnostics: all_diagnostics,
        failed_files,
        source_dir: source_dir.clone(),
        workspace_dir: workspace_dir.clone(),
        baseline: baseline_summary
            .unwrap_or_else(ide::diagnostics_baseline::DiagnosticsBaselineSummary::disabled),
    };

    std::fs::create_dir_all(&output_dir)?;

    let registry = ReporterRegistry::new();
    let reporter_keys = if reporters.is_empty() { vec!["console".to_string()] } else { reporters };

    for key in &reporter_keys {
        match registry.get(key) {
            Some(reporter) => {
                if let Err(e) = reporter.report(&analysis_results, &output_dir) {
                    tracing::error!("Reporter '{}' failed: {}", key, e);
                    eprintln!("Error: Reporter '{}' failed: {}", key, e);
                }
            }
            None => {
                eprintln!("Error: Unknown reporter '{}'", key);
                eprintln!("Valid reporters: {}", registry.keys().join(", "));
                return Err(format!("Unknown reporter: {}", key).into());
            }
        }
    }

    if let Some(diag_name) = only_diagnostic {
        if let Some(stats) = ProfilingStats::from_timings(diag_name, all_timings) {
            stats.print();
        }
    }

    tracing::info!("Analysis complete");

    if !incomplete_files.is_empty() {
        return Err(format!(
            "diagnostics incomplete for {} file(s); report contains partial findings",
            incomplete_files.len()
        )
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod analyze_walk_tests {
    use super::{analysis_is_full, diagnostic_author_lines, CoverageProof};

    #[test]
    fn author_filter_uses_half_open_diagnostic_end() {
        let index = line_index::LineIndex::new("а\nб\n");
        assert_eq!(diagnostic_author_lines(&index, 0, 1, 0), (1, 1));
        assert_eq!(diagnostic_author_lines(&index, 0, 1, 1), (1, 2));
    }

    #[test]
    fn author_filter_counts_blame_lines_by_lf_alone() {
        // LSP lines: 0 "а", 1 "", 2 "б", 3 "в"; blame lines: 1 "а\r\r", 2 "б\rв".
        let index = line_index::LineIndex::new("а\r\r\nб\rв");
        assert_eq!(diagnostic_author_lines(&index, 1, 1, 0), (1, 1));
        assert_eq!(diagnostic_author_lines(&index, 2, 2, 1), (2, 2));
        assert_eq!(diagnostic_author_lines(&index, 3, 3, 1), (2, 2));
        assert_eq!(diagnostic_author_lines(&index, 0, 3, 0), (1, 2));
    }

    #[test]
    fn diagnostics_baseline_full_gate_rejects_every_incomplete_proof() {
        let full = CoverageProof { total: 2, analyzed: 2, ..CoverageProof::default() };
        assert!(full.require_full().is_ok());

        let mut proofs = Vec::new();
        proofs.push(CoverageProof { analyzed: 1, ..full.clone() });
        macro_rules! denied {
            ($($field:ident),+ $(,)?) => {$({
                let mut proof = full.clone();
                proof.$field = true;
                proofs.push(proof);
            })+};
        }
        denied!(
            failed,
            incomplete,
            unreadable,
            cancelled,
            truncated,
            out_of_scope,
            stale,
            reload_incomplete,
            selected_diagnostic,
            author_filter,
        );
        assert!(proofs.iter().all(|proof| proof.require_full().is_err()));
    }

    #[test]
    fn analyze_baseline_partial_scope_marks_every_cli_filter() {
        assert!(analysis_is_full(false, false, false, false, false, false));
        for inputs in [
            (true, false, false, false, false, false),
            (false, true, false, false, false, false),
            (false, false, true, false, false, false),
            (false, false, false, true, false, false),
            (false, false, false, false, true, false),
            (false, false, false, false, false, true),
        ] {
            assert!(!analysis_is_full(inputs.0, inputs.1, inputs.2, inputs.3, inputs.4, inputs.5));
        }
    }

    #[test]
    fn the_analysis_walk_takes_a_case_variant_module_body() {
        let dir = stdx::test_temp::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("CommonModules/X/Ext")).unwrap();
        std::fs::write(dir.path().join("CommonModules/X/Ext/Module.BSL"), "").unwrap();
        let files = super::collect_bsl_files(&[dir.path().to_path_buf()]).unwrap();
        assert_eq!(files.len(), 1, "Module.BSL — тело модуля и входит во вселенную обхода");
    }

    #[cfg(unix)]
    #[test]
    fn the_analysis_walk_prunes_an_excluded_symlink_cycle_before_descent() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let hidden = root.join(".tmp");
        std::fs::create_dir_all(&hidden).unwrap();
        std::fs::write(root.join("Allowed.bsl"), "").unwrap();
        std::fs::write(hidden.join("Hidden.bsl"), "").unwrap();
        std::os::unix::fs::symlink(&hidden, hidden.join("loop")).unwrap();

        let files = super::collect_bsl_files_in_scope(
            &[root.to_path_buf()],
            &project_model::ExcludedPaths::new([hidden]),
        )
        .expect("an excluded cycle must never be entered");

        assert_eq!(files, [root.join("Allowed.bsl")]);
    }

    #[test]
    fn the_analysis_walk_honours_project_exclusions_before_descent() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        for path in ["Allowed.bsl", ".tmp/Hidden.bsl", ".tmp2/Visible.bsl"] {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
        let excluded = project_model::ExcludedPaths::new([root.join(".tmp")]);

        let files = super::collect_bsl_files_in_scope(&[root.to_path_buf()], &excluded).unwrap();

        assert_eq!(files.len(), 2, "{files:?}");
        assert!(files.iter().all(|path| !path.starts_with(root.join(".tmp"))));
        assert!(files.iter().any(|path| path.ends_with(".tmp2/Visible.bsl")));
    }

    #[test]
    fn resolve_analysis_workers_prefers_cli_then_config_then_env_then_platform_default() {
        assert_eq!(super::resolve_analysis_workers(Some(3), Some(5), Some(2), Some(4)), Some(3));
        assert_eq!(super::resolve_analysis_workers(None, Some(5), Some(2), Some(4)), Some(5));
        assert_eq!(super::resolve_analysis_workers(Some(0), Some(5), Some(2), Some(4)), Some(5));
        assert_eq!(super::resolve_analysis_workers(None, Some(0), Some(2), Some(4)), None);
        assert_eq!(super::resolve_analysis_workers(None, None, Some(1), Some(4)), None);
        assert_eq!(super::resolve_analysis_workers(None, Some(0), None, Some(4)), Some(4));
        assert_eq!(super::resolve_analysis_workers(None, None, None, Some(4)), Some(4));
        assert_eq!(super::resolve_analysis_workers(None, None, None, None), None);
    }
}
