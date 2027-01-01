use std::path::{Path, PathBuf};

use crate::{edt_sibling_manifest_within_root, ExcludedPaths, NodeKind, Project};

impl Project {
    /// `DT-INF/PROJECT.PMF` paths of immediate sibling directories inside the
    /// workspace that can attach/detach EDT extensions via `Base-Project`.
    pub fn edt_sibling_manifest_watch_paths(&self) -> Vec<PathBuf> {
        let Some((search_parent, root_canonical, base_canonical, _)) =
            self.edt_sibling_watch_context()
        else {
            return Vec::new();
        };
        let scoped = bsl_metadata::ScopedFs::new(&self.exclusions);
        let Ok(entries) = std::fs::read_dir(&search_parent) else {
            return Vec::new();
        };
        let mut manifests = Vec::new();
        for entry in entries.flatten() {
            let candidate = entry.path();
            if !candidate.is_dir() || self.exclusions.is_excluded_resolved(&candidate) {
                continue;
            }
            let Ok(cand_canonical) = std::fs::canonicalize(&candidate) else {
                continue;
            };
            if cand_canonical == base_canonical || !cand_canonical.starts_with(&root_canonical) {
                continue;
            }
            let existing_dt_inf = bsl_conventions::find_stored_child_ci_in(
                &scoped,
                &candidate,
                bsl_conventions::ConventionalName::DtInf.canonical(),
            );
            let dt_inf = match existing_dt_inf {
                Some(dir) => {
                    if !std::fs::canonicalize(&dir).is_ok_and(|c| c.starts_with(&root_canonical)) {
                        continue;
                    }
                    dir
                }
                None => {
                    let name = candidate.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    if name.is_empty()
                        || name.starts_with('.')
                        || matches!(name, "target" | "node_modules" | "build")
                    {
                        continue;
                    }
                    candidate.join(bsl_conventions::ConventionalName::DtInf.canonical())
                }
            };
            let pmf = bsl_conventions::find_stored_child_ci_in(
                &scoped,
                &dt_inf,
                bsl_conventions::ConventionalName::ProjectPmf.canonical(),
            )
            .unwrap_or_else(|| {
                dt_inf.join(bsl_conventions::ConventionalName::ProjectPmf.canonical())
            });
            if pmf.exists()
                && !std::fs::canonicalize(&pmf).is_ok_and(|c| c.starts_with(&root_canonical))
            {
                continue;
            }
            if !self.exclusions.is_excluded_resolved(&pmf) {
                manifests.push(pmf);
            }
        }
        manifests.sort();
        manifests
    }

