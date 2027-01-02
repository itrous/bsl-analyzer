use std::path::{Path, PathBuf};

use bsl_config::FeaturesConfig;
use serde::Deserialize;

use crate::{
    AnalysisConfig, CodeLensConfig, ConfigLoadError, ConfigurationDependency, ExcludedPaths,
    ExtensionDecl, ExternalDecl, FormattingConfig, OutputConfig, PlatformHelpConfig, ProjectConfig,
    ProjectDiagnosticsConfig, SearchBaselineBackend, SearchBaselineConfig,
    SearchBaselineTargetConfig, SearchConfig, SearchEmbeddingConfig, SearchPostgresConfig,
    SearchPostgresCredentialHelperConfig,
};

pub(super) fn validate_configuration_component(value: &str) -> Result<(), String> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed != value
        || value == "."
        || value == ".."
        || value.contains('/')
        || value.contains('\\')
        || value.contains(':')
    {
        return Err("must be one safe directory name without path separators".to_owned());
    }
    Ok(())
}

pub(super) fn dotenv_value(path: &Path, requested: &str) -> Result<Option<String>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let text = stdx::read_gate::read_to_string(path)
        .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
    // Several editors write a BOM in front of a file saved as UTF-8. It is not
    // whitespace, so it would otherwise glue itself to the first key and hide it —
    // and the resulting error names a variable the file plainly contains.
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    for (index, raw_line) in text.lines().enumerate() {
        let mut line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("export ") {
            line = rest.trim_start();
        }
        let Some((key, raw_value)) = line.split_once('=') else {
            return Err(format!(
                "invalid line {} in {}: expected KEY=VALUE",
                index + 1,
                path.display()
            ));
        };
        if key.trim() != requested {
            continue;
        }
        return parse_dotenv_value(raw_value.trim(), path, index + 1).map(Some);
    }
    Ok(None)
}

pub(super) fn parse_dotenv_value(value: &str, path: &Path, line: usize) -> Result<String, String> {
    if let Some(quoted) = value.strip_prefix('\'') {
        let Some(end) = quoted.find('\'') else {
            return Err(format!("unclosed single quote in {}:{line}", path.display()));
        };
        let tail = quoted[end + 1..].trim();
        if !tail.is_empty() && !tail.starts_with('#') {
            return Err(format!("unexpected trailing content in {}:{line}", path.display()));
        }
        return Ok(quoted[..end].to_owned());
    }
    if let Some(quoted) = value.strip_prefix('"') {
        let mut result = String::new();
        let mut escaped = false;
        let mut closed_at = None;
        for (offset, ch) in quoted.char_indices() {
            if escaped {
                match ch {
                    'n' => result.push('\n'),
                    'r' => result.push('\r'),
                    't' => result.push('\t'),
                    '"' => result.push('"'),
                    '\\' => result.push('\\'),
                    // The values here are filesystem paths, and on Windows a
                    // backslash is an ordinary path separator rather than the start
                    // of an escape. Swallowing it turns `C:\1C\Store` into
                    // `C:1CStore` and the project stops loading.
                    other => {
                        result.push('\\');
                        result.push(other);
                    }
                }
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                closed_at = Some(offset);
                break;
            } else {
                result.push(ch);
            }
        }
        let Some(end) = closed_at else {
            return Err(format!("unclosed double quote in {}:{line}", path.display()));
        };
        let tail = quoted[end + '"'.len_utf8()..].trim();
        if !tail.is_empty() && !tail.starts_with('#') {
            return Err(format!("unexpected trailing content in {}:{line}", path.display()));
        }
        return Ok(result);
    }
    let unquoted = value.find(" #").map(|index| &value[..index]).unwrap_or(value).trim_end();
    Ok(unquoted.to_owned())
}

/// The conventional project-config file names at a workspace root, in load
/// precedence order — the files [`ProjectConfig::load`] reads. This is NOT the
/// set that decides whether a change re-derives the project: use
/// [`is_project_input_file_name`] for that.
pub const CONFIG_FILE_NAMES: [&str; 3] =
    ["bsl-analyzer.toml", ".bsl-analyzer.json", ".bsl-language-server.json"];
