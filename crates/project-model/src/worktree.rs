//! A session changes the disk locations of named extension nodes in a resolved project.

use std::{
    collections::HashSet,
    fs, io,
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use serde::{Deserialize, Serialize};
use stdx::{
    case::fold_lower_per_char,
    path_exclusion::{normalize_lexically, simplify_verbatim, strip_within},
};

use crate::{configuration_xml_in, ExcludedPaths, NodeId, Project};

/// The resolved session composition and its effective changes in declaration order.
#[derive(Clone, Debug)]
pub struct WorktreeProject {
    /// Uses the base project's configuration, ownership and dependency graph.
    pub project: Project,
    /// Canonically identical roots are absent.
    pub replacements: Vec<WorktreeReplacement>,
    /// All requested bindings in request order, including canonical aliases.
    pub bindings: Vec<WorktreeReplacement>,
}

/// The declared spellings are kept to detect retargeted links on both sides.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreeReplacement {
    /// Spelling of the extension name from the base project.
    pub name: String,
    /// Base extension as declared, made absolute.
    pub original: PathBuf,
    /// Physical base extension at validation time.
    pub original_canonical: PathBuf,
    /// Requested directory, made absolute relative to the project.
    pub declared: PathBuf,
    /// Physical replacement directory at validation time.
    pub canonical: PathBuf,
    target_id: (u64, u64),
    original_id: (u64, u64),
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn relative_to(path: &Path, root: &Path) -> Option<PathBuf> {
    strip_within(&simplify_verbatim(path.to_owned()), &simplify_verbatim(root.to_owned()))
}

fn overlaps(first: &Path, second: &Path) -> bool {
    relative_to(first, second).is_some() || relative_to(second, first).is_some()
}

fn extension_descriptor(root: &Path, excluded: &ExcludedPaths) -> io::Result<()> {
    let descriptor = configuration_xml_in(root)
        .ok_or_else(|| invalid(format!("no Configuration.xml in {}", root.display())))?;
    let physical = descriptor.canonicalize()?;
    if relative_to(&physical, &root.canonicalize()?).is_none()
        || excluded.is_excluded_resolved(&descriptor)
    {
        return Err(invalid(format!(
            "Configuration.xml is outside the permitted extension at {}",
            root.display()
        )));
    }
    Ok(())
}

impl WorktreeReplacement {
    /// A scope rebind can change the base directory but must retain the target.
    pub fn same_target(&self, other: &Self) -> bool {
        self.declared == other.declared
            && self.canonical == other.canonical
            && self.target_id == other.target_id
    }

    /// Verifies that both declared directories still resolve to their admitted targets.
    pub fn validate_binding(&self) -> io::Result<()> {
        for (declared, expected) in
            [(&self.original, &self.original_canonical), (&self.declared, &self.canonical)]
        {
            if declared.canonicalize()? != *expected || !fs::metadata(expected)?.is_dir() {
                return Err(invalid(format!("extension root binding changed for {}", self.name)));
            }
        }
        Ok(())
    }

    /// Checks an existing or newly deleted file in this extension. Errors resolving an
    /// existing component (including dangling links) prevent access. Callers must also
    /// constrain the actual open to the admitted directory if a writer can race it.
    pub fn permits_path(&self, path: &Path, exclusions: &ExcludedPaths) -> io::Result<bool> {
        self.validate_binding()?;
        let Some(relative) = self.relative(path) else {
            return Ok(false);
        };
        // A missing file still belongs to the physical directory that would hold it.
        // Only genuine absence permits falling back to a parent: an unreadable or
        // dangling link cannot establish where a later open would land.
        let mut existing = path;
        let physical = loop {
            match existing.canonicalize() {
                Ok(resolved) => {
                    break resolved.join(path.strip_prefix(existing).map_err(io::Error::other)?)
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    // A dangling link is not a missing file. Query it only
                    // after canonicalization failed, so a deletion cannot
                    // invalidate a successful metadata check.
                    match fs::symlink_metadata(existing) {
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {
                            existing = existing.parent().ok_or(error)?;
                        }
                        Ok(meta) if !meta.file_type().is_symlink() => {
                            return Err(io::Error::new(io::ErrorKind::Interrupted, error));
                        }
                        Ok(_) => return Err(error),
                        Err(other) => return Err(other),
                    }
                }
                Err(error) => return Err(error),
            }
        };
        Ok(self.permits_resolution(path, &relative, &physical, exclusions))
    }

    /// Returns the suffix under either the declared or the physical target root.
    /// This classifies an address; access checks must still reject traversal and
    /// apply exclusions and physical boundaries.
    pub fn relative_path(&self, path: &Path) -> Option<PathBuf> {
        relative_to(path, &self.declared).or_else(|| relative_to(path, &self.canonical))
    }

    /// Whether a base input's address is under either spelling of the replaced root.
    pub fn covers_original(&self, path: &Path) -> bool {
        relative_to(path, &self.original).is_some()
            || relative_to(path, &self.original_canonical).is_some()
    }

    fn relative(&self, path: &Path) -> Option<PathBuf> {
        self.relative_path(path)
            .filter(|relative| relative.components().all(|c| matches!(c, Component::Normal(_))))
    }

    fn permits_resolution(
        &self,
        path: &Path,
        relative: &Path,
        physical: &Path,
        exclusions: &ExcludedPaths,
    ) -> bool {
        let Some(physical_relative) = relative_to(physical, &self.canonical) else {
            return false;
        };
        !exclusions.is_excluded_resolved(path)
            && !exclusions.is_excluded(&simplify_verbatim(physical.to_owned()))
            && !exclusions.is_excluded_resolved(&self.original.join(relative))
            && !exclusions.is_excluded_resolved(&self.original.join(physical_relative))
    }
}

/// Read-only access to one admitted replacement directory. Clones share a pinned
/// directory handle, including during delayed reads by an analysis snapshot.
#[derive(Clone, Debug)]
pub struct WorktreeRootReader(std::sync::Arc<ReaderRoot>);

#[derive(Debug)]
struct ReaderRoot {
    lost: AtomicBool,
    dir: cap_std::fs::Dir,
    original_dir: Option<cap_std::fs::Dir>,
    binding: WorktreeReplacement,
    exclusions: ExcludedPaths,
}

impl WorktreeRootReader {
    /// Pins the physical directory after validating the declared root bindings.
    pub fn new(binding: &WorktreeReplacement, exclusions: &ExcludedPaths) -> io::Result<Self> {
        binding.validate_binding()?;
        let dir = pin_directory(&binding.canonical)?;
        let original_dir = (binding.canonical != binding.original_canonical)
            .then(|| pin_directory(&binding.original_canonical))
            .transpose()?;
        if directory_id(&dir)? != binding.target_id
            || original_dir.as_ref().map(directory_id).transpose()?.unwrap_or(binding.target_id)
                != binding.original_id
        {
            return Err(invalid("worktree directory replaced before admission"));
        }
        binding.validate_binding()?;
        Ok(Self(std::sync::Arc::new(ReaderRoot {
            lost: AtomicBool::new(false),
            dir,
            original_dir,
            binding: binding.clone(),
            exclusions: exclusions.clone(),
        })))
    }

    /// Pins an unmodified source root of the admitted workspace for deferred reads.
    pub fn for_shared(root: &Path, exclusions: &ExcludedPaths) -> io::Result<Self> {
        let declared = std::path::absolute(root)?;
        if exclusions.is_excluded_resolved(&declared) {
            return Err(denied());
        }
        let canonical = declared.canonicalize()?;
        let identity = physical_id(&canonical)?;
        Self::new(
            &WorktreeReplacement {
                name: declared.display().to_string(),
                original_id: identity,
                target_id: identity,
                original: declared.clone(),
                original_canonical: canonical.clone(),
                declared,
                canonical,
            },
            exclusions,
        )
    }

    /// Classifies an address under either spelling of this pinned source root.
    pub fn covers(&self, path: &Path) -> bool {
        self.0.binding.relative_path(path).is_some()
    }

    /// Opens a regular file whose declared and physical locations are both permitted,
    /// waiting for any active source pause covering the file or its pinned root.
    pub fn open(&self, path: &Path) -> io::Result<fs::File> {
        let watched = self.watched_paths(path);
        stdx::read_gate::open_with_settled(&watched, || self.open_raw(path))
    }

    /// Opens a regular file unless a source pause is currently in force for it or its root.
    pub fn open_unless_paused(&self, path: &Path) -> io::Result<Option<fs::File>> {
        let watched = self.watched_paths(path);
        stdx::read_gate::open_with_unless_paused(&watched, || self.open_raw(path))
    }

    /// Opens a regular file, waiting for any active source pause until `cancelled` fires.
    pub fn open_until(
        &self,
        path: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> io::Result<Option<fs::File>> {
        let watched = self.watched_paths(path);
        stdx::read_gate::open_with_until(&watched, cancelled, || self.open_raw(path))
    }

    fn watched_paths<'a>(&'a self, path: &'a Path) -> [&'a Path; 3] {
        [path, &self.0.binding.declared, &self.0.binding.canonical]
    }

    /// A link within the extension is resolved once. The subsequent open walks the
    /// resolved suffix with no-follow handles so racing links cannot redirect it.
    fn open_raw(&self, path: &Path) -> io::Result<fs::File> {
        use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
        let relative = self.permitted_relative(path)?;
        let parent = descend(&self.0.dir, relative.parent().ok_or_else(denied)?)?;
        let name = relative.file_name().ok_or_else(denied)?;
        let mut options = cap_std::fs::OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        #[cfg(target_os = "linux")]
        {
            use cap_std::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK);
        }
        if !parent.symlink_metadata(name)?.is_file() {
            return Err(denied());
        }
        let file = parent.open_with(name, &options)?;
        if !file.metadata()?.is_file() {
            return Err(denied());
        }
        self.validate_binding()?;
        Ok(file.into_std())
    }

    /// Lists child names through the same pinned directory as file reads. Callers
    /// apply exclusions and check the physical path of each child before entering it.
    pub fn read_dir(
        &self,
        path: &Path,
    ) -> io::Result<impl Iterator<Item = io::Result<std::ffi::OsString>>> {
        let relative = self.permitted_relative(path)?;
        let dir = descend(&self.0.dir, &relative)?;
        let entries = dir.entries()?;
        self.validate_binding()?;
        Ok(entries.map(|entry| entry.map(|entry| entry.file_name())))
    }

    fn permitted_relative(&self, path: &Path) -> io::Result<PathBuf> {
        let root = &self.0;
        self.validate_binding()?;
        let relative = root.binding.relative(path).ok_or_else(denied)?;
        let physical = path.canonicalize()?;
        if !root.binding.permits_resolution(path, &relative, &physical, &root.exclusions) {
            return Err(denied());
        }
        relative_to(&physical, &root.binding.canonical).ok_or_else(denied)
    }

    /// Verifies the pinned directory identity as well as both current root spellings.
    pub fn validate_binding(&self) -> io::Result<()> {
        let root = &self.0;
        if root.lost.load(Ordering::Acquire) {
            return Err(invalid("worktree binding lost; reconnect"));
        }
        // Only a failed check of the root invalidates this pin. A missing
        // member file can be created again on the very next publication.
        let check = || {
            same_directory(&root.dir, &root.binding.canonical)?;
            if let Some(dir) = &root.original_dir {
                same_directory(dir, &root.binding.original_canonical)?;
            }
            root.binding.validate_binding()
        };
        check().inspect_err(|_| root.lost.store(true, Ordering::Release))
    }
}

