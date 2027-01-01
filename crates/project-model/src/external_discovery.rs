use std::path::{Path, PathBuf};

use crate::{
    classify_external_root, edt_sibling_manifest_within_root, expand_extension_glob,
    external_problem_into_error, external_problem_reason, push_descriptor_ancestors, ExcludedPaths,
    ExtensionNodeSpec, ExternalConfigurationOwner, ExternalDecl, ExternalDiscoveryRejection,
    ExternalDiscoveryRejectionReason, ExternalObjectKind, NodeDiscoveryDirs, NodeKind, Project,
    TopologyError,
};

impl Project {
    pub(super) fn declare_externals(
        root: &Path,
        list: &[ExternalDecl],
        external_owners: &[(PathBuf, ExternalConfigurationOwner)],
        project_default: Option<&Path>,
        specs: &mut Vec<ExtensionNodeSpec>,
        seen: &mut std::collections::HashMap<PathBuf, usize>,
        node_discovery_dirs: &mut NodeDiscoveryDirs,
    ) -> Result<(), TopologyError> {
        // A name is ambiguous within one owner. Only distinct explicit owners
        // establish that two same-named exports belong to different scopes.
        struct SeenObject {
            declaration: usize,
            name: String,
            owner: Option<PathBuf>,
        }
        let mut seen_objects: std::collections::HashMap<
            (ExternalObjectKind, String),
            Vec<SeenObject>,
        > = std::collections::HashMap::new();
        for decl in list {
            let raw_path = root.join(&decl.path);
            if !raw_path.is_dir() {
                return Err(TopologyError::ExternalPathMissing {
                    name: decl.name.clone(),
                    path: raw_path,
                });
            }
            let (path, kind, object) = classify_external_root(&raw_path, &bsl_conventions::RealFs)
                .map_err(|problem| {
                    external_problem_into_error(problem, decl.name.clone(), raw_path.clone())
                })?;
            let canonical = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if let Some(&first) = seen.get(&canonical) {
                return Err(TopologyError::DuplicatePath {
                    path: canonical,
                    first: specs[first].name.clone(),
                    second: decl.name.clone(),
                });
            }
            let object_key = (kind, stdx::case::fold_lower_per_char(&object));
            let owner =
                external_owners.iter().find(|(root, _)| root == &path).map(|(_, owner)| owner);
            let proven_owner = owner
                .and_then(ExternalConfigurationOwner::proven_root)
                .map(|root| root.canonical_path.clone());
            if let Some(previous) = seen_objects.get(&object_key).and_then(|entries| {
                entries.iter().find(|previous| {
                    proven_owner.is_none()
                        || previous.owner.is_none()
                        || previous.owner == proven_owner
                })
            }) {
                return Err(TopologyError::ExternalObjectNameDuplicate {
                    object: previous.name.clone(),
                    first: specs[previous.declaration].name.clone(),
                    second: decl.name.clone(),
                });
            }
            seen_objects.entry(object_key).or_default().push(SeenObject {
                declaration: specs.len(),
                name: object,
                owner: proven_owner.clone(),
            });
            let selected_is_foreign = proven_owner.as_deref().is_some_and(|selected| {
                project_default.and_then(|path| std::fs::canonicalize(path).ok()).as_deref()
                    != Some(selected)
            });
            let depends_on = if selected_is_foreign {
                if decl.depends_on.as_ref().is_some_and(|deps| !deps.is_empty()) {
                    return Err(TopologyError::InvalidExternalConfigurationOwner {
                        name: decl.name.clone(),
                        reason: "extension dependencies belong to the project's main configuration"
                            .into(),
                    });
                }
                Some(Vec::new())
            } else {
                decl.depends_on.clone()
            };
            tracing::info!(name = %decl.name, path = %path.display(), ?kind, "resolved external");
            let mut dirs = vec![path.clone()];
            if raw_path != path {
                dirs.push(raw_path);
            }
            if let Some(desc_path) =
                bsl_metadata::external_object::external_object_xml(&path, &bsl_conventions::RealFs)
            {
                push_descriptor_ancestors(&mut dirs, &path, &desc_path);
            }
            node_discovery_dirs.insert(canonical.clone(), dirs);
            seen.insert(canonical.clone(), specs.len());
            specs.push(ExtensionNodeSpec {
                kind: NodeKind::External(kind),
                name: decl.name.clone(),
                path,
                canonical_path: canonical,
                depends_on,
                structured: true,
                scope: None,
            });
        }
        Ok(())
    }