pub const PROJECT_ENV_FILE_NAME: &str = ".env";
/// Every file at a workspace root the project is derived from: the config files
/// plus the environment file that carries machine-local values such as the
/// shared-configuration store root.
pub const PROJECT_INPUT_FILE_NAMES: [&str; 4] =
    ["bsl-analyzer.toml", ".bsl-analyzer.json", ".bsl-language-server.json", PROJECT_ENV_FILE_NAME];

/// Whether a file name is one the project is derived from, and therefore whether
/// a change to it must re-derive the project.
///
/// Every host that turns a file event into a project reload asks this, rather
/// than comparing against its own copy of the names: a second copy is a second
/// answer, and the one that drifts is silently the one that stops reacting.
pub fn is_project_input_file_name(name: &str) -> bool {
    PROJECT_INPUT_FILE_NAMES.contains(&name)
}

/// Whether `path` is a workspace-level topology input: one of [`PROJECT_INPUT_FILE_NAMES`]
/// or an immediate sibling EDT manifest `<sibling_parent>/<sibling>/DT-INF/PROJECT.PMF`
/// under `sibling_search_parent` (or directly under `workspace_root` when no nested search
/// parent is supplied). Nested test/fixture projects deeper inside source trees return `false`.
pub fn is_workspace_project_input_path(
    workspace_root: &Path,
    sibling_search_parent: Option<&Path>,
    path: &Path,
) -> bool {
    if path.file_name().and_then(|name| name.to_str()).is_some_and(is_project_input_file_name) {
        return true;
    }
    if !bsl_metadata::source_layout::is_edt_project_manifest_path(path) {
        return false;
    }
    let Some(sibling_parent) = path.parent().and_then(Path::parent).and_then(Path::parent) else {
        return false;
    };
    let expected = sibling_search_parent.unwrap_or(workspace_root);
    sibling_parent == expected
        || std::fs::canonicalize(sibling_parent)
            .ok()
            .zip(std::fs::canonicalize(expected).ok())
            .is_some_and(|(a, b)| a == b)
}

/// Existing unnormalized project parent directories of any `.../src` scan roots
/// (e.g. declared `externals = [{ path = "my_epf" }]` or `../P` normalized to `.../src`),
/// together with their existing `Configuration/` and EDT external collection + object
/// subdirectories, so creating a higher-priority descriptor above `src/` is observed live.
pub fn unnormalized_src_watch_dirs_scoped(
    workspace_root: &Path,
    scan_roots: &[PathBuf],
    exclusions: &ExcludedPaths,
) -> Vec<PathBuf> {
    let ws_canonical = std::fs::canonicalize(workspace_root).ok();
    let scoped = bsl_metadata::ScopedFs::new(exclusions);
    let mut dirs = Vec::new();
    let mut push_unique = |dir: PathBuf| {
        if !dirs.iter().any(|d| d == &dir) {
            dirs.push(dir);
        }
    };
    for scan_root in scan_roots {
        if !scan_root
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("src"))
        {
            continue;
        }
        let Some(proj_dir) = scan_root.parent() else { continue };
        if !proj_dir.is_dir() || exclusions.is_excluded_resolved(proj_dir) {
            continue;
        }
        let Ok(proj_canonical) = std::fs::canonicalize(proj_dir) else {
            continue;
        };
        if ws_canonical.as_deref() == Some(proj_canonical.as_path()) {
            continue;
        }
        push_unique(proj_dir.to_path_buf());
        if let Some(cfg_dir) = bsl_conventions::find_stored_child_ci_in(
            &scoped,
            proj_dir,
            bsl_conventions::ConventionalName::Configuration.canonical(),
        )
        .filter(|d| {
            d.is_dir()
                && !exclusions.is_excluded_resolved(d)
                && std::fs::canonicalize(d).is_ok_and(|c| c.starts_with(&proj_canonical))
        }) {
            push_unique(cfg_dir);
        }
        use bsl_conventions::DirTree as _;
        for entry in scoped.entries(proj_dir) {
            if !entry.is_dir() || exclusions.is_excluded_resolved(&entry.path) {
                continue;
            }
            let Some(col_name) = entry.path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if bsl_metadata::external_object::external_collection_kind(col_name).is_none()
                || !std::fs::canonicalize(&entry.path).is_ok_and(|c| c.starts_with(&proj_canonical))
            {
                continue;
            }
            push_unique(entry.path.clone());
            for obj in scoped.entries(&entry.path) {
                if obj.is_dir()
                    && !exclusions.is_excluded_resolved(&obj.path)
                    && std::fs::canonicalize(&obj.path)
                        .is_ok_and(|c| c.starts_with(&proj_canonical))
                {
                    push_unique(obj.path);
                }
            }
        }
    }
    dirs
}