    /// Candidate configuration descriptor paths of immediate in-workspace sibling
    /// directories whose `DT-INF/PROJECT.PMF` currently declares `Base-Project`
    /// matching this project's base. Watching these keeps a disabled or not-yet-created
    /// sibling extension observable when its descriptor appears or recovers without
    /// touching `PROJECT.PMF`.
    pub fn edt_sibling_descriptor_watch_paths(&self) -> Vec<PathBuf> {
        let Some((search_parent, root_canonical, base_canonical, base_project_name)) =
            self.edt_sibling_watch_context()
        else {
            return Vec::new();
        };
        let scoped = bsl_metadata::ScopedFs::new(&self.exclusions);
        let Ok(entries) = std::fs::read_dir(&search_parent) else {
            return Vec::new();
        };
        let mut descriptors = Vec::new();
        for entry in entries.flatten() {
            let candidate = entry.path();
            if !candidate.is_dir() || self.exclusions.is_excluded_resolved(&candidate) {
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
            let src_dir = bsl_conventions::find_stored_child_ci_in(&scoped, &candidate, "src")
                .unwrap_or_else(|| candidate.join("src"));
            let mut root_candidates = vec![candidate.clone()];
            let src_within_root =
                std::fs::canonicalize(&src_dir).map_or(true, |c| c.starts_with(&root_canonical));
            if src_within_root {
                root_candidates.push(src_dir);
            }
            for root_candidate in root_candidates {
                let direct_xml = bsl_conventions::find_stored_child_ci_in(
                    &scoped,
                    &root_candidate,
                    bsl_conventions::ConventionalName::ConfigurationXml.canonical(),
                )
                .unwrap_or_else(|| {
                    root_candidate
                        .join(bsl_conventions::ConventionalName::ConfigurationXml.canonical())
                });
                if (!direct_xml.exists()
                    || std::fs::canonicalize(&direct_xml)
                        .is_ok_and(|c| c.starts_with(&root_canonical)))
                    && !self.exclusions.is_excluded_resolved(&direct_xml)
                {
                    descriptors.push(direct_xml);
                }
                let cfg_dir = bsl_conventions::find_stored_child_ci_in(
                    &scoped,
                    &root_candidate,
                    bsl_conventions::ConventionalName::Configuration.canonical(),
                )
                .unwrap_or_else(|| {
                    root_candidate
                        .join(bsl_conventions::ConventionalName::Configuration.canonical())
                });
                if cfg_dir.exists()
                    && !std::fs::canonicalize(&cfg_dir)
                        .is_ok_and(|c| c.starts_with(&root_canonical))
                {
                    continue;
                }
                let mdo = bsl_conventions::find_stored_child_ci_in(
                    &scoped,
                    &cfg_dir,
                    bsl_conventions::ConventionalName::ConfigurationMdo.canonical(),
                )
                .unwrap_or_else(|| {
                    cfg_dir.join(bsl_conventions::ConventionalName::ConfigurationMdo.canonical())
                });
                if (!mdo.exists()
                    || std::fs::canonicalize(&mdo).is_ok_and(|c| c.starts_with(&root_canonical)))
                    && !self.exclusions.is_excluded_resolved(&mdo)
                {
                    descriptors.push(mdo);
                }
                collect_edt_external_descriptor_watch_paths(
                    &root_candidate,
                    &scoped,
                    &root_canonical,
                    &self.exclusions,
                    &mut descriptors,
                );
            }
        }
        descriptors.sort();
        descriptors.dedup();
        descriptors
    }

    /// Directories whose immediate children can introduce new EDT external object
    /// directories after startup (sibling EDT project dirs/`src`/external collections,
    /// and conventional `epf`/`erf` containers & collections when zero-config external
    /// discovery is active). Registered as non-recursive `WatchOnlyDirs` in LSP so
    /// creating `<Collection>/<Obj>/<Obj>.mdo` later is observed live.
    pub fn edt_external_watch_dirs(&self) -> Vec<PathBuf> {
        let Ok(root_canonical) = std::fs::canonicalize(&self.root) else {
            return Vec::new();
        };
        let scoped = bsl_metadata::ScopedFs::new(&self.exclusions);
        let mut dirs = Vec::new();
        let collect_for_project = |candidate: &Path,
                                   boundary_canonical: &Path,
                                   out: &mut Vec<PathBuf>| {
            let src_dir = bsl_conventions::find_stored_child_ci_in(&scoped, candidate, "src")
                .unwrap_or_else(|| candidate.join("src"));
            let mut root_candidates = vec![candidate.to_path_buf()];
            if src_dir.is_dir()
                && !self.exclusions.is_excluded_resolved(&src_dir)
                && std::fs::canonicalize(&src_dir).is_ok_and(|c| c.starts_with(boundary_canonical))
            {
                root_candidates.push(src_dir);
            }
            for root_candidate in root_candidates {
                if root_candidate.is_dir() && !self.exclusions.is_excluded_resolved(&root_candidate)
                {
                    out.push(root_candidate.clone());
                }
                use bsl_conventions::DirTree as _;
                for entry in scoped.entries(&root_candidate) {
                    if !entry.is_dir() || self.exclusions.is_excluded_resolved(&entry.path) {
                        continue;
                    }
                    let Some(col_name) = entry.path.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    if bsl_metadata::external_object::external_collection_kind(col_name).is_some()
                        && std::fs::canonicalize(&entry.path)
                            .is_ok_and(|c| c.starts_with(boundary_canonical))
                    {
                        out.push(entry.path);
                    }
                }
            }
        };

        if let Some((search_parent, _, base_canonical, base_project_name)) =
            self.edt_sibling_watch_context()
        {
            if let Ok(entries) = std::fs::read_dir(&search_parent) {
                for entry in entries.flatten() {
                    let candidate = entry.path();
                    if !candidate.is_dir() || self.exclusions.is_excluded_resolved(&candidate) {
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
                    if stdx::case::eq_ignore_case(&declared_base, &base_project_name) {
                        collect_for_project(&candidate, &root_canonical, &mut dirs);
                    }
                }
            }
        }

        if self.config.externals.is_none() {
            for family in [["src/epf", "epf"], ["src/erf", "erf"]] {
                let Some(parent) =
                    family.into_iter().find(|parent| self.root.join(parent).is_dir())
                else {
                    continue;
                };
                let container = self.root.join(parent);
                if self.exclusions.is_excluded_resolved(&container) {
                    continue;
                }
                dirs.push(container.clone());
                if let Ok(entries) = std::fs::read_dir(&container) {
                    for entry in entries.flatten() {
                        let candidate = entry.path();
                        if candidate.is_dir()
                            && !self.exclusions.is_excluded_resolved(&candidate)
                            && std::fs::canonicalize(&candidate)
                                .is_ok_and(|c| c.starts_with(&root_canonical))
                        {
                            collect_for_project(&candidate, &root_canonical, &mut dirs);
                        }
                    }
                }
            }
            if !self.base_config_is_workspace_root() {
                collect_for_project(&self.root, &root_canonical, &mut dirs);
            }
        } else if let Some(externals) = self.config.externals.as_deref() {
            // Explicitly declared externals may legally live outside `self.root`
            // (e.g. `path = "../P"`), so bound symlink traversal to each declared root.
            for decl in externals {
                let raw = self.root.join(&decl.path);
                if raw.is_dir() && !self.exclusions.is_excluded_resolved(&raw) {
                    if let Ok(raw_canonical) = std::fs::canonicalize(&raw) {
                        collect_for_project(&raw, &raw_canonical, &mut dirs);
                    }
                }
            }
        }

        dirs.sort();
        dirs.dedup();
        dirs
    }

    /// Candidate EDT external object descriptor paths (`<Collection>/<Name>/<Name>.mdo`)
    /// inside conventional external containers (`src/epf`, `epf`, `src/erf`, `erf`) when
    /// zero-config external discovery is active, so an incomplete or initially invalid
    /// external root becomes observable as soon as its `.mdo` appears or is fixed.
    pub fn external_container_descriptor_watch_paths(&self) -> Vec<PathBuf> {
        let Ok(root_canonical) = std::fs::canonicalize(&self.root) else {
            return Vec::new();
        };
        let scoped = bsl_metadata::ScopedFs::new(&self.exclusions);
        let mut descriptors = Vec::new();
        if let Some(externals) = self.config.externals.as_deref() {
            // Declared externals normalized from `P` to `P/src` still prioritize direct
            // `P/<ExternalCollection>/<Obj>/<Obj>.mdo` or `P/<Obj>.xml` above `src/`,
            // even when `P` lies outside `self.root` (e.g. `path = "../P"`).
            for decl in externals {
                let candidate = self.root.join(&decl.path);
                if !candidate.is_dir() || self.exclusions.is_excluded_resolved(&candidate) {
                    continue;
                }
                let Ok(cand_canonical) = std::fs::canonicalize(&candidate) else {
                    continue;
                };
                let src_dir = bsl_conventions::find_stored_child_ci_in(&scoped, &candidate, "src")
                    .unwrap_or_else(|| candidate.join("src"));
                let mut root_candidates = vec![candidate];
                if std::fs::canonicalize(&src_dir).map_or(true, |c| c.starts_with(&cand_canonical))
                {
                    root_candidates.push(src_dir);
                }
                for root_candidate in root_candidates {
                    collect_edt_external_descriptor_watch_paths(
                        &root_candidate,
                        &scoped,
                        &cand_canonical,
                        &self.exclusions,
                        &mut descriptors,
                    );
                }
            }
            descriptors.sort();
            descriptors.dedup();
            return descriptors;
        }
        for family in [["src/epf", "epf"], ["src/erf", "erf"]] {
            let Some(parent) = family.into_iter().find(|parent| self.root.join(parent).is_dir())
            else {
                continue;
            };
            let container = self.root.join(parent);
            if self.exclusions.is_excluded_resolved(&container) {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&container) else {
                continue;
            };
            for entry in entries.flatten() {
                let candidate = entry.path();
                if !candidate.is_dir() || self.exclusions.is_excluded_resolved(&candidate) {
                    continue;
                }
                if !std::fs::canonicalize(&candidate).is_ok_and(|c| c.starts_with(&root_canonical))
                {
                    continue;
                }
                let src_dir = bsl_conventions::find_stored_child_ci_in(&scoped, &candidate, "src")
                    .unwrap_or_else(|| candidate.join("src"));
                let mut root_candidates = vec![candidate];
                if std::fs::canonicalize(&src_dir).map_or(true, |c| c.starts_with(&root_canonical))
                {
                    root_candidates.push(src_dir);
                }
                for root_candidate in root_candidates {
                    collect_edt_external_descriptor_watch_paths(
                        &root_candidate,
                        &scoped,
                        &root_canonical,
                        &self.exclusions,
                        &mut descriptors,
                    );
                }
            }
        }
        if !self.base_config_is_workspace_root() {
            let src_dir = bsl_conventions::find_stored_child_ci_in(&scoped, &self.root, "src")
                .unwrap_or_else(|| self.root.join("src"));
            let mut root_candidates = vec![self.root.clone()];
            if std::fs::canonicalize(&src_dir).map_or(true, |c| c.starts_with(&root_canonical)) {
                root_candidates.push(src_dir);
            }
            for root_candidate in root_candidates {
                collect_edt_external_descriptor_watch_paths(
                    &root_candidate,
                    &scoped,
                    &root_canonical,
                    &self.exclusions,
                    &mut descriptors,
                );
            }
        }
        descriptors.sort();
        descriptors.dedup();
        descriptors
    }

    fn base_config_is_workspace_root(&self) -> bool {
        self.configuration_path().is_some_and(|cfg| {
            cfg == self.root
                || cfg == self.root.join("src")
                || std::fs::canonicalize(cfg).ok().is_some_and(|cc| {
                    std::fs::canonicalize(&self.root).ok().as_deref() == Some(cc.as_path())
                        || std::fs::canonicalize(self.root.join("src")).ok().as_deref()
                            == Some(cc.as_path())
                })
        })
    }

    /// Whether extension or sibling EDT auto-discovery is active.
    pub fn auto_discovers_extensions(&self) -> bool {
        self.config.extensions.is_none() || self.edt_sibling_search_parent.is_some()
    }

    /// Whether automatic discovery of extensions OR external objects (`epf`/`erf`,
    /// sibling EDT externals, standalone externals) is active.
    pub fn auto_discovers_topology(&self) -> bool {
        self.auto_discovers_extensions() || self.config.externals.is_none()
    }

    /// Cached parent directory searched for sibling EDT projects (computed at project load
    /// time with zero disk I/O, safe to call under locks and read-gate pauses).
    pub fn edt_sibling_search_parent(&self) -> Option<&Path> {
        self.edt_sibling_search_parent.as_deref()
    }

    /// Re-evaluate the live parent directory searched for sibling EDT projects from disk
    /// (used by live layout-signature checks when priority `cfe/` directories appear/disappear).
    pub fn rediscover_edt_sibling_search_parent(&self) -> Option<PathBuf> {
        self.edt_sibling_watch_context().map(|(search_parent, _, _, _)| search_parent)
    }

    fn edt_sibling_watch_context(&self) -> Option<(PathBuf, PathBuf, PathBuf, String)> {
        let has_priority_ext_dir =
            ["src/cfe", "cfe", "Расширения"].iter().any(|parent| self.root.join(parent).is_dir());
        let fallback_base;
        let base_path = match self.configuration_path() {
            Some(path) => Some(path),
            None => {
                fallback_base = self.rediscover_configuration_path();
                fallback_base.as_deref()
            }
        };
        let scoped = bsl_metadata::ScopedFs::new(&self.exclusions);
        let tracks_extensions = self.config.extensions.is_none() && !has_priority_ext_dir;
        let tracks_edt_externals = self.config.externals.is_none()
            && base_path.is_some_and(|p| {
                bsl_metadata::source_layout::supports_edt_sibling_projects_in(p, &scoped)
            });
        if !tracks_extensions && !tracks_edt_externals {
            return None;
        }
        Self::edt_sibling_search_dir(&self.root, base_path)
    }

    /// Whether `path` is a direct `.xml` file inside a loaded or candidate external root
    /// (including rejected/ambiguous container children, sibling EDT projects, and explicit
    /// `externals` paths before/after 1-step `src/` normalization) so adding OR removing a
    /// competing `.xml` beside an EDT `.mdo` triggers live topology re-evaluation.
    pub fn is_external_root_competing_xml(&self, path: &Path) -> bool {
        if !bsl_conventions::has_extension(path, bsl_conventions::XML_EXTENSION) {
            return false;
        }
        let Some(parent) = path.parent() else {
            return false;
        };
        let canonical_parent = std::fs::canonicalize(parent).ok();
        let matches_root = |candidate: &Path| {
            let same_dir = |a: &Path, b: &Path| {
                a == b
                    || std::fs::canonicalize(a)
                        .ok()
                        .zip(std::fs::canonicalize(b).ok())
                        .is_some_and(|(ca, cb)| ca == cb)
            };
            let parent_match = candidate == parent
                || candidate.parent() == Some(parent)
                || canonical_parent
                    .as_deref()
                    .is_some_and(|cp| std::fs::canonicalize(candidate).ok().as_deref() == Some(cp));
            if parent_match {
                return true;
            }
            // Match `candidate/<src>` case-insensitively (e.g. `SRC/Old.xml` on Linux)
            // even after `candidate/SRC` has dropped out of `external_paths()`.
            let parent_is_src_child = parent
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("src"))
                && parent.parent().is_some_and(|gp| same_dir(gp, candidate));
            if parent_is_src_child {
                return true;
            }
            let src_dir = candidate.join("src");
            src_dir == parent
                || canonical_parent
                    .as_deref()
                    .is_some_and(|cp| std::fs::canonicalize(&src_dir).ok().as_deref() == Some(cp))
        };
        if self.external_paths.iter().any(|(_, ext_root)| matches_root(ext_root)) {
            return true;
        }
        if let Some(externals) = self.config.externals.as_deref() {
            if externals.iter().any(|decl| matches_root(&self.root.join(&decl.path))) {
                return true;
            }
            return false;
        }
        // Standalone workspace root (when `root` itself is or could become a standalone
        // external export once a competing direct `.xml` in `root` or `root/src` is removed,
        // including when `[source].root` points to a base configuration outside `self.root`).
        if !self.base_config_is_workspace_root() && matches_root(&self.root) {
            return true;
        }
        // Zero-config external containers (`src/epf/<child>[/src]`, `epf/<child>[/src]`,
        // `src/erf/<child>[/src]`, `erf/<child>[/src]`) and sibling EDT project directories.
        let container_match = |dir: &Path| {
            let check_parent = if dir
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("src"))
            {
                dir.parent()
            } else {
                Some(dir)
            };
            let Some(child_dir) = check_parent else {
                return false;
            };
            let Some(container_dir) = child_dir.parent() else {
                return false;
            };
            if ["src/epf", "epf", "src/erf", "erf"].iter().any(|rel| {
                let c = self.root.join(rel);
                container_dir == c
                    || std::fs::canonicalize(&c).ok().as_deref() == Some(container_dir)
            }) {
                return true;
            }
            self.edt_sibling_search_parent.as_deref().is_some_and(|sp| {
                container_dir == sp
                    || std::fs::canonicalize(sp).ok().as_deref() == Some(container_dir)
            })
        };
        container_match(parent) || canonical_parent.as_deref().is_some_and(container_match)
    }