    /// Zero-config discovery of external objects. Every candidate the topology
    /// would refuse is skipped here with a warning instead: a directory that is
    /// not one export, an empty directory name, an object already exported by an
    /// accepted candidate, or a directory name already taken by any root — the
    /// topology's name table treats a collision with a structured name as an
    /// error, and a discovered directory the user never declared must not raise
    /// one. What remains has a unique name and is a structured node.
    pub(super) fn discover_externals(
        root: &Path,
        base_config_path: Option<&Path>,
        exclusions: &ExcludedPaths,
        cut: &mut bool,
        specs: &mut Vec<ExtensionNodeSpec>,
        seen: &mut std::collections::HashMap<PathBuf, usize>,
        rejections: &mut Vec<ExternalDiscoveryRejection>,
    ) -> NodeDiscoveryDirs {
        let mut node_discovery_dirs = NodeDiscoveryDirs::new();
        let mut taken_names: std::collections::HashMap<String, usize> = specs
            .iter()
            .enumerate()
            .map(|(idx, spec)| (stdx::case::fold_lower_per_char(&spec.name), idx))
            .collect();
        let mut seen_objects: std::collections::HashMap<(ExternalObjectKind, String), usize> =
            std::collections::HashMap::new();
        let scoped = bsl_metadata::ScopedFs::new(exclusions);
        for (candidate, extra_dirs) in
            Self::auto_discover_externals(root, base_config_path, exclusions, cut)
        {
            let (path, kind, object) = match classify_external_root(&candidate, &scoped) {
                Ok(classified) => classified,
                Err(problem) => {
                    let excluded_hidden = !exclusions.is_empty()
                        && (has_excluded_external_export(&candidate, exclusions)
                            || matches!(
                                &problem,
                                bsl_metadata::ExternalRootProblem::ObjectDirMissing { object }
                                    if exclusions.is_excluded_resolved(&candidate.join(object))
                                        && candidate.join(object).is_dir()
                            ));
                    if excluded_hidden {
                        *cut = true;
                        continue;
                    }
                    rejections.push(ExternalDiscoveryRejection {
                        relative_path: candidate
                            .strip_prefix(root)
                            .unwrap_or(&candidate)
                            .to_path_buf(),
                        reason: external_problem_reason(&problem),
                    });
                    continue;
                }
            };
            if exclusions.is_excluded_resolved(&path) {
                *cut = true;
                continue;
            }
            let name = candidate
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| object.clone());
            if name.trim().is_empty() {
                rejections.push(ExternalDiscoveryRejection {
                    relative_path: candidate.strip_prefix(root).unwrap_or(&candidate).to_path_buf(),
                    reason: ExternalDiscoveryRejectionReason::EmptyName,
                });
                continue;
            }
            let canonical = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if seen.contains_key(&canonical) {
                rejections.push(ExternalDiscoveryRejection {
                    relative_path: candidate.strip_prefix(root).unwrap_or(&candidate).to_path_buf(),
                    reason: ExternalDiscoveryRejectionReason::AlreadyRoot,
                });
                continue;
            }
            let folded_name = stdx::case::fold_lower_per_char(&name);
            if taken_names.contains_key(&folded_name) {
                rejections.push(ExternalDiscoveryRejection {
                    relative_path: candidate.strip_prefix(root).unwrap_or(&candidate).to_path_buf(),
                    reason: ExternalDiscoveryRejectionReason::RootNameCollision,
                });
                continue;
            }
            let object_key = (kind, stdx::case::fold_lower_per_char(&object));
            if seen_objects.contains_key(&object_key) {
                rejections.push(ExternalDiscoveryRejection {
                    relative_path: candidate.strip_prefix(root).unwrap_or(&candidate).to_path_buf(),
                    reason: ExternalDiscoveryRejectionReason::DuplicateObject,
                });
                continue;
            }
            tracing::info!(name = %name, path = %path.display(), ?kind, "discovered external");
            let mut dirs = vec![path.clone()];
            if candidate != path {
                dirs.push(candidate);
            }
            dirs.extend(extra_dirs);
            if let Some(desc_path) =
                bsl_metadata::external_object::external_object_xml(&path, &scoped)
            {
                push_descriptor_ancestors(&mut dirs, &path, &desc_path);
            }
            node_discovery_dirs.insert(canonical.clone(), dirs);
            taken_names.insert(folded_name, specs.len());
            seen_objects.insert(object_key, specs.len());
            seen.insert(canonical.clone(), specs.len());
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
        node_discovery_dirs
    }