/// Resolves root paths as far as they exist on disk (resolving symlinks and
/// on-disk casing on case-insensitive volumes) for [`is_path_covered_by_roots`].
pub fn resolve_root_paths(roots: &[PathBuf]) -> Vec<PathBuf> {
    roots.iter().filter_map(|root| stdx::path_exclusion::resolve_as_far_as_it_goes(root)).collect()
}

/// Whether `path` lies at or beneath any root in `roots`, matching both
/// platform-native path components and resolved on-disk spellings.
pub fn is_path_covered_by_roots(
    path: &Path,
    roots: &[PathBuf],
    resolved_roots: &[PathBuf],
) -> bool {
    roots.iter().any(|r| stdx::path_exclusion::strip_within(path, r).is_some())
        || stdx::path_exclusion::resolve_as_far_as_it_goes(path).is_some_and(|resolved| {
            resolved_roots
                .iter()
                .any(|r| stdx::path_exclusion::strip_within(&resolved, r).is_some())
        })
}

/// Whether `left` and `right` have identical path components up to case folding.
/// Combined with resolved-path equality, this identifies case-variant spellings of
/// the same directory on case-insensitive volumes without conflating distinct symlink
/// paths (such as `src -> cfe`, `src -> projects`, or `epf/P -> ../erf/P`).
pub fn is_same_path_case_variant(left: &Path, right: &Path) -> bool {
    let mut left = left.components();
    let mut right = right.components();
    loop {
        match (left.next(), right.next()) {
            (None, None) => return true,
            (Some(a), Some(b)) if a == b => {}
            (Some(a), Some(b)) => match (a.as_os_str().to_str(), b.as_os_str().to_str()) {
                (Some(sa), Some(sb)) if stdx::case::eq_ignore_case(sa, sb) => {}
                _ => return false,
            },
            _ => return false,
        }
    }
}

