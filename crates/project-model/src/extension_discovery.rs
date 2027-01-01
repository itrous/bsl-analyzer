use std::path::{Path, PathBuf};

use crate::{
    classify_external_root, configuration_kind_in, edt_sibling_manifest_within_root,
    external_problem_into_error, push_descriptor_ancestors, ConfigurationKind, ExcludedPaths,
    ExtensionDecl, ExtensionNodeSpec, ExternalConfigurationOwner, ExternalDiscoveryRejection,
    NodeDiscoveryDirs, NodeKind, Project, ProjectConfig, StructuredExtensionDecl, TopologyError,
};

impl Project {
    /// Test-visible projection of [`Self::resolve_extension_specs`] onto the
    /// legacy `(name, path)` pairs.
    #[cfg(test)]
    pub(super) fn resolve_extensions(
        root: &Path,
        config: &ProjectConfig,
    ) -> Result<Vec<(String, PathBuf)>, TopologyError> {
        let (specs, _, _) = Self::resolve_extension_specs(
            root,
            config,
            &ExcludedPaths::default(),
            &mut false,
            &mut Vec::new(),
            &[],
            None,
        )?;
        Ok(specs.into_iter().map(|spec| (spec.name, spec.path)).collect())
    }

    /// Resolves the extension source roots. With no `extensions` configured this
    /// auto-discovers the conventional `src/cfe/*` layout (mirroring how the main
    /// configuration is found under `src/cf` without any setting); an explicit list
    /// takes over and disables discovery. Bare string entries (a final-segment `*`
    /// glob allowed) keep their historical lenient semantics: a missing or
    /// non-extension path is skipped with a warning and textual path variants
    /// collapse silently. Structured entries carry a user-declared identity, so
    /// for them every such degradation is an error instead.
    ///
    /// Discovery — the conventional layouts and a declared glob — never looks inside a
    /// directory the user excluded, and sets `cut` when it passed one over. A literally
    /// declared entry is still resolved and validated as declared; the caller removes it
    /// from the topology afterwards, so an excluded dependency stays a legal name.
    pub(super) fn resolve_extension_specs(
        root: &Path,
        config: &ProjectConfig,
        exclusions: &ExcludedPaths,
        cut: &mut bool,
        external_discovery_rejections: &mut Vec<ExternalDiscoveryRejection>,
        external_owners: &[(PathBuf, ExternalConfigurationOwner)],
        project_default: Option<&Path>,
    ) -> Result<(Vec<ExtensionNodeSpec>, NodeDiscoveryDirs, Option<PathBuf>), TopologyError> {
        let mut node_discovery_dirs = NodeDiscoveryDirs::new();
        enum Candidate {
            Legacy { path: PathBuf, extra_dirs: Vec<PathBuf>, respect_exclusions: bool },
            Structured(StructuredExtensionDecl, PathBuf),
        }

        let mut candidates: Vec<Candidate> = Vec::new();
        match &config.extensions {
            // Unset → mirror main-config zero-config discovery. An explicit list
            // (including an empty one, i.e. opt-out) is taken as authoritative.
            None => {
                candidates.extend(
                    Self::auto_discover_extensions(root, project_default, exclusions, cut)
                        .into_iter()
                        .map(|(path, extra_dirs)| Candidate::Legacy {
                            path,
                            extra_dirs,
                            respect_exclusions: true,
                        }),
                );
            }
            Some(list) => {
                for decl in list {
                    match decl {
                        ExtensionDecl::Path(ext_path_str) => {
                            if ext_path_str.contains('*') {
                                candidates.extend(
                                    expand_extension_glob(root, ext_path_str, exclusions, cut)
                                        .into_iter()
                                        .map(|(path, container)| Candidate::Legacy {
                                            path,
                                            extra_dirs: vec![container],
                                            respect_exclusions: true,
                                        }),
                                );
                            } else {
                                // Literal declarations keep their names through
                                // `ExtensionTopology::build` so `depends_on` validates first
                                // and exclusions prune the built graph via `retain`.
                                candidates.push(Candidate::Legacy {
                                    path: root.join(ext_path_str),
                                    extra_dirs: Vec::new(),
                                    respect_exclusions: false,
                                });
                            }
                        }
                        ExtensionDecl::Structured(structured) => {
                            if structured.path.contains('*') {
                                return Err(TopologyError::GlobInStructuredEntry {
                                    name: structured.name.clone(),
                                    pattern: structured.path.clone(),
                                });
                            }
                            let path = root.join(&structured.path);
                            candidates.push(Candidate::Structured(structured.clone(), path));
                        }
                    }
                }
            }
        }

        let mut specs: Vec<ExtensionNodeSpec> = Vec::new();
        let mut seen: std::collections::HashMap<PathBuf, usize> = std::collections::HashMap::new();
        // Legacy candidates skipped by validation, keyed by `(canonical_path, respect_exclusions)`
        // so a glob rejection under `ScopedFs` never masks a subsequent literal declaration
        // whose name must survive into `ExtensionTopology::build`.
        let mut skipped: std::collections::HashSet<(PathBuf, bool)> =
            std::collections::HashSet::new();
        for candidate in candidates {
            match candidate {
                Candidate::Legacy { path: raw_path, extra_dirs, respect_exclusions } => {
                    let raw_canonical =
                        std::fs::canonicalize(&raw_path).unwrap_or_else(|_| raw_path.clone());
                    if skipped.contains(&(raw_canonical.clone(), respect_exclusions)) {
                        continue;
                    }
                    let label = raw_path.to_string_lossy().into_owned();
                    let scoped = bsl_metadata::ScopedFs::new(exclusions);
                    let tree: &dyn bsl_conventions::DirTree =
                        if respect_exclusions { &scoped } else { &bsl_conventions::RealFs };
                    let Some((name, path)) =
                        Self::validate_extension(&label, raw_path.clone(), tree)
                    else {
                        if respect_exclusions
                            && !exclusions.is_empty()
                            && Self::validate_extension(&label, raw_path, &bsl_conventions::RealFs)
                                .is_some()
                        {
                            *cut = true;
                        }
                        skipped.insert((raw_canonical, respect_exclusions));
                        continue;
                    };
                    let canonical = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                    if seen.contains_key(&canonical) {
                        continue;
                    }
                    let mut dirs = vec![path.clone()];
                    if raw_path != path {
                        dirs.push(raw_path);
                        if let Some(edt_desc) =
                            bsl_metadata::source_layout::edt_descriptor_in(&path, tree)
                        {
                            push_descriptor_ancestors(&mut dirs, &path, &edt_desc);
                        }
                    }
                    dirs.extend(extra_dirs);
                    if let Some(desc) =
                        bsl_metadata::source_layout::configuration_descriptor_in(&path, tree)
                    {
                        push_descriptor_ancestors(&mut dirs, &path, &desc.path);
                    }
                    node_discovery_dirs.insert(canonical.clone(), dirs);
                    seen.insert(canonical.clone(), specs.len());
                    specs.push(ExtensionNodeSpec {
                        kind: NodeKind::Extension,
                        name,
                        path,
                        canonical_path: canonical,
                        depends_on: None,
                        structured: false,
                        scope: None,
                    });
                }
                Candidate::Structured(structured, raw_path) => {
                    if !raw_path.exists() {
                        return Err(TopologyError::StructuredPathMissing {
                            name: structured.name,
                            path: raw_path,
                        });
                    }
                    let Some((path, desc)) =
                        bsl_metadata::source_layout::resolve_explicit_configuration_root(
                            &raw_path,
                            &bsl_conventions::RealFs,
                        )
                    else {
                        return Err(TopologyError::StructuredNotAnExtension {
                            name: structured.name,
                            path: raw_path,
                        });
                    };
                    let canonical = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                    if let Some(&first) = seen.get(&canonical) {
                        return Err(TopologyError::DuplicatePath {
                            path: canonical,
                            first: specs[first].name.clone(),
                            second: structured.name,
                        });
                    }
                    tracing::info!(
                        name = %structured.name,
                        path = %path.display(),
                        "resolved extension"
                    );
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
                    node_discovery_dirs.insert(canonical.clone(), dirs);
                    seen.insert(canonical.clone(), specs.len());
                    specs.push(ExtensionNodeSpec {
                        kind: NodeKind::Extension,
                        name: structured.name,
                        path,
                        canonical_path: canonical,
                        depends_on: Some(structured.depends_on),
                        structured: true,
                        scope: structured.scope,
                    });
                }
            }
        }

        // External objects go after every extension so their declaration index
        // never competes with an extension's. A declared one carries a
        // user-declared identity and is strict; a discovered one is lenient the
        // way a discovered extension is — whatever lies under the container must
        // not stop a project that loaded before the container was looked at —
        // and enters with a unique name so that it is indistinguishable from a
        // declared one afterwards.
        match &config.externals {
            None => {
                node_discovery_dirs.extend(Self::discover_externals(
                    root,
                    project_default,
                    exclusions,
                    cut,
                    &mut specs,
                    &mut seen,
                    external_discovery_rejections,
                ));
            }
            Some(list) => Self::declare_externals(
                root,
                list,
                external_owners,
                project_default,
                &mut specs,
                &mut seen,
                &mut node_discovery_dirs,
            )?,
        }
        let mut extra_external_added = None;
        if let Some(extra_dir) = config.extra_external.as_deref() {
            let scoped = bsl_metadata::ScopedFs::new(exclusions);
            let (path, kind, object) =
                classify_external_root(extra_dir, &scoped).map_err(|problem| {
                    let name = extra_dir
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| extra_dir.display().to_string());
                    external_problem_into_error(problem, name, extra_dir.to_path_buf())
                })?;
            let canonical = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if !seen.contains_key(&canonical) {
                let name = extra_dir
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| object.clone());
                let object_key = stdx::case::fold_lower_per_char(&object);
                let existing_tree: &dyn bsl_conventions::DirTree =
                    if config.externals.is_some() { &bsl_conventions::RealFs } else { &scoped };
                for existing in specs.iter().filter(|spec| spec.kind == NodeKind::External(kind)) {
                    if let Ok((_, _, existing_object)) =
                        classify_external_root(&existing.path, existing_tree)
                    {
                        if stdx::case::fold_lower_per_char(&existing_object) == object_key {
                            return Err(TopologyError::ExternalObjectNameDuplicate {
                                object: existing_object,
                                first: existing.name.clone(),
                                second: name,
                            });
                        }
                    }
                }
                let mut dirs = vec![path.clone()];
                if extra_dir != path {
                    dirs.push(extra_dir.to_path_buf());
                }
                if let Some(desc_path) =
                    bsl_metadata::external_object::external_object_xml(&path, &scoped)
                {
                    push_descriptor_ancestors(&mut dirs, &path, &desc_path);
                }
                node_discovery_dirs.insert(canonical.clone(), dirs);
                extra_external_added = Some(canonical.clone());
                specs.push(ExtensionNodeSpec {
                    kind: NodeKind::External(kind),
                    name,
                    path,
                    canonical_path: canonical,
                    depends_on: None,
                    structured: true,
                    scope: None,
                });
            }
        }
        Ok((specs, node_discovery_dirs, extra_external_added))
    }

    /// Parent directory inside `root` holding sibling EDT projects of `base_config_path`,
    /// together with the canonicalized workspace root, canonicalized base project directory,
    /// and the base project's configured directory name. Rejects any `base_config_path`
    /// whose scanned parent directory physically lies outside `root`.
    pub(super) fn edt_sibling_search_dir(
        root: &Path,
        base_config_path: Option<&Path>,
    ) -> Option<(PathBuf, PathBuf, PathBuf, String)> {
        let base_path = base_config_path?;
        let base_project_dir = if base_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("src"))
        {
            base_path.parent().unwrap_or(base_path)
        } else {
            base_path
        };
        let search_parent = base_project_dir.parent()?;
        let root_canonical = std::fs::canonicalize(root).ok()?;
        let search_parent_canonical = std::fs::canonicalize(search_parent).ok()?;
        if !search_parent_canonical.starts_with(&root_canonical) {
            return None;
        }
        let base_canonical = std::fs::canonicalize(base_project_dir).ok()?;
        let base_project_name = base_project_dir
            .file_name()
            .or_else(|| base_canonical.file_name())?
            .to_str()?
            .to_owned();
        Some((search_parent.to_path_buf(), root_canonical, base_canonical, base_project_name))
    }

    /// Zero-config extension discovery: the first conventional extensions directory
    /// that exists wins, contributing each of its immediate child directories as a
    /// candidate (later validated for `Configuration.xml` or `Configuration/Configuration.mdo`).
    /// When no conventional directory exists and the base configuration lives inside an
    /// EDT project directory under `root`, falls back to sibling EDT projects whose
    /// `DT-INF/PROJECT.PMF` declares `Base-Project` matching the base project directory.
    fn auto_discover_extensions(
        root: &Path,
        base_config_path: Option<&Path>,
        exclusions: &ExcludedPaths,
        cut: &mut bool,
    ) -> Vec<(PathBuf, Vec<PathBuf>)> {
        for parent in ["src/cfe", "cfe", "Расширения"] {
            if root.join(parent).is_dir() {
                let found = expand_extension_glob(root, &format!("{parent}/*"), exclusions, cut);
                tracing::info!(parent, count = found.len(), "auto-discovered extension candidates");
                return found
                    .into_iter()
                    .map(|(path, container)| (path, vec![container]))
                    .collect();
            }
        }
        let Some((search_parent, root_canonical, base_canonical, base_project_name)) =
            Self::edt_sibling_search_dir(root, base_config_path)
        else {
            return Vec::new();
        };
        let scoped = bsl_metadata::ScopedFs::new(exclusions);
        let mut found = Vec::new();
        let Ok(entries) = std::fs::read_dir(&search_parent) else {
            return Vec::new();
        };
        for entry in entries.flatten() {
            let candidate = entry.path();
            if !candidate.is_dir() || exclusions.is_excluded_resolved(&candidate) {
                continue;
            }
            if candidate.to_str().is_none() {
                continue;
            }
            let Ok(cand_canonical) = std::fs::canonicalize(&candidate) else {
                continue;
            };
            if cand_canonical == base_canonical || !cand_canonical.starts_with(&root_canonical) {
                continue;
            }
            if !edt_sibling_manifest_within_root(&candidate, &scoped, &root_canonical) {
                continue;
            }
            let Some(declared_base) =
                bsl_metadata::source_layout::read_edt_project_base_project_in(&candidate, &scoped)
            else {
                continue;
            };
            if !stdx::case::eq_ignore_case(&declared_base, &base_project_name) {
                continue;
            }
            if let Some((resolved, _)) =
                bsl_metadata::source_layout::resolve_explicit_configuration_root(
                    &candidate, &scoped,
                )
            {
                let Ok(resolved_canonical) = std::fs::canonicalize(&resolved) else {
                    continue;
                };
                if !resolved_canonical.starts_with(&root_canonical) {
                    continue;
                }
                let Some(desc) =
                    bsl_metadata::source_layout::configuration_descriptor_in(&resolved, &scoped)
                else {
                    continue;
                };
                if !std::fs::canonicalize(&desc.path).is_ok_and(|c| c.starts_with(&root_canonical))
                {
                    continue;
                }
                if configuration_kind_in(&resolved, &scoped) == ConfigurationKind::Extension {
                    let mut extra_dirs = vec![search_parent.clone()];
                    if let Some(dt_inf) = bsl_conventions::find_child_ci_in(
                        &scoped,
                        &candidate,
                        bsl_conventions::ConventionalName::DtInf.canonical(),
                    ) {
                        extra_dirs.push(dt_inf);
                    }
                    found.push((candidate, extra_dirs));
                }
            }
        }
        found.sort_by(|a, b| a.0.cmp(&b.0));
        if !found.is_empty() {
            tracing::info!(
                base_project = %base_project_name,
                count = found.len(),
                "auto-discovered EDT sibling extensions via project manifest"
            );
        }
        found
    }

    fn validate_extension(
        ext_path_str: &str,
        path: PathBuf,
        tree: &dyn bsl_conventions::DirTree,
    ) -> Option<(String, PathBuf)> {
        if !path.exists() {
            tracing::warn!(path = %path.display(), "extension path not found, skipping");
            return None;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| ext_path_str.to_string());
        let Some((resolved_path, _)) =
            bsl_metadata::source_layout::resolve_explicit_configuration_root(&path, tree)
        else {
            tracing::warn!(
                path = %path.display(),
                "extension has no Configuration.xml or Configuration/Configuration.mdo, skipping"
            );
            return None;
        };
        tracing::info!(name = %name, path = %resolved_path.display(), "resolved extension");
        Some((name, resolved_path))
    }
}

