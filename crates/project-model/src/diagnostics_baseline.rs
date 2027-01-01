use std::fmt;
use std::path::{Path, PathBuf};

use bsl_config::{
    DiagnosticsBaselineDependencyScope, DiagnosticsBaselinePartition,
    DiagnosticsBaselinePartitionIdentity, DiagnosticsBaselinePartitionPlan,
    DiagnosticsBaselinePartitionPolicy, DiagnosticsBaselineProjectExtension,
    DiagnosticsBaselineProjectExternal, DiagnosticsBaselineProjectScope,
    DiagnosticsBaselineRootOwner, DiagnosticsBaselineSelection,
};

use crate::{
    configuration_xml_in_tree, diagnostics_baseline_fs, DiagnosticsBaselineGroupConfig, Project,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDiagnosticsBaseline {
    pub path: PathBuf,
    pub project_path: String,
    pub scope: DiagnosticsBaselineProjectScope,
    pub mode: DiagnosticsBaselineProjectMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiagnosticsBaselineProjectMode {
    Legacy,
    Partitioned { groups: Vec<DiagnosticsBaselineGroupConfig>, include: Option<Vec<String>> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiagnosticsBaselineProjectError {
    CannotResolve { path: PathBuf, message: String },
    OutsideProject(PathBuf),
    Symlink(PathBuf),
    NotAFile(PathBuf),
    NonUtf8(PathBuf),
    PathCollision(String),
    InvalidConfig(String),
    LegacyExtension(String),
    InvalidGroup(String),
}

impl fmt::Display for DiagnosticsBaselineProjectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CannotResolve { path, message } => {
                write!(f, "cannot resolve {}: {message}", path.display())
            }
            Self::OutsideProject(path) => {
                write!(f, "path is outside the project: {}", path.display())
            }
            Self::Symlink(path) => {
                write!(f, "diagnostics baseline target is a symlink: {}", path.display())
            }
            Self::NotAFile(path) => {
                write!(f, "diagnostics baseline target is not a file: {}", path.display())
            }
            Self::NonUtf8(path) => write!(f, "project path is not valid UTF-8: {}", path.display()),
            Self::PathCollision(path) => write!(f, "project roots collide at: {path}"),
            Self::InvalidConfig(message) => {
                write!(f, "invalid diagnostics baseline config: {message}")
            }
            Self::LegacyExtension(name) => write!(
                f,
                "partitioned diagnostics baseline requires a structured extension entry: {name}"
            ),
            Self::InvalidGroup(message) => {
                write!(f, "invalid diagnostics baseline group: {message}")
            }
        }
    }
}

impl std::error::Error for DiagnosticsBaselineProjectError {}

impl Project {
    pub fn diagnostics_baseline(
        &self,
    ) -> Result<Option<ResolvedDiagnosticsBaseline>, DiagnosticsBaselineProjectError> {
        let Some(config) = self.config.diagnostics.baseline.as_ref() else {
            return Ok(None);
        };
        let (configured_path, mode) = match (&config.path, &config.directory) {
            (Some(path), None) if config.groups.is_empty() && config.include.is_none() => (
                self.config.resolve_config_path(&self.root, path),
                DiagnosticsBaselineProjectMode::Legacy,
            ),
            (None, Some(directory)) => {
                validate_partitioned_config_path(directory)?;
                if let Some(include) = &config.include {
                    if include.is_empty() {
                        return Err(DiagnosticsBaselineProjectError::InvalidConfig(
                            "include must not be empty".to_owned(),
                        ));
                    }
                    let mut seen = std::collections::HashSet::new();
                    for selector in include {
                        if !seen.insert(stdx::case::fold_lower_per_char(selector)) {
                            return Err(DiagnosticsBaselineProjectError::InvalidConfig(format!(
                                "duplicate include selector after case folding: {selector}"
                            )));
                        }
                    }
                }
                (
                    self.config.resolve_config_path(&self.root, directory),
                    DiagnosticsBaselineProjectMode::Partitioned {
                        groups: config.groups.clone(),
                        include: config.include.clone(),
                    },
                )
            }
            (Some(_), Some(_)) => {
                return Err(DiagnosticsBaselineProjectError::InvalidConfig(
                    "path and directory are mutually exclusive".to_owned(),
                ));
            }
            (Some(_), None) => {
                return Err(DiagnosticsBaselineProjectError::InvalidConfig(
                    "path cannot be combined with groups or include".to_owned(),
                ));
            }
            (None, None) => {
                return Err(DiagnosticsBaselineProjectError::InvalidConfig(
                    "either path or directory is required".to_owned(),
                ));
            }
        };
        let project_root = canonicalize_baseline_path(&self.root)?;
        let target = match &mode {
            DiagnosticsBaselineProjectMode::Legacy => {
                resolve_baseline_target(&configured_path, &project_root)?
            }
            DiagnosticsBaselineProjectMode::Partitioned { .. } => {
                resolve_baseline_directory(&configured_path, &project_root)?
            }
        };
        // `semantic_base_path`, not `configuration_path`: a project that is just a
        // directory of sources has no configuration but is not extension-only. Its
        // base is the workspace root, which is what published baselines already
        // record. Only a project WITH extensions and no configuration has no base.
        let source_root = match self.semantic_base_path() {
            Some(base) => {
                Some(relative_baseline_path(&canonicalize_baseline_path(base)?, &project_root)?)
            }
            None => None,
        };

        let mut seen: std::collections::HashSet<String> = source_root.iter().cloned().collect();
        let mut extensions = Vec::with_capacity(self.topology.nodes().len());
        let mut externals = Vec::new();
        for id in self.topology.topological_order() {
            let node = self.topology.node(*id);
            let path = relative_baseline_path(
                &canonicalize_baseline_path(node.canonical_path())?,
                &project_root,
            )?;
            if !seen.insert(path.clone()) {
                return Err(DiagnosticsBaselineProjectError::PathCollision(path));
            }
            let depends_on: Vec<String> = node
                .depends_on()
                .iter()
                .map(|id| self.topology.node(*id).name().to_owned())
                .collect();
            if node.kind().is_external() {
                let configuration_root = self
                    .external_owners
                    .iter()
                    .find(|(path, _)| path == node.path())
                    .and_then(|(_, owner)| owner.proven_root())
                    .map(|owner| {
                        relative_baseline_path(
                            &canonicalize_baseline_path(&owner.canonical_path)?,
                            &project_root,
                        )
                    })
                    .transpose()?;
                externals.push(DiagnosticsBaselineProjectExternal {
                    name: node.name().to_owned(),
                    path,
                    configuration_root,
                    depends_on: (!node.sees_every_extension()).then_some(depends_on),
                });
                continue;
            }
            let mut dependency_scopes: Vec<_> = node
                .closure()
                .iter()
                .map(|id| {
                    let dependency = self.topology.node(*id);
                    DiagnosticsBaselineDependencyScope {
                        name: dependency.name().to_owned(),
                        scope: dependency.scope(),
                        legacy_scope: dependency.scope().is_none().then_some(true),
                    }
                })
                .collect();
            dependency_scopes.sort_by(|left, right| {
                stdx::case::fold_lower_per_char(&left.name)
                    .cmp(&stdx::case::fold_lower_per_char(&right.name))
            });
            extensions.push(DiagnosticsBaselineProjectExtension {
                name: node.name().to_owned(),
                path,
                scope: node.scope(),
                legacy_scope: node.scope().is_none().then_some(true),
                dependency_scopes,
                depends_on,
            });
        }

        Ok(Some(ResolvedDiagnosticsBaseline {
            project_path: relative_baseline_path(&target, &project_root)?,
            path: target,
            scope: DiagnosticsBaselineProjectScope { source_root, extensions, externals },
            mode,
        }))
    }

    pub fn diagnostics_baseline_partition_plan(
        &self,
    ) -> Result<Option<DiagnosticsBaselinePartitionPlan>, DiagnosticsBaselineProjectError> {
        let Some(resolved) = self.diagnostics_baseline()? else { return Ok(None) };
        let DiagnosticsBaselineProjectMode::Partitioned { groups, include } = &resolved.mode else {
            return Ok(None);
        };
        for node in self.topology.nodes() {
            if !node.is_structured() {
                return Err(DiagnosticsBaselineProjectError::LegacyExtension(
                    node.name().to_owned(),
                ));
            }
        }

        // The nesting check takes only a CONFIGURED base — deliberately narrower
        // than the scope above. An anonymous base at the workspace root contains
        // every extension by construction, so including it would make each of them
        // look nested inside the base and reject the whole plan. An anchored `-s`
        // without a `Configuration.xml` is such a root too: it only bounds the walk.
        let scoped = bsl_metadata::ScopedFs::new(&self.exclusions);
        let configured_base = self.configuration_path().filter(|base| {
            self.config.source_anchor.as_deref() != Some(*base)
                || configuration_xml_in_tree(base, &scoped).is_some()
        });
        let mut canonical_roots = match configured_base {
            Some(base) => vec![canonicalize_baseline_path(base)?],
            None => Vec::new(),
        };
        canonical_roots.extend(
            self.topology
                .nodes()
                .iter()
                .map(|node| canonicalize_baseline_path(node.canonical_path()))
                .collect::<Result<Vec<_>, _>>()?,
        );
        for (index, left) in canonical_roots.iter().enumerate() {
            for right in canonical_roots.iter().skip(index + 1) {
                if left.starts_with(right) || right.starts_with(left) {
                    return Err(DiagnosticsBaselineProjectError::PathCollision(
                        relative_baseline_path(
                            if left.components().count() >= right.components().count() {
                                left
                            } else {
                                right
                            },
                            &canonicalize_baseline_path(&self.root)?,
                        )?,
                    ));
                }
            }
        }

        let mut group_names = std::collections::HashSet::new();
        let mut member_to_group = std::collections::HashMap::<String, String>::new();
        let mut normalized_groups = Vec::with_capacity(groups.len());
        for group in groups {
            let name = group.name.trim();
            if name.is_empty() {
                return Err(DiagnosticsBaselineProjectError::InvalidGroup(
                    "name is empty".to_owned(),
                ));
            }
            let folded_name = stdx::case::fold_lower_per_char(name);
            if !group_names.insert(folded_name) {
                return Err(DiagnosticsBaselineProjectError::InvalidGroup(format!(
                    "duplicate name after case folding: {name}"
                )));
            }
            if group.extensions.is_empty() {
                return Err(DiagnosticsBaselineProjectError::InvalidGroup(format!(
                    "{name} has no extensions"
                )));
            }
            let mut requested = std::collections::HashSet::new();
            for extension in &group.extensions {
                let folded = stdx::case::fold_lower_per_char(extension);
                if !requested.insert(folded.clone()) {
                    return Err(DiagnosticsBaselineProjectError::InvalidGroup(format!(
                        "{name} repeats extension {extension}"
                    )));
                }
                let Some(node) = self
                    .topology
                    .nodes()
                    .iter()
                    .filter(|node| !node.kind().is_external())
                    .find(|node| stdx::case::fold_lower_per_char(node.name()) == folded)
                else {
                    return Err(DiagnosticsBaselineProjectError::InvalidGroup(format!(
                        "{name} references unknown extension {extension}"
                    )));
                };
                if let Some(first) = member_to_group.insert(folded, name.to_owned()) {
                    return Err(DiagnosticsBaselineProjectError::InvalidGroup(format!(
                        "extension {} belongs to both {first} and {name}",
                        node.name()
                    )));
                }
            }
            normalized_groups.push((name.to_owned(), requested));
        }
        normalized_groups.sort_by(|left, right| left.0.cmp(&right.0));

        // The base owns a partition only when the project has one. A project without
        // it must not grow a "main" partition rooted at the workspace directory: that
        // would claim every file outside an extension for a configuration that does
        // not exist.
        let mut partitions = Vec::new();
        let mut roots = Vec::new();
        if let Some(base) = resolved.scope.source_root.clone() {
            partitions.push(partition(
                "main".to_owned(),
                DiagnosticsBaselinePartitionIdentity::Main { path: base.clone() },
            ));
            roots
                .push(DiagnosticsBaselineRootOwner { root: base, partition_id: "main".to_owned() });
        }

        for (group_name, members) in &normalized_groups {
            let id = format!("group:{group_name}");
            validate_partition_id(&id)?;
            let identity_members = resolved
                .scope
                .extensions
                .iter()
                .filter(|extension| {
                    members.contains(&stdx::case::fold_lower_per_char(&extension.name))
                })
                .cloned()
                .collect();
            partitions.push(partition(
                id.clone(),
                DiagnosticsBaselinePartitionIdentity::Group {
                    name: group_name.clone(),
                    members: identity_members,
                },
            ));
            roots.extend(
                resolved
                    .scope
                    .extensions
                    .iter()
                    .filter(|extension| {
                        members.contains(&stdx::case::fold_lower_per_char(&extension.name))
                    })
                    .map(|extension| DiagnosticsBaselineRootOwner {
                        root: extension.path.clone(),
                        partition_id: id.clone(),
                    }),
            );
        }

        for extension in &resolved.scope.extensions {
            if member_to_group.contains_key(&stdx::case::fold_lower_per_char(&extension.name)) {
                continue;
            }
            let id = format!("extension:{}", extension.name);
            validate_partition_id(&id)?;
            partitions.push(partition(
                id.clone(),
                DiagnosticsBaselinePartitionIdentity::Extension {
                    name: extension.name.clone(),
                    path: extension.path.clone(),
                    scope: extension.scope,
                    legacy_scope: extension.legacy_scope,
                    dependency_scopes: extension.dependency_scopes.clone(),
                    depends_on: extension.depends_on.clone(),
                },
            ));
            roots.push(DiagnosticsBaselineRootOwner {
                root: extension.path.clone(),
                partition_id: id,
            });
        }

        for external in &resolved.scope.externals {
            let id = format!("external:{}", external.name);
            validate_partition_id(&id)?;
            partitions.push(partition(
                id.clone(),
                DiagnosticsBaselinePartitionIdentity::External {
                    name: external.name.clone(),
                    path: external.path.clone(),
                    configuration_root: external.configuration_root.clone(),
                    depends_on: external.depends_on.clone(),
                },
            ));
            roots.push(DiagnosticsBaselineRootOwner {
                root: external.path.clone(),
                partition_id: id,
            });
        }

        partitions.sort_by(|left, right| {
            partition_sort_key(&left.id).cmp(&partition_sort_key(&right.id))
        });
        if let Some(include) = include {
            for selector in include {
                if !partitions.iter().any(|partition| partition.id == *selector) {
                    return Err(DiagnosticsBaselineProjectError::InvalidConfig(format!(
                        "include references unknown partition selector: {selector}"
                    )));
                }
            }
        }
        let selection = if include.is_some() {
            DiagnosticsBaselineSelection::Selective
        } else {
            DiagnosticsBaselineSelection::All
        };
        let enabled_partition_ids = partitions
            .iter()
            .filter(|partition| {
                include.as_ref().is_none_or(|selectors| selectors.contains(&partition.id))
            })
            .map(|partition| partition.id.clone())
            .collect::<Vec<_>>();
        let selection_bytes = serde_json::to_vec(
            &partitions
                .iter()
                .map(|partition| {
                    (
                        partition.id.clone(),
                        if enabled_partition_ids.contains(&partition.id) {
                            DiagnosticsBaselinePartitionPolicy::Baseline
                        } else {
                            DiagnosticsBaselinePartitionPolicy::Unsuppressed
                        },
                        canonical_identity(&partition.identity),
                    )
                })
                .collect::<Vec<_>>(),
        )
        .map_err(|error| DiagnosticsBaselineProjectError::InvalidConfig(error.to_string()))?;
        let mut selection_hasher = blake3::Hasher::new();
        selection_hasher.update(b"bsl-analyzer/diagnostics-baseline/selection/v1\0");
        selection_hasher.update(&selection_bytes);
        roots.sort_by(|left, right| {
            right.root.len().cmp(&left.root.len()).then(left.root.cmp(&right.root))
        });
        // Hashed over a canonical ordering: the declaration order of independent
        // extensions carries no meaning — ownership, ids and roots do not depend on it —
        // but the fingerprint would, and a reordered `bsl-analyzer.toml` would then
        // invalidate the whole published set as a scope mismatch.
        let scope_bytes = serde_json::to_vec(&canonical_scope(&resolved.scope))
            .map_err(|error| DiagnosticsBaselineProjectError::InvalidConfig(error.to_string()))?;
        let mut scope_hasher = blake3::Hasher::new();
        scope_hasher.update(b"bsl-analyzer/diagnostics-baseline/project-scope/v1\0");
        scope_hasher.update(&scope_bytes);
        Ok(Some(DiagnosticsBaselinePartitionPlan {
            project_scope: resolved.scope,
            project_scope_fingerprint: scope_hasher.finalize().to_hex().to_string(),
            selection_fingerprint: selection_hasher.finalize().to_hex().to_string(),
            partitions,
            enabled_partition_ids,
            selection,
            roots,
        }))
    }
}

fn canonicalize_baseline_path(path: &Path) -> Result<PathBuf, DiagnosticsBaselineProjectError> {
    std::fs::canonicalize(path).map_err(|error| DiagnosticsBaselineProjectError::CannotResolve {
        path: path.to_path_buf(),
        message: error.to_string(),
    })
}

fn resolve_baseline_target(
    path: &Path,
    project_root: &Path,
) -> Result<PathBuf, DiagnosticsBaselineProjectError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(DiagnosticsBaselineProjectError::Symlink(path.to_path_buf()));
            }
            if !metadata.is_file() {
                return Err(DiagnosticsBaselineProjectError::NotAFile(path.to_path_buf()));
            }
            let target = canonicalize_baseline_path(path)?;
            relative_baseline_path(&target, project_root)?;
            Ok(target)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let parent =
                path.parent().ok_or_else(|| DiagnosticsBaselineProjectError::CannotResolve {
                    path: path.to_path_buf(),
                    message: "target has no parent directory".to_owned(),
                })?;
            let file_name =
                path.file_name().ok_or_else(|| DiagnosticsBaselineProjectError::CannotResolve {
                    path: path.to_path_buf(),
                    message: "target has no file name".to_owned(),
                })?;
            let target = canonicalize_baseline_path(parent)?.join(file_name);
            relative_baseline_path(&target, project_root)?;
            Ok(target)
        }
        Err(error) => Err(DiagnosticsBaselineProjectError::CannotResolve {
            path: path.to_path_buf(),
            message: error.to_string(),
        }),
    }
}