    /// The conventional containers of external objects. Two families, both
    /// scanned — unlike extensions, processors and reports live side by side —
    /// and within a family the first directory that exists wins. The kind of
    /// what is found comes from its XML/MDO, not from the container. Candidates
    /// come back in path order across both families, because a name collision
    /// keeps the first by path: family order would otherwise decide it when a
    /// family fell back to its bare container.
    ///
    /// Also discovers sibling EDT external projects whose `DT-INF/PROJECT.PMF`
    /// declares `Base-Project` matching the base project directory, and a
    /// standalone EDT/Designer external project opened directly at `root` when
    /// no base configuration or container exists.
    fn auto_discover_externals(
        root: &Path,
        base_config_path: Option<&Path>,
        exclusions: &ExcludedPaths,
        cut: &mut bool,
    ) -> Vec<(PathBuf, Vec<PathBuf>)> {
        let mut found = Vec::new();
        for family in [["src/epf", "epf"], ["src/erf", "erf"]] {
            if let Some(parent) = family.into_iter().find(|parent| root.join(parent).is_dir()) {
                let parent_dir = root.join(parent);
                if exclusions.is_excluded_resolved(&parent_dir) {
                    if std::fs::read_dir(&parent_dir).is_ok_and(|entries| {
                        entries.flatten().any(|entry| {
                            let child = entry.path();
                            entry.file_type().is_ok_and(|t| t.is_dir())
                                && has_excluded_external_export(&child, exclusions)
                        })
                    }) {
                        *cut = true;
                    }
                    continue;
                }
                let candidates =
                    expand_extension_glob(root, &format!("{parent}/*"), exclusions, cut);
                tracing::info!(
                    parent,
                    count = candidates.len(),
                    "auto-discovered external candidates"
                );
                found.extend(
                    candidates.into_iter().map(|(path, container)| (path, vec![container])),
                );
            }
        }
        let scoped = bsl_metadata::ScopedFs::new(exclusions);
        if let Some((search_parent, root_canonical, base_canonical, base_project_name)) =
            base_config_path
                .filter(|p| {
                    bsl_metadata::source_layout::supports_edt_sibling_projects_in(p, &scoped)
                })
                .and_then(|p| Self::edt_sibling_search_dir(root, Some(p)))
        {
            if let Ok(entries) = std::fs::read_dir(&search_parent) {
                for entry in entries.flatten() {
                    let candidate = entry.path();
                    if !candidate.is_dir() || candidate.to_str().is_none() {
                        continue;
                    }
                    if exclusions.is_excluded_resolved(&candidate) {
                        if has_excluded_external_export(&candidate, exclusions) {
                            *cut = true;
                        }
                        continue;
                    }
                    let Ok(cand_canonical) = std::fs::canonicalize(&candidate) else {
                        continue;
                    };
                    if cand_canonical == base_canonical
                        || !cand_canonical.starts_with(&root_canonical)
                    {
                        continue;
                    }
                    if !edt_sibling_manifest_within_root(&candidate, &scoped, &root_canonical) {
                        continue;
                    }
                    let Some(declared_base) =
                        bsl_metadata::source_layout::read_edt_project_base_project_in(
                            &candidate, &scoped,
                        )
                    else {
                        continue;
                    };
                    if !stdx::case::eq_ignore_case(&declared_base, &base_project_name) {
                        continue;
                    }
                    if bsl_metadata::source_layout::resolve_explicit_configuration_root(
                        &candidate, &scoped,
                    )
                    .is_some()
                    {
                        continue;
                    }
                    if let Some((resolved, desc)) =
                        bsl_metadata::external_object::resolve_external_object_descriptor_in(
                            &candidate, &scoped,
                        )
                    {
                        if std::fs::canonicalize(&resolved)
                            .is_ok_and(|c| c.starts_with(&root_canonical))
                            && std::fs::canonicalize(&desc)
                                .is_ok_and(|c| c.starts_with(&root_canonical))
                        {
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
                    } else if !exclusions.is_empty()
                        && has_excluded_external_export(&candidate, exclusions)
                    {
                        *cut = true;
                    }
                }
            }
        }
        if found.is_empty() {
            if !exclusions.is_excluded_resolved(root) {
                match classify_external_root(root, &scoped) {
                    Ok(_) => found.push((root.to_path_buf(), Vec::new())),
                    Err(problem) if !exclusions.is_empty() => {
                        let excluded_hidden = has_excluded_external_export(root, exclusions)
                            || matches!(
                                &problem,
                                bsl_metadata::ExternalRootProblem::ObjectDirMissing { object }
                                    if exclusions.is_excluded_resolved(&root.join(object))
                                        && root.join(object).is_dir()
                            );
                        if excluded_hidden {
                            *cut = true;
                        }
                    }
                    Err(_) => {}
                }
            } else if !exclusions.is_empty() && has_excluded_external_export(root, exclusions) {
                *cut = true;
            }
        }
        found.sort_by(|a, b| a.0.cmp(&b.0));
        found.dedup_by(|a, b| a.0 == b.0);
        found
    }
}

/// Whether `dir` holds a real external export whose descriptor or directory was
/// hidden by `exclusions`, without opening paused excluded files and without
/// treating unrelated XML files (even with a same-named directory like `build.xml`
/// + `build/`) as 1C exports.
fn has_excluded_external_export(dir: &Path, exclusions: &ExcludedPaths) -> bool {
    let Some((resolved, desc)) =
        bsl_metadata::external_object::resolve_external_object_descriptor_in(
            dir,
            &bsl_conventions::RealFs,
        )
    else {
        return false;
    };
    let is_mdo = bsl_conventions::has_extension(&desc, bsl_conventions::MDO_EXTENSION);
    if is_mdo {
        if exclusions.is_excluded_resolved(&resolved) || exclusions.is_excluded_resolved(&desc) {
            return true;
        }
        return classify_external_root(dir, &bsl_conventions::RealFs).is_ok();
    }
    if !desc.file_stem().is_some_and(|stem| resolved.join(stem).is_dir()) {
        return false;
    }
    if stdx::read_gate::is_paused(&desc) {
        return false;
    }
    classify_external_root(dir, &bsl_conventions::RealFs).is_ok()
}