/// Existing sibling EDT search parents, sibling directories, `DT-INF`, `src`,
/// `Configuration`, and workspace `src/` directories for `scan_roots`. Returns ONLY
/// directories that actually exist on disk (so native directory watchers never fail
/// coverage checks on absent paths) and skips hidden/service directories, `[source].exclude`
/// trees, and subtrees already covered by `scan_roots`.
pub fn edt_sibling_manifest_dirs_scoped(
    workspace_root: &Path,
    scan_roots: &[PathBuf],
    exclusions: &ExcludedPaths,
) -> Vec<PathBuf> {
    let Ok(root_canonical) = std::fs::canonicalize(workspace_root) else {
        return Vec::new();
    };
    let resolved_scan_roots = resolve_root_paths(scan_roots);
    let covered_by_scan =
        |dir: &Path| is_path_covered_by_roots(dir, scan_roots, &resolved_scan_roots);
    let scoped = bsl_metadata::ScopedFs::new(exclusions);

    let mut parents: Vec<(PathBuf, PathBuf)> = Vec::new();
    for scan_root in scan_roots {
        let proj_dir = if scan_root
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("src"))
        {
            scan_root.parent().unwrap_or(scan_root)
        } else {
            scan_root
        };
        let Some(search_parent) = proj_dir.parent() else { continue };
        let Ok(parent_canonical) = std::fs::canonicalize(search_parent) else { continue };
        if parent_canonical.starts_with(&root_canonical)
            && !exclusions.is_excluded_resolved(search_parent)
            && !parents.iter().any(|(p, _)| p == search_parent)
        {
            parents.push((search_parent.to_path_buf(), parent_canonical));
        }
    }
    let mut dirs = Vec::new();
    // Watch existing `<workspace_root>/src` non-recursively even when the base project lives
    // in a nested folder (e.g. `projects/erp_cf`) so creating `<workspace_root>/src/cfe` is
    // observed immediately, unless a case-variant spelling of the same directory is already
    // a sibling search parent. Guard through `scoped.kind_of` on `"src"` so an excluded
    // `src` or a distinct `SRC` on case-sensitive volumes is not conflated with `src`.
    if bsl_conventions::DirTree::kind_of(&scoped, &workspace_root.join("src"))
        == Some(bsl_conventions::EntryKind::Dir)
    {
        if let Some(ws_src) =
            bsl_conventions::find_stored_child_ci_in(&scoped, workspace_root, "src").filter(|d| {
                d.is_dir()
                    && !covered_by_scan(d)
                    && !exclusions.is_excluded_resolved(d)
                    && std::fs::canonicalize(d).is_ok_and(|c| {
                        c.starts_with(&root_canonical)
                            && !parents.iter().any(|(parent, parent_canonical)| {
                                *parent_canonical == c && is_same_path_case_variant(parent, d)
                            })
                    })
            })
        {
            dirs.push(ws_src);
        }
    }
    // Also include existing priority extension and external containers as search parents
    // so adding the first extension or external inside an empty container is observed.
    for rel in ["src/cfe", "cfe", "Расширения", "src/epf", "epf", "src/erf", "erf"] {
        let prio = workspace_root.join(rel);
        if prio.is_dir() && !covered_by_scan(&prio) && !exclusions.is_excluded_resolved(&prio) {
            if let Ok(prio_canonical) = std::fs::canonicalize(&prio) {
                if prio_canonical.starts_with(&root_canonical)
                    && !parents.iter().any(|(p, _)| p == &prio)
                {
                    parents.push((prio, prio_canonical));
                }
            }
        }
    }
    for (search_parent, parent_canonical) in parents {
        if parent_canonical != root_canonical && !covered_by_scan(&search_parent) {
            dirs.push(search_parent.clone());
        }
        let Ok(entries) = std::fs::read_dir(&search_parent) else { continue };
        for entry in entries.flatten() {
            let candidate = entry.path();
            if !candidate.is_dir()
                || covered_by_scan(&candidate)
                || exclusions.is_excluded_resolved(&candidate)
            {
                continue;
            }
            let Ok(cand_canonical) = std::fs::canonicalize(&candidate) else { continue };
            if !cand_canonical.starts_with(&root_canonical) {
                continue;
            }
            let name = candidate.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let is_service_dir = name.is_empty()
                || name.starts_with('.')
                || matches!(name, "target" | "node_modules" | "build");
            if is_service_dir {
                continue;
            }
            let dt_inf = bsl_conventions::find_stored_child_ci_in(
                &scoped,
                &candidate,
                bsl_conventions::ConventionalName::DtInf.canonical(),
            )
            .filter(|d| {
                d.is_dir()
                    && !covered_by_scan(d)
                    && !exclusions.is_excluded_resolved(d)
                    && std::fs::canonicalize(d).is_ok_and(|c| c.starts_with(&root_canonical))
            });
            // Watch existing sibling directory non-recursively so `mkdir DT-INF`,
            // `mkdir Configuration`, `mkdir src`, or creating `Configuration.xml`
            // delivers live OS events even when those subdirectories did not exist yet.
            dirs.push(candidate.clone());
            if let Some(dt_inf_dir) = dt_inf {
                dirs.push(dt_inf_dir);
            }
            let src_dir = bsl_conventions::find_stored_child_ci_in(&scoped, &candidate, "src")
                .filter(|d| {
                    d.is_dir()
                        && !covered_by_scan(d)
                        && !exclusions.is_excluded_resolved(d)
                        && std::fs::canonicalize(d).is_ok_and(|c| c.starts_with(&root_canonical))
                });
            if let Some(ref s) = src_dir {
                dirs.push(s.clone());
            }
            for base in [Some(candidate), src_dir].into_iter().flatten() {
                if let Some(cfg_dir) = bsl_conventions::find_stored_child_ci_in(
                    &scoped,
                    &base,
                    bsl_conventions::ConventionalName::Configuration.canonical(),
                ) {
                    if cfg_dir.is_dir()
                        && !covered_by_scan(&cfg_dir)
                        && !exclusions.is_excluded_resolved(&cfg_dir)
                        && std::fs::canonicalize(&cfg_dir)
                            .is_ok_and(|c| c.starts_with(&root_canonical))
                    {
                        dirs.push(cfg_dir);
                    }
                }
                // Also watch existing EDT external collection dirs and their immediate
                // object subdirectories so writing `<Obj>.mdo` inside an initially empty
                // `<Sibling>/src/ExternalReports/<Obj>` delivers a live ChangeHub event.
                use bsl_conventions::DirTree as _;
                for col_entry in scoped.entries(&base) {
                    if !col_entry.is_dir()
                        || covered_by_scan(&col_entry.path)
                        || exclusions.is_excluded_resolved(&col_entry.path)
                    {
                        continue;
                    }
                    let Some(col_name) = col_entry.path.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    if bsl_metadata::external_object::external_collection_kind(col_name).is_none()
                        || !std::fs::canonicalize(&col_entry.path)
                            .is_ok_and(|c| c.starts_with(&root_canonical))
                    {
                        continue;
                    }
                    dirs.push(col_entry.path.clone());
                    for obj_entry in scoped.entries(&col_entry.path) {
                        if !obj_entry.is_dir()
                            || covered_by_scan(&obj_entry.path)
                            || exclusions.is_excluded_resolved(&obj_entry.path)
                        {
                            continue;
                        }
                        if std::fs::canonicalize(&obj_entry.path)
                            .is_ok_and(|c| c.starts_with(&root_canonical))
                        {
                            dirs.push(obj_entry.path);
                        }
                    }
                }
            }
        }
    }
    dirs.sort();
    dirs.dedup();
    dirs
}

