use std::path::{Path, PathBuf};

use crate::{
    push_descriptor_ancestors, ConfigLoadError, DiscoveredSource, ExcludedPaths,
    ExternalDiscoveryRejectionReason, ExternalObjectKind, Project, ProjectConfig, TopologyError,
};

impl Project {
    pub(super) fn discover_source_path(
        root: &Path,
        config: &ProjectConfig,
        exclusions: &ExcludedPaths,
    ) -> Result<DiscoveredSource, ConfigLoadError> {
        let found = |path: PathBuf, discovery_dirs: Vec<PathBuf>| DiscoveredSource {
            configuration: Some(path),
            extension: None,
            discovery_dirs,
            excluded: false,
        };
        // The caller already chose this directory (`analyze -s`). A missing
        // `Configuration.xml` must not fall through to a search from `root`:
        // that search replaces the directory the caller named.
        if let Some(path) = config.source_anchor.clone() {
            if exclusions.is_excluded_resolved(&path) {
                tracing::info!(?path, "anchored source is excluded by [source].exclude");
                return Ok(DiscoveredSource {
                    configuration: None,
                    extension: None,
                    discovery_dirs: Vec::new(),
                    excluded: true,
                });
            }
            let scoped = bsl_metadata::ScopedFs::new(exclusions);
            let mut dirs = vec![path.clone()];
            if let Some(desc) =
                bsl_metadata::source_layout::configuration_descriptor_in(&path, &scoped)
            {
                push_descriptor_ancestors(&mut dirs, &path, &desc.path);
            }
            return Ok(DiscoveredSource {
                discovery_dirs: dirs,
                configuration: Some(path),
                extension: config.anchored_extension.clone(),
                excluded: false,
            });
        }
        // A directory that carries `Configuration.xml` where a MAIN configuration is
        // expected, but turned out to be an extension. It is not a base and does not
        // become a source root, yet it is what makes this project a base-less
        // extension — which is exactly what the standalone advisory reports.
        let mut extension = None;
        if config.configuration_root.is_some() || config.configuration_dependency.is_some() {
            let (path, raw_path) = config
                .resolve_configuration_path_with_raw(root)?
                .expect("configured source resolves to a path");
            // Decided before anything inside is read, and final: the user excluded the
            // configuration they declared, so no other directory is searched in its place.
            if exclusions.is_excluded_resolved(&path) {
                tracing::info!(?path, "configured source root is excluded by [source].exclude");
                return Ok(DiscoveredSource {
                    configuration: None,
                    extension: None,
                    discovery_dirs: Vec::new(),
                    excluded: true,
                });
            }
            let scoped = bsl_metadata::ScopedFs::new(exclusions);
            // `resolve_configuration_path` already performed the single allowed EDT
            // `src/` descent; check the resolved directory directly so an excluded
            // `A/src/Configuration` cannot descend a second time into `A/src/src`.
            if let Some(desc) =
                bsl_metadata::source_layout::configuration_descriptor_in(&path, &scoped)
            {
                tracing::info!(?path, "found explicitly configured 1C configuration");
                let mut dirs = vec![path.clone()];
                if raw_path != path {
                    dirs.push(raw_path);
                    if let Some(edt_desc) = bsl_metadata::source_layout::edt_descriptor_in(
                        &path,
                        &bsl_conventions::RealFs,
                    ) {
                        push_descriptor_ancestors(&mut dirs, &path, &edt_desc);
                    }
                }
                push_descriptor_ancestors(&mut dirs, &path, &desc.path);
                return Ok(found(path, dirs));
            }
            // If an explicitly named root exists on disk but its descriptor was hidden
            // by `[source].exclude` (e.g. `exclude = ["A/src/Configuration"]`), treat it
            // as excluded rather than falling through to auto-discovery of another root.
            if config.configuration_dependency.is_none()
                && bsl_metadata::source_layout::configuration_descriptor_in(
                    &path,
                    &bsl_conventions::RealFs,
                )
                .is_some()
            {
                tracing::info!(
                    ?path,
                    "configured source root descriptor is excluded by [source].exclude"
                );
                return Ok(DiscoveredSource {
                    configuration: None,
                    extension: None,
                    discovery_dirs: Vec::new(),
                    excluded: true,
                });
            }
            if config.configuration_dependency.is_some() {
                return Err(config.config_error(format!(
                    "shared configuration {} does not contain {} or {}/{}",
                    path.display(),
                    bsl_conventions::ConventionalName::ConfigurationXml.canonical(),
                    bsl_conventions::ConventionalName::Configuration.canonical(),
                    bsl_conventions::ConventionalName::ConfigurationMdo.canonical(),
                )));
            }
            tracing::warn!(
                ?path,
                "configuration root specified but no configuration descriptor found"
            );
        }

        let mut excluded = false;
        match search_configuration(root, 2, exclusions, &mut excluded) {
            SearchOutcome::Configuration(path) => {
                tracing::info!(?path, "found configuration descriptor by search");
                let scoped = bsl_metadata::ScopedFs::new(exclusions);
                let mut dirs: Vec<PathBuf> = path
                    .ancestors()
                    .take_while(|a| a.starts_with(root))
                    .map(Path::to_path_buf)
                    .collect();
                if let Some(desc) =
                    bsl_metadata::source_layout::configuration_descriptor_in(&path, &scoped)
                {
                    push_descriptor_ancestors(&mut dirs, &path, &desc.path);
                }
                return Ok(found(path, dirs));
            }
            SearchOutcome::Extension(path) => extension = extension.or(Some(path)),
            SearchOutcome::None => {}
        }

        let scoped = bsl_metadata::ScopedFs::new(exclusions);
        for pattern in &["src/cf", "src", "Configuration"] {
            let path = root.join(pattern);
            if exclusions.is_excluded_resolved(&path) {
                excluded |= configuration_xml_in(&path).is_some();
                continue;
            }
            let Some(desc_path) = configuration_xml_in_tree(&path, &scoped) else {
                continue;
            };
            if configuration_kind_in(&path, &scoped) == ConfigurationKind::Extension {
                extension = extension.or(Some(path));
                continue;
            }
            tracing::info!(?path, pattern, "found configuration using common pattern");
            let mut dirs = vec![path.clone()];
            push_descriptor_ancestors(&mut dirs, &path, &desc_path);
            return Ok(found(path, dirs));
        }

        tracing::debug!(?root, "no 1C configuration found");
        Ok(DiscoveredSource {
            configuration: None,
            extension,
            discovery_dirs: Vec::new(),
            excluded,
        })
    }
}