fn denied() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "path outside permitted worktree sources")
}

fn pin_directory(path: &Path) -> io::Result<cap_std::fs::Dir> {
    let root = path.ancestors().last().ok_or_else(|| invalid("missing physical root"))?;
    let dir = cap_std::fs::Dir::open_ambient_dir(root, cap_std::ambient_authority())?;
    descend(&dir, path.strip_prefix(root).map_err(io::Error::other)?)
}

fn directory_id(dir: &cap_std::fs::Dir) -> io::Result<(u64, u64)> {
    use cap_fs_ext::MetadataExt;
    let metadata = dir.dir_metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

fn physical_id(path: &Path) -> io::Result<(u64, u64)> {
    directory_id(&cap_std::fs::Dir::open_ambient_dir(path, cap_std::ambient_authority())?)
}

fn same_directory(pinned: &cap_std::fs::Dir, path: &Path) -> io::Result<()> {
    if directory_id(pinned)? != physical_id(path)? {
        return Err(invalid("worktree directory replaced"));
    }
    Ok(())
}

fn descend(dir: &cap_std::fs::Dir, relative: &Path) -> io::Result<cap_std::fs::Dir> {
    use cap_fs_ext::DirExt;
    let mut dir = dir.try_clone()?;
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(invalid("invalid physical worktree path"));
        };
        dir = dir.open_dir_nofollow(name)?;
    }
    Ok(dir)
}