/// Verify that `candidate`'s `DT-INF` directory and `PROJECT.PMF` file both resolve
/// physically inside `root_canonical` (rejecting symlinks escaping the workspace).
pub(super) fn edt_sibling_manifest_within_root(
    candidate: &Path,
    tree: &dyn bsl_conventions::DirTree,
    root_canonical: &Path,
) -> bool {
    let Some(dt_inf) = bsl_conventions::find_child_ci_in(
        tree,
        candidate,
        bsl_conventions::ConventionalName::DtInf.canonical(),
    ) else {
        return false;
    };
    if !std::fs::canonicalize(&dt_inf).is_ok_and(|c| c.starts_with(root_canonical)) {
        return false;
    }
    let Some(pmf) = bsl_conventions::find_child_ci_in(
        tree,
        &dt_inf,
        bsl_conventions::ConventionalName::ProjectPmf.canonical(),
    ) else {
        return false;
    };
    std::fs::canonicalize(&pmf).is_ok_and(|c| c.starts_with(root_canonical))
}

/// The top-level `bsl-analyzer.toml` key naming a parent config to inherit from.
pub const EXTENDS_KEY: &str = "extends";

/// Parses one `bsl-analyzer.toml`, resolving its `extends` chain. Returns the config
/// and the parent files merged in, nearest first.
///
/// A file without `extends` goes straight through `toml::from_str`, keeping the
/// parser's line-and-column error messages; only an inheriting file is merged as
/// a table and then deserialized.
pub(super) fn load_toml_config(
    path: &Path,
    content: &str,
) -> Result<(TomlConfig, Vec<PathBuf>), ConfigLoadError> {
    let err = |message: String| ConfigLoadError { path: path.to_path_buf(), message };
    let direct = || toml::from_str::<TomlConfig>(content).map_err(|e| err(e.to_string()));
    let table = match toml::from_str::<toml::Table>(content) {
        Ok(table) if table.contains_key(EXTENDS_KEY) => table,
        _ => return direct().map(|config| (config, Vec::new())),
    };
    let mut visited = vec![config_file_identity(path)];
    let mut chain = Vec::new();
    let merged = resolve_extends(path, table, &mut visited, &mut chain)?;
    let config = toml::Value::Table(merged).try_into::<TomlConfig>().map_err(|e| {
        let files: Vec<String> = chain.iter().map(|p| p.display().to_string()).collect();
        err(format!("{e} (in the config merged with `{EXTENDS_KEY}`: {})", files.join(", ")))
    })?;
    Ok((config, chain))
}