    /// Sorted, deduplicated external roots together with their classified kind
    /// (`DataProcessor` vs `Report`), for live topology drift checks.
    pub fn external_roots_with_kind(&self) -> Vec<(PathBuf, bsl_metadata::ExternalObjectKind)> {
        let mut externals: Vec<(PathBuf, bsl_metadata::ExternalObjectKind)> = self
            .extension_topology()
            .nodes()
            .iter()
            .filter_map(|node| match node.kind() {
                NodeKind::External(kind) => Some((node.path().to_path_buf(), kind)),
                NodeKind::Extension => None,
            })
            .collect();
        externals.sort();
        externals.dedup();
        externals
    }

    /// Re-run full project topology discovery with this project's config so live
    /// watchers use the exact same resolution, deduplication, and exclusion rules
    /// as [`Project::new`].
    #[allow(
        clippy::type_complexity,
        reason = "the config root, extensions and externals, taken apart at the call"
    )]
    pub fn rediscover_topology(
        &self,
    ) -> Option<(Option<PathBuf>, Vec<PathBuf>, Vec<(PathBuf, bsl_metadata::ExternalObjectKind)>)>
    {
        let fresh = Self::with_config(self.root.clone(), self.config.clone()).ok()?;
        let externals = fresh.external_roots_with_kind();
        let mut exts: Vec<PathBuf> = fresh.extension_paths.into_iter().map(|(_, p)| p).collect();
        exts.sort();
        exts.dedup();
        Some((fresh.source_path, exts, externals))
    }

    /// Re-run extension discovery under this project's config and exclusions so live
    /// watchers detect newly added, removed, or re-normalized roots without drifting
    /// from [`Project::new`].
    pub fn rediscover_extension_paths(&self) -> Vec<PathBuf> {
        self.rediscover_topology().map_or_else(Vec::new, |(_, exts, _)| exts)
    }
}