impl Project {
    /// Constructs a session from the validated base without running source discovery.
    /// All input names must resolve to one declared extension each. Root aliases
    /// of the same extension are accepted as no-ops.
    pub fn with_worktree_extensions(
        &self,
        replacements: &[(String, PathBuf)],
    ) -> io::Result<WorktreeProject> {
        if replacements.is_empty() || self.config.extensions.is_none() {
            return Err(invalid(
                "worktree replacements require declared extensions and a non-empty list",
            ));
        }
        let mut seen = HashSet::new();
        let mut changes = Vec::<(NodeId, WorktreeReplacement)>::new();
        let mut bindings = Vec::new();
        for (name, path) in replacements {
            if path.as_os_str().is_empty() {
                return Err(invalid(format!("empty worktree path for {name}")));
            }
            let key = fold_lower_per_char(name);
            if !seen.insert(key.clone()) {
                return Err(invalid(format!("repeated worktree extension {name}")));
            }
            let mut matching = self
                .topology
                .node_ids()
                .filter(|id| fold_lower_per_char(self.topology.node(*id).name()) == key);
            let id = matching
                .next()
                .ok_or_else(|| invalid(format!("unknown worktree extension {name}")))?;
            let node = self.topology.node(id);
            if matching.next().is_some() || node.kind().is_external() {
                return Err(invalid(format!("{name} does not name one extension")));
            }
            let declared = std::path::absolute(self.root.join(path))?;
            let canonical = declared.canonicalize()?;
            let change = WorktreeReplacement {
                name: node.name().to_owned(),
                original: std::path::absolute(node.path())?,
                original_canonical: node.canonical_path().to_owned(),
                original_id: physical_id(node.canonical_path())?,
                target_id: physical_id(&canonical)?,
                declared,
                canonical,
            };
            change.validate_binding()?;
            for root in [&change.original, &change.declared] {
                if self.is_source_excluded(root) {
                    return Err(invalid(format!("excluded worktree root for {name}")));
                }
                extension_descriptor(root, &self.exclusions)?;
            }
            bindings.push(change.clone());
            if change.original_canonical != change.canonical {
                changes.push((id, change));
            }
        }

        self.validate_worktree_ownership(&changes)?;
        changes.sort_by_key(|(id, _)| id.index());
        let mut project = self.clone();
        if !changes.is_empty() {
            project.topology.replace_roots(&self.source_path().canonicalize()?, &changes);
            project.extension_paths = project
                .topology
                .nodes()
                .iter()
                .filter(|node| !node.kind().is_external())
                .map(|node| (node.name().to_owned(), node.path().to_owned()))
                .collect();
            let mut aliases = Vec::new();
            for (_, change) in &changes {
                for new in [&change.declared, &change.canonical] {
                    for old in [&change.original, &change.original_canonical] {
                        aliases
                            .push((simplify_verbatim(new.clone()), simplify_verbatim(old.clone())));
                    }
                }
            }
            project.exclusions = self.exclusions.with_root_aliases(&aliases);
            for (_, change) in &changes {
                project.node_discovery_dirs.remove(&change.original_canonical);
            }
            let scoped = bsl_metadata::ScopedFs::new(&project.exclusions);
            for (_, change) in &changes {
                let mut dirs = vec![change.declared.clone()];
                if let Some(desc) = bsl_metadata::source_layout::configuration_descriptor_in(
                    &change.declared,
                    &scoped,
                ) {
                    super::push_descriptor_ancestors(&mut dirs, &change.declared, &desc.path);
                }
                project.node_discovery_dirs.insert(change.canonical.clone(), dirs);
            }
            project.rebuild_discovery_dirs();
        }
        Ok(WorktreeProject {
            project,
            bindings,
            replacements: changes.into_iter().map(|(_, change)| change).collect(),
        })
    }
    fn validate_worktree_ownership(
        &self,
        changes: &[(NodeId, WorktreeReplacement)],
    ) -> io::Result<()> {
        // Every old root matters, including roots that will be replaced in the same
        // request: their files are still visible to the base workspace and its watcher.
        let mut roots = Vec::new();
        if let Some(base) = self.configuration_path() {
            roots.push((
                None,
                normalize_lexically(&std::path::absolute(base)?),
                base.canonicalize()?,
            ));
        }
        for id in self.topology.node_ids() {
            let node = self.topology.node(id);
            if node.path().canonicalize()? != node.canonical_path() {
                return Err(invalid(format!("source binding changed for {}", node.name())));
            }
            roots.push((
                Some(id),
                normalize_lexically(&std::path::absolute(node.path())?),
                node.canonical_path().to_owned(),
            ));
        }
        for (_, owner) in self.external_configuration_owners() {
            if let Some(owner) = owner.proven_root() {
                if owner.path.canonicalize()? != owner.canonical_path {
                    return Err(invalid("external configuration owner binding changed"));
                }
                roots.push((
                    None,
                    normalize_lexically(&std::path::absolute(&owner.path)?),
                    owner.canonical_path.clone(),
                ));
            }
        }
        for (id, change) in changes {
            let declared = normalize_lexically(&change.declared);
            let original = normalize_lexically(&change.original);
            for (root_id, old_declared, old_canonical) in &roots {
                if [old_declared, old_canonical].into_iter().any(|old| {
                    overlaps(old, &declared)
                        || overlaps(old, &change.canonical)
                        || (*root_id != Some(*id)
                            && (overlaps(old, &original)
                                || overlaps(old, &change.original_canonical)))
                }) {
                    return Err(invalid(format!("overlapping source roots for {}", change.name)));
                }
            }
            roots.push((None, declared, change.canonical.clone()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn descriptor(root: &Path) {
        fs::create_dir_all(root).unwrap();
        fs::write(root.join("Configuration.xml"), r#"<MetaDataObject><Configuration uuid="00000000-0000-0000-0000-000000000001"><Properties><Name>Sample</Name></Properties></Configuration></MetaDataObject>"#).unwrap();
    }

    fn fixture() -> (TempDir, Project) {
        let temp = stdx::test_temp::tempdir().unwrap();
        for path in ["base", "owner", "old/a", "old/b", "old/legacy", "wt/a", "wt/b", "skip"] {
            descriptor(&temp.path().join(path));
        }
        let external = temp.path().join("external");
        fs::create_dir_all(external.join("Report")).unwrap();
        fs::write(external.join("Report.xml"),r#"<MetaDataObject><ExternalReport uuid="00000000-0000-0000-0000-000000000002"><Properties><Name>Report</Name></Properties></ExternalReport></MetaDataObject>"#).unwrap();
        fs::write(
            temp.path().join("bsl-analyzer.toml"),
            r#"
[source]
root = "base"
extensions = [
  {name="ПЕРВЫЙ",path="old/a",scope="InfoBase"},
  {name="Second",path="old/b",scope="DataSeparation",dependsOn=["ПЕРВЫЙ"]},
  "old/legacy",
]
externals = [{name="Report",path="external",configuration_root="owner"}]
exclude = ["old/a/private","skip","wt/a/generated"]
exclude_globs = ["old/a/**/hidden.bsl","wt/a/**/actual.bsl"]
"#,
        )
        .unwrap();
        let base = Project::new(temp.path()).unwrap();
        (temp, base)
    }

    fn replace(base: &Project, pairs: &[(&str, &str)]) -> io::Result<WorktreeProject> {
        base.with_worktree_extensions(
            &pairs
                .iter()
                .map(|(name, path)| ((*name).into(), PathBuf::from(path)))
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn worktree_changes_only_paths_in_original_order() {
        let (temp, base) = fixture();
        let changed =
            replace(&base, &[("second", "wt/b"), ("первый", "wt/a"), ("legacy", "old/legacy")])
                .unwrap();
        assert_eq!(
            changed.replacements.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["ПЕРВЫЙ", "Second"]
        );
        assert_eq!(changed.project.configuration_path(), base.configuration_path());
        assert_eq!(
            changed.project.external_configuration_owners(),
            base.external_configuration_owners()
        );
        assert_eq!(changed.project.topology.topological_order(), base.topology.topological_order());
        assert_ne!(changed.project.topology.fingerprint(), base.topology.fingerprint());
        for (view, main) in changed.project.topology.nodes().iter().zip(base.topology.nodes()) {
            assert_eq!(view.name(), main.name());
            assert_eq!(view.kind(), main.kind());
            assert_eq!(view.closure(), main.closure());
            assert_eq!(view.depends_on(), main.depends_on());
            assert_eq!(view.sees_every_extension(), main.sees_every_extension());
            assert_eq!(view.scope(), main.scope());
        }
        assert_eq!(changed.project.extension_paths()[0].1, temp.path().join("wt/a"));
        assert_eq!(base.extension_paths()[0].1, temp.path().join("old/a"));
        let noop = replace(&base, &[("ПЕРВЫЙ", "old/./a")]).unwrap();
        assert!(noop.replacements.is_empty());
        assert_eq!(noop.project.topology.fingerprint(), base.topology.fingerprint());
        assert_eq!(
            replace(&base, &[("legacy", "wt/a")]).unwrap().project.topology.nodes()[2].scope(),
            None
        );
    }

    #[test]
    fn worktree_preserves_original_and_actual_exclusions() {
        let (temp, base) = fixture();
        let view = replace(&base, &[("первый", "wt/a")]).unwrap();
        for relative in
            ["private/file.bsl", "generated/file.xml", "modules/hidden.bsl", "modules/actual.bsl"]
        {
            let path = temp.path().join("wt/a").join(relative);
            assert!(view.project.is_source_excluded(&path), "{relative}");
            assert!(!view.replacements[0]
                .permits_path(&path, view.project.source_exclusions())
                .unwrap());
        }
        let path = temp.path().join("wt/a/not-created/file.bsl");
        assert!(view.replacements[0]
            .permits_path(&path, view.project.source_exclusions())
            .unwrap());
        assert!(!view.replacements[0]
            .permits_path(&temp.path().join("wt/b/file.bsl"), view.project.source_exclusions())
            .unwrap());
        assert!(!base.is_source_excluded(&temp.path().join("wt/a/private/file.bsl")));
    }

    #[test]
    fn worktree_rejects_bad_names_overlaps_and_invalid_roots() {
        let (temp, base) = fixture();
        descriptor(&temp.path().join("old/a/nested"));
        descriptor(&temp.path().join("external/nested"));
        descriptor(&temp.path().join("wt/a/nested"));
        for pairs in [
            vec![],
            vec![("unknown", "wt/a")],
            vec![("Report", "wt/a")],
            vec![("second", "wt/a"), ("SECOND", "wt/b")],
            vec![("second", "missing")],
            vec![("second", "wt/a/Configuration.xml")],
            vec![("second", "skip")],
            vec![("second", "owner")],
            vec![("second", "old/a/nested")],
            vec![("second", "base")],
            vec![("second", "external/nested")],
            vec![("second", "wt/a"), ("первый", "wt/a/nested")],
            vec![("second", "wt/a"), ("первый", "wt/a")],
        ] {
            assert!(replace(&base, &pairs).is_err(), "{pairs:?}");
        }
        descriptor(&temp.path().join("other/legacy"));
        let mut config = base.config.clone();
        config.extensions.as_mut().unwrap().push(crate::ExtensionDecl::Path("other/legacy".into()));
        let ambiguous = Project::with_config(temp.path(), config).unwrap();
        assert!(replace(&ambiguous, &[("LEGACY", "wt/a")]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn worktree_rechecks_aliases_and_rejects_escaping_links() {
        use std::os::unix::fs::symlink;
        let (temp, base) = fixture();
        let alias = temp.path().join("alias");
        symlink("old/a", &alias).unwrap();
        assert!(replace(&base, &[("первый", "alias")]).unwrap().replacements.is_empty());
        fs::remove_file(&alias).unwrap();
        symlink("wt/a", &alias).unwrap();
        let view = replace(&base, &[("первый", "alias")]).unwrap();
        let pin = WorktreeRootReader::new(&view.replacements[0], view.project.source_exclusions())
            .unwrap();
        symlink(temp.path().join("base"), alias.join("escape")).unwrap();
        assert!(!view.replacements[0]
            .permits_path(&alias.join("escape/Configuration.xml"), view.project.source_exclusions())
            .unwrap());
        symlink("missing", alias.join("dangling")).unwrap();
        assert!(view.replacements[0]
            .permits_path(&alias.join("dangling/file.bsl"), view.project.source_exclusions())
            .is_err());
        fs::remove_file(&alias).unwrap();
        symlink("wt/b", &alias).unwrap();
        assert!(view.replacements[0].validate_binding().is_err());
        assert!(pin.open(&alias.join("Configuration.xml")).is_err());
        fs::remove_file(&alias).unwrap();
        symlink("wt/a", &alias).unwrap();
        assert!(pin.clone().validate_binding().is_err(), "a lost pin must stay invalid");
        assert!(pin.open(&alias.join("Configuration.xml")).is_err());
        let next = WorktreeRootReader::new(&view.replacements[0], view.project.source_exclusions())
            .unwrap();
        assert!(next.open(&alias.join("Configuration.xml")).is_ok());
        let target = temp.path().join("wt/a/Configuration.xml");
        fs::remove_file(&target).unwrap();
        symlink(temp.path().join("base/Configuration.xml"), target).unwrap();
        assert!(replace(&base, &[("первый", "wt/a")]).is_err());
    }

    #[test]
    fn worktree_reader_restricts_shared_files_to_the_pinned_root() {
        let (temp, project) = fixture();
        let base = temp.path().join("base");
        let reader = WorktreeRootReader::for_shared(&base, project.source_exclusions()).unwrap();
        assert!(reader.covers(&base.join("Configuration.xml")));
        assert!(reader.open(&base.join("Configuration.xml")).is_ok());
        assert!(!reader.covers(&temp.path().join("wt/a/Configuration.xml")));
        assert!(reader.open(&base.join("../old/a/Configuration.xml")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn worktree_reader_detects_recreated_original_extension() {
        let (temp, base) = fixture();
        let view = replace(&base, &[("первый", "wt/a")]).unwrap();
        let root = &view.replacements[0];
        let reader = WorktreeRootReader::new(root, view.project.source_exclusions()).unwrap();
        fs::rename(&root.original, temp.path().join("removed-base")).unwrap();
        descriptor(&root.original);
        assert!(reader.validate_binding().is_err());
        assert!(reader.open(&root.canonical.join("Configuration.xml")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn worktree_reader_pins_the_root_and_opens_only_permitted_regular_files() {
        use std::{io::Read, os::unix::fs::symlink};
        let (temp, base) = fixture();
        let view = replace(&base, &[("первый", "wt/a")]).unwrap();
        let reader =
            WorktreeRootReader::new(&view.replacements[0], view.project.source_exclusions())
                .unwrap();
        let root = temp.path().join("wt/a");
        assert_eq!(
            reader.read_dir(&root).unwrap().collect::<io::Result<Vec<_>>>().unwrap(),
            [std::ffi::OsString::from("Configuration.xml")]
        );
        fs::write(root.join("file.bsl"), "worktree").unwrap();
        symlink("file.bsl", root.join("alias.bsl")).unwrap();
        let mut contents = String::new();
        reader.open(&root.join("alias.bsl")).unwrap().read_to_string(&mut contents).unwrap();
        assert_eq!(contents, "worktree");
        fs::create_dir(root.join("private")).unwrap();
        fs::write(root.join("private/file.bsl"), "excluded").unwrap();
        symlink("private/file.bsl", root.join("alias-private.bsl")).unwrap();
        assert!(reader.open(&root.join("alias-private.bsl")).is_err());
        symlink(temp.path().join("base/Configuration.xml"), root.join("escape.xml")).unwrap();
        assert!(reader.open(&root.join("escape.xml")).is_err());
        symlink(temp.path().join("base"), root.join("escape-dir")).unwrap();
        assert!(reader.read_dir(&root.join("escape-dir")).is_err());
        assert!(reader.read_dir(&root.join("private")).is_err());
        fs::rename(&root, temp.path().join("removed-root")).unwrap();
        descriptor(&root);
        fs::write(root.join("file.bsl"), "replacement").unwrap();
        assert!(reader.open(&root.join("file.bsl")).is_err());
    }

    #[test]
    fn worktree_replacement_updates_discovery_dirs() {
        let (temp, base) = fixture();
        let view = replace(&base, &[("первый", "wt/a")]).unwrap();
        let p = &view.project;
        assert!(p.source_roots().contains(&temp.path().join("wt/a")));
        assert!(p.discovery_dirs().contains(&temp.path().join("wt/a")));
        assert!(!p.discovery_dirs().contains(&temp.path().join("old/a")));
    }
}