/// What a bounded search for a main configuration turned up.
pub(super) enum SearchOutcome {
    Configuration(PathBuf),
    /// A `Configuration.xml` was found, but it belongs to an extension. Reported
    /// rather than dropped: it is not a base, yet it tells the caller the project
    /// is a base-less extension rather than an ordinary directory of sources.
    Extension(PathBuf),
    None,
}

/// `excluded` is set when the search passed over an excluded directory that carries a
/// `Configuration.xml` — a configuration the user took out, which is looked at only as
/// far as its presence and never descended into.
pub(super) fn search_configuration(
    root: &Path,
    max_depth: usize,
    exclusions: &ExcludedPaths,
    excluded: &mut bool,
) -> SearchOutcome {
    let mut extension = None;
    match search_configuration_recursive(root, max_depth, 0, exclusions, excluded, &mut extension) {
        Some(path) => SearchOutcome::Configuration(path),
        None => match extension {
            Some(path) => SearchOutcome::Extension(path),
            None => SearchOutcome::None,
        },
    }
}

/// Returns the first main configuration; the first extension the walk meets is
/// left in `extension` — first in traversal order, which is not necessarily the
/// shallowest. A configuration always wins over an extension, whatever the visit
/// order, because the search only stops on a configuration.
fn search_configuration_recursive(
    dir: &Path,
    max_depth: usize,
    current_depth: usize,
    exclusions: &ExcludedPaths,
    excluded: &mut bool,
    extension: &mut Option<PathBuf>,
) -> Option<PathBuf> {
    if current_depth > max_depth {
        return None;
    }
    if exclusions.is_excluded_resolved(dir) {
        *excluded |= configuration_xml_in(dir).is_some();
        return None;
    }

    let scoped = bsl_metadata::ScopedFs::new(exclusions);
    if let Some(settings) = bsl_metadata::source_layout::inspect_configuration_root_in(
        dir,
        &scoped,
        CONFIGURATION_KIND_SCAN_CAP,
    ) {
        if !settings.is_some_and(|s| s.is_extension) {
            return Some(dir.to_path_buf());
        }
        if extension.is_none() {
            *extension = Some(dir.to_path_buf());
        }
    }

    if current_depth < max_depth {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                if let Ok(file_type) = entry.file_type() {
                    if file_type.is_dir() {
                        let name = entry.file_name();
                        if !name.to_string_lossy().starts_with('.') {
                            if let Some(path) = search_configuration_recursive(
                                &entry.path(),
                                max_depth,
                                current_depth + 1,
                                exclusions,
                                excluded,
                                extension,
                            ) {
                                return Some(path);
                            }
                        }
                    }
                }
            }
        }
    }

    None
}

