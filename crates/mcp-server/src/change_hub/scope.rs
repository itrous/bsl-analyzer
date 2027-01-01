use super::*;

/// What the hub takes into work, derived from the watch targets themselves.
///
/// Two permissions, deliberately separate. A path under a SCAN ROOT may be
/// recorded, walked and re-watched. A project-config file directly in a config
/// directory may only be recorded — the name grants no right to walk, or a
/// directory that merely carries that name would be taken under recursive watch.
/// The permissions add up: in a flat project the workspace IS the scan root, so a
/// config-named directory there is walked on the ordinary rule.
#[derive(Debug, Default, Clone)]
pub(super) struct Scope {
    /// The scan roots and the subtrees punched out of them — asked, never
    /// re-implemented: the walk decides the same pair of inputs with the same type,
    /// and a second answer here is how a file ends up walked but unwatched.
    ///
    /// Holes are the analyzer's own derived cache: by default it sits at
    /// `<workspace>/.build`, inside the recursive watch, so every index write the
    /// server performs comes back as an event about the workspace it was analyzing.
    /// Narrowing by roots alone cannot express that — the cache is not a smaller root,
    /// it is a hole inside one.
    pub(super) paths: PathScope,
    /// Directories watched non-recursively for the project-config files sitting
    /// directly in them. Not roots: the hub's own concern, and the only question asked
    /// of them is whether one IS a given file's parent.
    pub(super) config_dirs: Vec<Spellings>,
    /// Parent directories (inside the workspace) whose immediate child EDT projects
    /// may carry `DT-INF/PROJECT.PMF` (including projects created/moved in after boot).
    /// Kept separate from `config_dirs` so a stray `bsl-analyzer.toml` inside a sibling
    /// `DT-INF/` is never mistaken for the workspace's own config.
    pub(super) sibling_parents: Vec<Spellings>,
}

/// Watch targets whose relative paths have been resolved against the current
/// directory exactly ONCE, before anything is armed or compared.
///
/// A newtype rather than a convention, because forgetting the call is invisible:
/// the current directory would then be read twice from process-wide state — by the
/// scope and, later, by the backend inside `watch` — and a change in between would
/// leave the watcher armed on one tree while the scope describes another, with
/// every event from the armed tree filtered out in silence. Nothing observable
/// fails, so no test catches it; the type does. Handing the backend an
/// already-absolute path also removes that second read entirely: `watch_inner`
/// takes an absolute path as given.
/// In its own module so the fields are out of reach even here: a tuple constructor
/// visible to the rest of the file would let the resolution be skipped by writing
/// `ResolvedTargets(targets)`, which is precisely the mistake the type exists to
/// make impossible.
pub(super) mod resolved {
    use std::path::Path;

    use super::WatchTarget;

    pub(in crate::change_hub) struct ResolvedTargets {
        targets: Vec<WatchTarget>,
        complete: bool,
    }

    impl ResolvedTargets {
        /// Resolve against ONE snapshot of the current directory, taken by the
        /// caller for the whole set. Per-target reads would let a set spanning a
        /// scan root and a config directory land in two different workspaces.
        ///
        /// The join is exactly what a notify backend does to a relative target:
        /// prepend the current directory and leave the components alone.
        /// `std::path::absolute` is NOT a substitute — on Windows it goes through
        /// `GetFullPathNameW`, which resolves `..` away (`C:\foo\..\bar.rs` becomes
        /// `C:\foo\bar.rs`), while the backend keeps the component, so the watched
        /// path and the reported one would stop matching and the whole tree would go
        /// silent. On Unix it also drops `.` components, which the backend keeps.
        ///
        /// Without a snapshot (`cwd` is `None` — a deleted or unreadable current
        /// directory) a relative target is DROPPED rather than carried through
        /// relative: keeping it would hand the backend a path it resolves against
        /// its own later read of the same process-wide state, which is the very
        /// disagreement this type exists to prevent. The set then reports itself
        /// incomplete, and the caller degrades instead of claiming coverage.
        pub(in crate::change_hub) fn resolve(
            targets: Vec<WatchTarget>,
            cwd: Option<&Path>,
        ) -> Self {
            let mut complete = true;
            let targets = targets
                .into_iter()
                .filter_map(|target| {
                    if target.path.is_absolute() {
                        return Some(target);
                    }
                    let placed = cwd.map(|cwd| cwd.join(&target.path));
                    // The join is checked, not trusted. On Windows a drive-relative
                    // target (`C:src`) carries a prefix without a root, and `join`
                    // REPLACES the base with it, so the result is still relative and
                    // the backend would resolve it against its own later read of the
                    // per-drive current directory — the very race being removed here.
                    match placed.filter(|path| path.is_absolute()) {
                        Some(path) => Some(WatchTarget { path, recursive: target.recursive }),
                        None => {
                            tracing::warn!(
                                root = ?target.path,
                                "workspace change hub cannot place a relative watch root"
                            );
                            complete = false;
                            None
                        }
                    }
                })
                .collect();
            Self { targets, complete }
        }