/// Expands an `extensions` entry whose final path segment contains `*`
/// (e.g. `src/cfe/*` or `src/cfe/БУС_*`) into every immediate child directory
/// of the parent that matches the wildcard. The wildcard is only honoured in
/// the last segment; results are sorted for deterministic source-root ordering.
///
/// An excluded parent is not listed at all, and an excluded child is not returned.
/// `cut` is set only for an excluded child that carries a root marker — the
/// `Configuration.xml` of an extension or the object XML at the top of an external's
/// directory — looked up by name and never descended into: a directory that merely
/// matches the pattern was never going to be a root, and treating it as one would
/// take the workspace fallback away from a project that never had another root. An
/// excluded parent is not listed, so what it held is not known and nothing is cut.
pub(super) fn expand_extension_glob(
    root: &Path,
    pattern: &str,
    exclusions: &ExcludedPaths,
    cut: &mut bool,
) -> Vec<(PathBuf, PathBuf)> {
    let normalized = pattern.replace('\\', "/");
    let (parent_rel, name_pattern) = match normalized.rsplit_once('/') {
        Some((parent, name)) => (parent, name),
        None => ("", normalized.as_str()),
    };
    // The wildcard must live solely in the final segment. This rejects a parent
    // wildcard (`src/*/Foo`) and a trailing slash (`src/cfe/*/` → empty final
    // segment), both of which would otherwise fall through to a literal `read_dir`
    // and silently resolve nothing.
    if parent_rel.contains('*') || !name_pattern.contains('*') {
        tracing::warn!(
            pattern = %pattern,
            "extension glob supports a wildcard only in the final path segment, skipping"
        );
        return Vec::new();
    }
    let parent_dir = if parent_rel.is_empty() { root.to_path_buf() } else { root.join(parent_rel) };
    if exclusions.is_excluded_resolved(&parent_dir) {
        return Vec::new();
    }
    let entries = match std::fs::read_dir(&parent_dir) {
        Ok(entries) => entries,
        Err(e) => {
            tracing::warn!(
                path = %parent_dir.display(),
                error = %e,
                "extension glob parent directory not readable, skipping"
            );
            return Vec::new();
        }
    };
    let mut matched: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| entry.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .filter(|entry| wildcard_matches(name_pattern, &entry.file_name().to_string_lossy()))
        .map(|entry| entry.path())
        .filter(|path| {
            let excluded = exclusions.is_excluded_resolved(path);
            *cut |= excluded && carries_root_marker(path);
            !excluded
        })
        .collect();
    matched.sort();
    matched.into_iter().map(|path| (path, parent_dir.clone())).collect()
}