/// `table` (read from `file`) with its `extends` parent chain merged under it.
fn resolve_extends(
    file: &Path,
    mut table: toml::Table,
    visited: &mut Vec<PathBuf>,
    chain: &mut Vec<PathBuf>,
) -> Result<toml::Table, ConfigLoadError> {
    let Some(value) = table.remove(EXTENDS_KEY) else {
        return Ok(table);
    };
    let err = |message: String| ConfigLoadError { path: file.to_path_buf(), message };
    let target = match value {
        toml::Value::String(target) if !target.trim().is_empty() => target,
        _ => return Err(err(format!("`{EXTENDS_KEY}` must be a non-empty path string"))),
    };
    let parent = extends_target(file, &target);
    let identity = config_file_identity(&parent);
    if visited.contains(&identity) {
        let mut cycle: Vec<String> = visited.iter().map(|p| p.display().to_string()).collect();
        cycle.push(identity.display().to_string());
        return Err(err(format!("`{EXTENDS_KEY}` cycle: {}", cycle.join(" -> "))));
    }
    visited.push(identity);
    chain.push(parent.clone());
    let content = stdx::read_gate::read_to_string(&parent).map_err(|e| {
        err(format!("`{EXTENDS_KEY}` parent config {} cannot be read: {e}", parent.display()))
    })?;
    let parent_table = toml::from_str::<toml::Table>(&content).map_err(|e| ConfigLoadError {
        path: parent.clone(),
        message: format!("parent config of {} (`{EXTENDS_KEY}`): {e}", file.display()),
    })?;
    let parent_table = resolve_extends(&parent, parent_table, visited, chain)?;
    Ok(merge_toml_tables(parent_table, table))
}

/// `extends = target` written in `file`: an absolute path as is, a relative one
/// against the directory of `file` (as spelled, not through a symlink), in the
/// spelling of [`config_extends_spelling`].
fn extends_target(file: &Path, target: &str) -> PathBuf {
    let target = Path::new(target);
    let joined = if target.is_absolute() {
        target.to_path_buf()
    } else {
        file.parent().unwrap_or(Path::new("")).join(target)
    };
    config_extends_spelling(&std::path::absolute(&joined).unwrap_or(joined))
}

/// The spelling a parent config is read, watched and matched under: its directory
/// resolved the way the file system walks it (links and `..`), so an editor's path for
/// the same file compares equal, and its file name as written, so a parent that is
/// itself a link keeps resolving its own `extends` from where it sits.
pub fn config_extends_spelling(path: &Path) -> PathBuf {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return path.to_path_buf();
    };
    stdx::path_exclusion::resolve_as_far_as_it_goes(dir)
        .map_or_else(|| path.to_path_buf(), |dir| dir.join(name))
}

/// What makes two spellings of a config file the same file for cycle detection.
fn config_file_identity(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// `overlay` over `base`: tables merge key by key, recursively; any other value
/// (scalar, array, array of tables) in `overlay` replaces the one in `base`.
fn merge_toml_tables(mut base: toml::Table, overlay: toml::Table) -> toml::Table {
    for (key, value) in overlay {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(existing)), toml::Value::Table(value)) => {
                let merged = merge_toml_tables(std::mem::take(existing), value);
                *existing = merged;
            }
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
    base
}