fn resolve_baseline_directory(
    path: &Path,
    project_root: &Path,
) -> Result<PathBuf, DiagnosticsBaselineProjectError> {
    let mut ancestor = path;
    let mut suffix = Vec::new();
    while !ancestor.exists() {
        let name =
            ancestor.file_name().ok_or_else(|| DiagnosticsBaselineProjectError::CannotResolve {
                path: path.to_path_buf(),
                message: "directory has no existing ancestor".to_owned(),
            })?;
        suffix.push(name.to_owned());
        ancestor =
            ancestor.parent().ok_or_else(|| DiagnosticsBaselineProjectError::CannotResolve {
                path: path.to_path_buf(),
                message: "directory has no parent".to_owned(),
            })?;
    }
    let metadata = std::fs::symlink_metadata(ancestor).map_err(|error| {
        DiagnosticsBaselineProjectError::CannotResolve {
            path: ancestor.to_path_buf(),
            message: error.to_string(),
        }
    })?;
    if metadata.file_type().is_symlink() {
        return Err(DiagnosticsBaselineProjectError::Symlink(ancestor.to_path_buf()));
    }
    if !metadata.is_dir() {
        return Err(DiagnosticsBaselineProjectError::CannotResolve {
            path: ancestor.to_path_buf(),
            message: "ancestor is not a directory".to_owned(),
        });
    }
    let mut target = canonicalize_baseline_path(ancestor)?;
    for component in suffix.into_iter().rev() {
        target.push(component);
    }
    relative_baseline_path(&target, project_root)?;
    Ok(target)
}