/// What a `Configuration.xml`-bearing directory actually is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigurationKind {
    /// A main configuration.
    Configuration,
    /// A configuration extension (CFE).
    Extension,
    /// No readable `Configuration.xml` at that path.
    Unknown,
}

/// Backstop on how much of `Configuration.xml` is read looking for the marker.
///
/// The scan normally stops at `</Properties>`, a few kilobytes in, because the
/// marker can only appear before it. This bound exists only so a malformed file
/// with no closing tag cannot make project construction read a whole megabyte
/// dump — it is not meant to be reached by any well-formed input.
const CONFIGURATION_KIND_SCAN_CAP: u64 = 8 * 1024 * 1024;

/// Classifies a configuration root by its `Configuration.xml`.
///
/// Used to tell an operator that the directory handed to us is an extension
/// analyzed without its main configuration — the state in which valid calls
/// into the main configuration's exported common modules are reported as
/// unresolved.
/// The root's configuration descriptor (`Configuration.xml` or `Configuration/Configuration.mdo`),
/// in whatever ASCII case the tree spells it (Designer wins on collision).
pub(super) fn configuration_xml_in_tree(
    dir: &Path,
    tree: &dyn bsl_conventions::DirTree,
) -> Option<PathBuf> {
    bsl_metadata::source_layout::configuration_descriptor_in(dir, tree).map(|desc| desc.path)
}

pub(super) fn configuration_xml_in(dir: &Path) -> Option<PathBuf> {
    bsl_metadata::source_layout::configuration_descriptor(dir).map(|desc| desc.path)
}

use bsl_metadata::ExternalRootProblem;

pub(super) fn external_problem_reason(
    problem: &ExternalRootProblem,
) -> ExternalDiscoveryRejectionReason {
    match problem {
        ExternalRootProblem::IsAConfiguration => ExternalDiscoveryRejectionReason::Configuration,
        ExternalRootProblem::NoObjectXml => ExternalDiscoveryRejectionReason::MissingObjectXml,
        ExternalRootProblem::AmbiguousObjectXml => {
            ExternalDiscoveryRejectionReason::AmbiguousObjectXml
        }
        ExternalRootProblem::ObjectElementMissing => {
            ExternalDiscoveryRejectionReason::MissingMetadataElement
        }
        ExternalRootProblem::NotAnExternalObject { .. } => {
            ExternalDiscoveryRejectionReason::NotExternalObject
        }
        ExternalRootProblem::ObjectDirMissing { .. } => {
            ExternalDiscoveryRejectionReason::MissingObjectDirectory
        }
    }
}

pub(super) fn external_problem_into_error(
    problem: ExternalRootProblem,
    name: String,
    path: PathBuf,
) -> TopologyError {
    match problem {
        ExternalRootProblem::IsAConfiguration => {
            TopologyError::ExternalIsAConfiguration { name, path }
        }
        ExternalRootProblem::NoObjectXml => TopologyError::ExternalNoObjectXml { name, path },
        ExternalRootProblem::AmbiguousObjectXml => {
            TopologyError::ExternalAmbiguousObjectXml { name, path }
        }
        ExternalRootProblem::ObjectElementMissing => {
            TopologyError::ExternalObjectElementMissing { name, path }
        }
        ExternalRootProblem::NotAnExternalObject { tag } => {
            TopologyError::ExternalNotAnExternalObject { name, path, tag }
        }
        ExternalRootProblem::ObjectDirMissing { object } => {
            TopologyError::ExternalObjectDirMissing { name, path, object }
        }
    }
}

/// Backstop on how much of the object XML/MDO is read looking for its element.
const EXTERNAL_OBJECT_SCAN_CAP: u64 = 1024 * 1024;

/// Classifies a directory as the export of one external data processor or report
/// (Designer `<Name>.xml` + `<Name>/`, or EDT `[src/]<ExternalCollection>/<Name>/<Name>.mdo`).
pub(super) fn classify_external_root(
    dir: &Path,
    tree: &dyn bsl_conventions::DirTree,
) -> Result<(PathBuf, ExternalObjectKind, String), ExternalRootProblem> {
    bsl_metadata::external_object::classify_external_root_in(dir, tree, EXTERNAL_OBJECT_SCAN_CAP)
}