/// Collect candidate EDT external object descriptor paths (`<Collection>/<Obj>/<Obj>.mdo`)
/// for every existing external collection and object subdirectory under `root_candidate`.
fn collect_edt_external_descriptor_watch_paths(
    root_candidate: &Path,
    scoped: &bsl_metadata::ScopedFs<'_>,
    root_canonical: &Path,
    exclusions: &ExcludedPaths,
    out: &mut Vec<PathBuf>,
) {
    use bsl_conventions::DirTree as _;
    for entry in scoped.entries(root_candidate) {
        if !entry.is_dir() {
            continue;
        }
        let Some(col_name) = entry.path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if bsl_metadata::external_object::external_collection_kind(col_name).is_none() {
            continue;
        }
        if !std::fs::canonicalize(&entry.path).is_ok_and(|c| c.starts_with(root_canonical)) {
            continue;
        }
        for obj_entry in scoped.entries(&entry.path) {
            if !obj_entry.is_dir() || exclusions.is_excluded_resolved(&obj_entry.path) {
                continue;
            }
            let Some(obj_name) = obj_entry.path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !std::fs::canonicalize(&obj_entry.path).is_ok_and(|c| c.starts_with(root_canonical))
            {
                continue;
            }
            let names = scoped.child_names(&obj_entry.path);
            let mdo = bsl_conventions::find_listed_child_stem_exact(
                &obj_entry.path,
                names.iter().map(std::ffi::OsString::as_os_str),
                obj_name,
                bsl_conventions::MDO_EXTENSION,
            )
            .unwrap_or_else(|| {
                obj_entry.path.join(format!("{obj_name}.{}", bsl_conventions::MDO_EXTENSION))
            });
            if (!mdo.exists()
                || std::fs::canonicalize(&mdo).is_ok_and(|c| c.starts_with(root_canonical)))
                && !exclusions.is_excluded_resolved(&mdo)
            {
                out.push(mdo);
            }
        }
    }
    // Also watch any direct `.xml` files under `root_candidate` (e.g. a competing Designer
    // `Old.xml` beside an EDT `.mdo`) and any blocking `Configuration/Configuration.mdo`
    // marker so removing them restores the external root live.
    for entry in scoped.entries(root_candidate) {
        if !entry.is_file() || exclusions.is_excluded_resolved(&entry.path) {
            continue;
        }
        if bsl_conventions::has_extension(&entry.path, bsl_conventions::XML_EXTENSION)
            && std::fs::canonicalize(&entry.path).is_ok_and(|c| c.starts_with(root_canonical))
        {
            out.push(entry.path);
        }
    }
    if let Some(cfg_dir) = bsl_conventions::find_stored_child_ci_in(
        scoped,
        root_candidate,
        bsl_conventions::ConventionalName::Configuration.canonical(),
    ) {
        if std::fs::canonicalize(&cfg_dir).is_ok_and(|c| c.starts_with(root_canonical)) {
            if let Some(cfg_mdo) = bsl_conventions::find_stored_child_ci_in(
                scoped,
                &cfg_dir,
                bsl_conventions::ConventionalName::ConfigurationMdo.canonical(),
            ) {
                if !exclusions.is_excluded_resolved(&cfg_mdo)
                    && std::fs::canonicalize(&cfg_mdo).is_ok_and(|c| c.starts_with(root_canonical))
                {
                    out.push(cfg_mdo);
                }
            }
        }
    }
}