/// Whether `dir` names a root by its own marker file: `Configuration.xml` inside it,
/// or the object XML an exported external keeps at its top. Only the names directly
/// in `dir` are listed; nothing below it is read.
fn carries_root_marker(dir: &Path) -> bool {
    bsl_metadata::source_layout::resolve_explicit_configuration_root(dir, &bsl_conventions::RealFs)
        .is_some()
        || bsl_metadata::external_object::resolve_external_object_descriptor_in(
            dir,
            &bsl_conventions::RealFs,
        )
        .is_some()
        || std::fs::read_dir(dir).is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                entry.file_type().is_ok_and(|t| t.is_file())
                    && bsl_conventions::has_extension(&entry.path(), bsl_conventions::XML_EXTENSION)
            })
        })
}

/// Case-insensitive single-segment wildcard match where `*` matches any run of
/// characters (including empty). Supports multiple `*` (e.g. `*_UT`, `БУС_*`).
pub(super) fn wildcard_matches(pattern: &str, name: &str) -> bool {
    let pat: Vec<char> = pattern.chars().flat_map(char::to_lowercase).collect();
    let text: Vec<char> = name.chars().flat_map(char::to_lowercase).collect();
    let (mut p, mut t) = (0usize, 0usize);
    let (mut star, mut star_t) = (None, 0usize);
    while t < text.len() {
        if p < pat.len() && pat[p] == '*' {
            star = Some(p);
            star_t = t;
            p += 1;
        } else if p < pat.len() && pat[p] == text[t] {
            p += 1;
            t += 1;
        } else if let Some(sp) = star {
            p = sp + 1;
            star_t += 1;
            t = star_t;
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == '*' {
        p += 1;
    }
    p == pat.len()
}