/// Classifies a directory as one external data processor or report export under the
/// project's `[source].exclude` / `[source].exclude_globs` rules, using the same
/// bounded read policy as project loading.
pub fn classify_external_root_in_scope(
    dir: &Path,
    exclusions: &ExcludedPaths,
) -> Result<(PathBuf, ExternalObjectKind, String), ExternalRootProblem> {
    let scoped = bsl_metadata::ScopedFs::new(exclusions);
    classify_external_root(dir, &scoped)
}

pub(super) fn configuration_kind_in(
    root: &Path,
    tree: &dyn bsl_conventions::DirTree,
) -> ConfigurationKind {
    match bsl_metadata::source_layout::read_descriptor_settings_in(
        root,
        tree,
        CONFIGURATION_KIND_SCAN_CAP,
    ) {
        Some(settings) if settings.is_extension => ConfigurationKind::Extension,
        Some(_) => ConfigurationKind::Configuration,
        None => ConfigurationKind::Unknown,
    }
}

pub fn configuration_kind(root: &Path) -> ConfigurationKind {
    configuration_kind_in(root, &bsl_conventions::RealFs)
}

pub(super) fn configuration_compatibility_mode_in(
    root: &Path,
    tree: &dyn bsl_conventions::DirTree,
) -> Option<String> {
    bsl_metadata::source_layout::read_descriptor_settings_in(
        root,
        tree,
        CONFIGURATION_KIND_SCAN_CAP,
    )?
    .compatibility_mode
}

/// The `<CompatibilityMode>` of a MAIN configuration's descriptor, as
/// written there (`Version8_2_13`, `Version8_3_17`, `DontUse`).
///
/// `None` for an extension (its modules run under the mode of the configuration
/// they extend), for a missing or unreadable file, and when `</Properties>` closes
/// without the element. Comments are skipped, the read is bounded by
/// [`CONFIGURATION_KIND_SCAN_CAP`] like [`configuration_kind`].
pub fn configuration_compatibility_mode(root: &Path) -> Option<String> {
    configuration_compatibility_mode_in(root, &bsl_conventions::RealFs)
}

pub(super) fn configuration_ordinary_forms_in_managed_app_in(
    root: &Path,
    tree: &dyn bsl_conventions::DirTree,
) -> Option<bool> {
    bsl_metadata::source_layout::read_descriptor_settings_in(
        root,
        tree,
        CONFIGURATION_KIND_SCAN_CAP,
    )?
    .ordinary_forms_in_managed_app
}

/// `<UseOrdinaryFormInManagedApplication>` of a MAIN configuration's
/// descriptor: whether its ordinary forms also open in the thick client of
/// the managed application.
///
/// `None` for an extension (its forms open in the configuration it extends), for a
/// missing or unreadable file, a missing element (Designer) and a value other than
/// `true`/`false`.
pub fn configuration_ordinary_forms_in_managed_app(root: &Path) -> Option<bool> {
    configuration_ordinary_forms_in_managed_app_in(root, &bsl_conventions::RealFs)
}

pub(super) fn configuration_default_run_mode_in(
    root: &Path,
    tree: &dyn bsl_conventions::DirTree,
) -> Option<String> {
    bsl_metadata::source_layout::read_descriptor_settings_in(
        root,
        tree,
        CONFIGURATION_KIND_SCAN_CAP,
    )?
    .default_run_mode
}

/// `<DefaultRunMode>` of a MAIN configuration's descriptor, as written there
/// (`ManagedApplication`, `OrdinaryApplication`, `Auto`). `None` under the same
/// conditions as [`configuration_compatibility_mode`].
pub fn configuration_default_run_mode(root: &Path) -> Option<String> {
    configuration_default_run_mode_in(root, &bsl_conventions::RealFs)
}

#[cfg(test)]
pub(super) fn compatibility_mode_in(head: &[u8]) -> Option<String> {
    bsl_metadata::source_layout::parse_designer_head_settings(head).compatibility_mode
}

#[cfg(test)]
pub(super) fn default_run_mode_in(head: &[u8]) -> Option<String> {
    bsl_metadata::source_layout::parse_designer_head_settings(head).default_run_mode
}

#[cfg(test)]
pub(super) fn ordinary_forms_in_managed_app_in(head: &[u8]) -> Option<bool> {
    bsl_metadata::source_layout::parse_designer_head_settings(head).ordinary_forms_in_managed_app
}