/// The parent files the workspace config at `root` names through `extends`,
/// nearest first, followed as far as they can be read. For watching rather than
/// loading: a parent that is missing or broken is still listed (its appearance or
/// repair must trigger a reload), and nothing here is an error.
/// Non-blocking variant of [`workspace_config_extends_paths`]; returns `None` when any
/// config file in the chain is paused (instead of waiting for it).
pub fn workspace_config_extends_paths_unless_paused(root: &Path) -> Option<Vec<PathBuf>> {
    let file = root.join(CONFIG_FILE_NAMES[0]);
    let mut paths = Vec::new();
    if !file.is_file() {
        return Some(paths);
    }
    let mut current = std::path::absolute(&file).unwrap_or(file);
    let mut visited = vec![config_file_identity(&current)];
    loop {
        let content = match stdx::read_gate::read_unless_paused(&current) {
            Ok(Some(bytes)) => String::from_utf8(bytes).ok(),
            Ok(None) => return None,
            Err(_) => return Some(paths),
        };
        let Some(target) = content
            .and_then(|content| toml::from_str::<toml::Table>(&content).ok())
            .and_then(|table| table.get(EXTENDS_KEY).and_then(|v| v.as_str()).map(str::to_owned))
            .filter(|target| !target.trim().is_empty())
        else {
            return Some(paths);
        };
        let parent = extends_target(&current, &target);
        if parent.is_dir() {
            return Some(paths);
        }
        if stdx::read_gate::is_paused(&parent) {
            return None;
        }
        let identity = config_file_identity(&parent);
        if visited.contains(&identity) {
            return Some(paths);
        }
        visited.push(identity);
        paths.push(parent.clone());
        current = parent;
    }
}

/// Non-blocking counterpart of [`workspace_config_extends_paths`] for callers that
/// must not wait on a source pause: true when reading the config chain or any
/// parent it names would block on a pause.
pub fn workspace_config_extends_paused(root: &Path) -> bool {
    let file = root.join(CONFIG_FILE_NAMES[0]);
    if !file.is_file() {
        return stdx::read_gate::is_paused(root);
    }
    let mut current = std::path::absolute(&file).unwrap_or(file);
    let mut visited = vec![config_file_identity(&current)];
    loop {
        let content = match stdx::read_gate::read_unless_paused(&current) {
            Ok(Some(bytes)) => String::from_utf8(bytes).ok(),
            Ok(None) => return true,
            Err(_) => return false,
        };
        let Some(target) = content
            .and_then(|content| toml::from_str::<toml::Table>(&content).ok())
            .and_then(|table| table.get(EXTENDS_KEY).and_then(|v| v.as_str()).map(str::to_owned))
            .filter(|target| !target.trim().is_empty())
        else {
            return false;
        };
        let parent = extends_target(&current, &target);
        if parent.is_dir() {
            return false;
        }
        if stdx::read_gate::is_paused(&parent) {
            return true;
        }
        let identity = config_file_identity(&parent);
        if visited.contains(&identity) {
            return false;
        }
        visited.push(identity);
        current = parent;
    }
}