fn validate_partitioned_config_path(path: &str) -> Result<(), DiagnosticsBaselineProjectError> {
    diagnostics_baseline_fs::validate_managed_path(path)
        .map(|_| ())
        .map_err(|error| DiagnosticsBaselineProjectError::InvalidConfig(error.to_string()))
}

/// The project scope in a declaration-order-independent form, for fingerprinting only.
/// The scope itself keeps topological order, which callers rely on.
pub(super) fn canonical_scope(
    scope: &DiagnosticsBaselineProjectScope,
) -> DiagnosticsBaselineProjectScope {
    let mut scope = scope.clone();
    for extension in &mut scope.extensions {
        extension.depends_on.sort();
        extension.dependency_scopes.sort_by(|left, right| {
            stdx::case::fold_lower_per_char(&left.name)
                .cmp(&stdx::case::fold_lower_per_char(&right.name))
        });
    }
    for external in &mut scope.externals {
        if let Some(depends_on) = &mut external.depends_on {
            depends_on.sort();
        }
    }
    scope.extensions.sort_by(|left, right| left.name.cmp(&right.name));
    scope.externals.sort_by(|left, right| left.name.cmp(&right.name));
    scope
}

/// The same canonicalisation for a partition identity: group members and declared
/// dependencies are sets, and their order must not move the selection fingerprint.
fn canonical_identity(
    identity: &DiagnosticsBaselinePartitionIdentity,
) -> DiagnosticsBaselinePartitionIdentity {
    let mut identity = identity.clone();
    match &mut identity {
        DiagnosticsBaselinePartitionIdentity::Main { .. }
        | DiagnosticsBaselinePartitionIdentity::External { depends_on: None, .. } => {}
        DiagnosticsBaselinePartitionIdentity::Extension {
            depends_on, dependency_scopes, ..
        } => {
            depends_on.sort();
            dependency_scopes.sort_by(|left, right| {
                stdx::case::fold_lower_per_char(&left.name)
                    .cmp(&stdx::case::fold_lower_per_char(&right.name))
            });
        }
        DiagnosticsBaselinePartitionIdentity::External { depends_on: Some(depends_on), .. } => {
            depends_on.sort()
        }
        DiagnosticsBaselinePartitionIdentity::Group { members, .. } => {
            for member in members.iter_mut() {
                member.depends_on.sort();
                member.dependency_scopes.sort_by(|left, right| {
                    stdx::case::fold_lower_per_char(&left.name)
                        .cmp(&stdx::case::fold_lower_per_char(&right.name))
                });
            }
            members.sort_by(|left, right| left.name.cmp(&right.name));
        }
    }
    identity
}