        pub(in crate::change_hub) fn here(targets: Vec<WatchTarget>) -> Self {
            Self::resolve(targets, std::env::current_dir().ok().as_deref())
        }

        /// Whether every requested target survived resolution. `false` means the
        /// watch cannot cover what was asked for, whatever the backend then says.
        pub(in crate::change_hub) fn is_complete(&self) -> bool {
            self.complete
        }

        pub(in crate::change_hub) fn as_slice(&self) -> &[WatchTarget] {
            &self.targets
        }

        pub(in crate::change_hub) fn into_inner(self) -> Vec<WatchTarget> {
            self.targets
        }
    }
}

use resolved::ResolvedTargets;

impl Scope {
    /// Recursive targets are the scan roots; a non-recursive target is there for
    /// the project-config files that live directly in it (see
    /// [`watch_targets_for`]). Built from the DESIRED targets, not the armed ones:
    /// a root that failed to arm is still part of the scope, and its events —
    /// arriving through a covering target — must not be dropped.
    #[cfg(test)]
    pub(in crate::change_hub) fn from_targets(
        targets: &ResolvedTargets,
        excluded: &[PathBuf],
    ) -> Self {
        Self::from_targets_scoped(targets, excluded, &ExcludedPaths::default())
    }

    /// [`Self::from_targets`] with the user's `[source].exclude`, which wins over every
    /// root and is never carved back out.
    pub(in crate::change_hub) fn from_targets_scoped(
        targets: &ResolvedTargets,
        excluded: &[PathBuf],
        user_excluded: &ExcludedPaths,
    ) -> Self {
        let targets = targets.as_slice();
        let scan_roots: Vec<PathBuf> =
            targets.iter().filter(|t| t.recursive).map(|t| t.path.clone()).collect();
        let mut config_dirs: Vec<Spellings> = Vec::new();
        for t in targets.iter().filter(|t| !t.recursive) {
            let t_canon = std::fs::canonicalize(&t.path).unwrap_or_else(|_| t.path.clone());
            let is_descendant_aux = config_dirs.iter().any(|cfg| {
                !cfg.is(&t.path)
                    && !cfg.is(&t_canon)
                    && (cfg.covers(&t.path) || cfg.covers(&t_canon))
            });
            if !is_descendant_aux {
                config_dirs.push(Spellings::of(&t.path));
            }
        }
        let mut sibling_parent_paths: Vec<PathBuf> = Vec::new();
        for root in &scan_roots {
            let proj_dir = if root
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("src"))
            {
                root.parent().unwrap_or(root)
            } else {
                root
            };
            let Some(parent) = proj_dir.parent() else { continue };
            let parent_canon =
                std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
            let within_workspace =
                config_dirs.iter().any(|cfg| cfg.covers(parent) || cfg.covers(&parent_canon));
            if within_workspace && !sibling_parent_paths.iter().any(|p| p == parent) {
                sibling_parent_paths.push(parent.to_path_buf());
            }
        }
        for cfg in &config_dirs {
            for rel in ["src/cfe", "cfe", "Расширения", "src/epf", "epf", "src/erf", "erf"]
            {
                let prio = cfg.declared().join(rel);
                if prio.is_dir() && !sibling_parent_paths.iter().any(|p| p == &prio) {
                    sibling_parent_paths.push(prio);
                }
            }
        }
        let sibling_parents = sibling_parent_paths.iter().map(|p| Spellings::of(p)).collect();
        Self {
            // Rebuilt here rather than carried over, because this runs on every re-arm
            // and the roots are what changed: a root declared under the cache after the
            // hub came up is carved back out of it, instead of being dropped in silence
            // for the rest of the process.
            paths: PathScope::with_exclusions(&scan_roots, excluded, user_excluded),
            config_dirs,
            sibling_parents,
        }
    }

    #[cfg(test)]
    pub(in crate::change_hub) fn from_targets_for_test(targets: &ResolvedTargets) -> Self {
        Self::from_targets(targets, &[])
    }

    /// Whether `path` lies in a subtree the hub does not speak for.
    pub(in crate::change_hub) fn is_excluded(&self, path: &Path) -> bool {
        self.paths.is_hole(path)
    }

    /// Whether a change to `path` may be walked and taken under recursive watch.
    pub(in crate::change_hub) fn may_walk(&self, path: &Path) -> bool {
        !self.is_excluded(path) && self.paths.covers(path)
    }

    /// Whether a change to `path` may be recorded for consumers.
    pub(in crate::change_hub) fn may_record(&self, path: &Path) -> bool {
        if is_pause_signal_file(path) {
            return false;
        }
        !self.is_excluded(path) && (self.may_walk(path) || self.is_project_config(path))
    }

    /// A project-config file sitting DIRECTLY in a config directory. Decided from
    /// the name and the parent alone, never from the disk: a deleted config shapes
    /// the topology just as much as an edited one, and a predicate gated on "the
    /// file exists" would drop the removal.
    pub(in crate::change_hub) fn is_project_config(&self, path: &Path) -> bool {
        let Some(parent) = path.parent() else { return false };
        if bsl_metadata::source_layout::is_edt_project_manifest_path(path) {
            let sibling_parent = parent.parent().and_then(Path::parent);
            return sibling_parent
                .is_some_and(|sp| self.sibling_parents.iter().any(|dir| dir.is(sp)));
        }
        fn strip_src(r: &Path) -> &Path {
            if r.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("src"))
            {
                r.parent().unwrap_or(r)
            } else {
                r
            }
        }
        let is_sibling_or_config_project = |owner_root: &Path| {
            let project_dir = strip_src(owner_root);
            self.config_dirs.iter().any(|dir| dir.is(project_dir))
                || project_dir
                    .parent()
                    .is_some_and(|sp| self.sibling_parents.iter().any(|dir| dir.is(sp)))
        };
        if bsl_metadata::source_layout::is_configuration_descriptor_path(path) {
            // `<sibling_parent>/<sibling>/[src/]Configuration/Configuration.mdo` or
            // `<sibling_parent>/<sibling>/[src/]Configuration.xml`.
            let owner_root = if parent.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                bsl_conventions::conventional_of(n)
                    == Some(bsl_conventions::ConventionalName::Configuration)
            }) {
                parent.parent()
            } else {
                Some(parent)
            };
            if owner_root.is_some_and(is_sibling_or_config_project) {
                return true;
            }
        }
        if bsl_metadata::external_object::is_edt_external_descriptor_path(path) {
            // `<project>/[src/]<ExternalCollection>/<Obj>/<Obj>.mdo`.
            if parent.parent().and_then(Path::parent).is_some_and(is_sibling_or_config_project) {
                return true;
            }
        }
        if bsl_conventions::has_extension(path, bsl_conventions::XML_EXTENSION)
            && is_sibling_or_config_project(parent)
        {
            // Direct `.xml` inside a sibling/container/standalone external root
            // (`epf/P/Tool.xml`, `epf/P/Old.xml`, `standalone/src/Old.xml`, etc.).
            return true;
        }
        let named_like_a_config = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(project_model::is_project_input_file_name);
        if !named_like_a_config {
            return false;
        }
        self.config_dirs.iter().any(|dir| dir.is(parent))
    }
}