pub fn workspace_config_extends_paths(root: &Path) -> Vec<PathBuf> {
    let file = root.join(CONFIG_FILE_NAMES[0]);
    let mut paths = Vec::new();
    if !file.is_file() {
        return paths;
    }
    let mut current = std::path::absolute(&file).unwrap_or(file);
    let mut visited = vec![config_file_identity(&current)];
    loop {
        let Some(target) = stdx::read_gate::read_to_string(&current)
            .ok()
            .and_then(|content| toml::from_str::<toml::Table>(&content).ok())
            .and_then(|table| table.get(EXTENDS_KEY).and_then(|v| v.as_str()).map(str::to_owned))
            .filter(|target| !target.trim().is_empty())
        else {
            return paths;
        };
        let parent = extends_target(&current, &target);
        if parent.is_dir() {
            return paths;
        }
        let identity = config_file_identity(&parent);
        if visited.contains(&identity) {
            return paths;
        }
        visited.push(identity);
        paths.push(parent.clone());
        current = parent;
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TomlConfig {
    #[serde(default)]
    source: TomlSourceConfig,
    #[serde(default)]
    analysis: TomlAnalysisConfig,
    #[serde(default)]
    diagnostics: ProjectDiagnosticsConfig,
    #[serde(default)]
    code_lens: CodeLensConfig,
    #[serde(default)]
    formatting: FormattingConfig,
    #[serde(default)]
    target_platform_version: Option<String>,
    #[serde(default)]
    platform_help: Option<PlatformHelpConfig>,
    #[serde(default)]
    min_platform_version: Option<String>,
    #[serde(default)]
    compatibility_mode: Option<String>,
    #[serde(default)]
    pub(super) search: TomlSearchConfig,
    #[serde(default)]
    pub(super) features: FeaturesConfig,
    #[serde(default)]
    output: OutputConfig,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TomlSourceConfig {
    #[serde(default)]
    root: Option<String>,
    #[serde(default)]
    configuration: Option<ConfigurationDependency>,
    #[serde(default)]
    extensions: Option<Vec<ExtensionDecl>>,
    #[serde(default)]
    externals: Option<Vec<ExternalDecl>>,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    exclude_globs: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TomlAnalysisConfig {
    #[serde(default)]
    diff_base: Option<String>,
    #[serde(default)]
    ignored_authors: Vec<String>,
    #[serde(default)]
    workers: Option<usize>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(super) struct TomlSearchConfig {
    #[serde(default)]
    pub(super) baseline: TomlSearchBaselineConfig,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(super) struct TomlSearchBaselineConfig {
    #[serde(default)]
    backend: SearchBaselineBackend,
    #[serde(default)]
    postgres: TomlSearchPostgresConfig,
    #[serde(default)]
    pub(super) embedding: SearchEmbeddingConfig,
    #[serde(default)]
    workspace_code: SearchBaselineTargetConfig,
    #[serde(default)]
    reference: SearchBaselineTargetConfig,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct TomlSearchPostgresConfig {
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    dbname: Option<String>,
    #[serde(default)]
    schema: Option<String>,
    #[serde(default)]
    vault_role_base: Option<String>,
    #[serde(default)]
    credential_helper: TomlSearchPostgresCredentialHelperConfig,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct TomlSearchPostgresCredentialHelperConfig {
    #[serde(default)]
    program: Option<String>,
    #[serde(default)]
    args: Vec<String>,
}

impl From<TomlConfig> for ProjectConfig {
    fn from(toml: TomlConfig) -> Self {
        let pg = toml.search.baseline.postgres;
        Self {
            diagnostics: toml.diagnostics,
            config_file_path: None,
            source_anchor: None,
            anchored_extension: None,
            extra_external: None,
            extends_chain: Vec::new(),
            code_lens: toml.code_lens,
            formatting: toml.formatting,
            configuration_root: toml.source.root,
            configuration_dependency: toml.source.configuration,
            source_exclude: toml.source.exclude,
            source_exclude_globs: toml.source.exclude_globs,
            target_platform_version: toml.target_platform_version,
            platform_help: toml.platform_help,
            min_platform_version: toml.min_platform_version,
            compatibility_mode: toml.compatibility_mode,
            language: None,
            extensions: toml.source.extensions,
            externals: toml.source.externals,
            analysis: AnalysisConfig {
                diff_base: toml.analysis.diff_base,
                ignored_authors: toml.analysis.ignored_authors,
                workers: toml.analysis.workers,
            },
            search: SearchConfig {
                baseline: SearchBaselineConfig {
                    backend: toml.search.baseline.backend,
                    postgres: SearchPostgresConfig {
                        host: pg.host,
                        port: pg.port,
                        dbname: pg.dbname,
                        schema: pg.schema,
                        vault_role_base: pg.vault_role_base,
                        credential_helper: SearchPostgresCredentialHelperConfig {
                            program: pg.credential_helper.program,
                            args: pg.credential_helper.args,
                        },
                    },
                    embedding: toml.search.baseline.embedding,
                    workspace_code: toml.search.baseline.workspace_code,
                    reference: toml.search.baseline.reference,
                },
            },
            features: toml.features,
            output: toml.output,
        }
    }
}