fn validate_partition_id(id: &str) -> Result<(), DiagnosticsBaselineProjectError> {
    // Counted in CHARACTERS: the id never reaches the file system — object paths are
    // built from the blake3 key and hash — so the bound is only a sanity limit on a
    // machine identifier. Counting bytes would halve it for Cyrillic, and extension
    // names in 1C configurations are Russian, so an ordinary name would be rejected.
    const MAX_CHARS: usize = 128;
    let length = id.chars().count();
    if length > MAX_CHARS {
        return Err(DiagnosticsBaselineProjectError::InvalidConfig(format!(
            "partition id is {length} characters, over the {MAX_CHARS} limit: {id}"
        )));
    }
    Ok(())
}

fn partition(
    id: String,
    identity: DiagnosticsBaselinePartitionIdentity,
) -> DiagnosticsBaselinePartition {
    let key = blake3::hash(id.as_bytes()).to_hex().to_string();
    DiagnosticsBaselinePartition { id, key, identity }
}

fn partition_sort_key(id: &str) -> (u8, &str) {
    if id == "main" {
        (0, id)
    } else if id.starts_with("group:") {
        (1, id)
    } else {
        (2, id)
    }
}

fn relative_baseline_path(
    path: &Path,
    project_root: &Path,
) -> Result<String, DiagnosticsBaselineProjectError> {
    let relative = path
        .strip_prefix(project_root)
        .map_err(|_| DiagnosticsBaselineProjectError::OutsideProject(path.to_path_buf()))?;
    relative
        .components()
        .map(|component| {
            component
                .as_os_str()
                .to_str()
                .ok_or_else(|| DiagnosticsBaselineProjectError::NonUtf8(path.to_path_buf()))
        })
        .collect::<Result<Vec<_>, _>>()
        .map(|components| components.join("/"))
}
