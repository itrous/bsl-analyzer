use std::path::{Path, PathBuf};

use paths::{AbsPathBuf, Utf8PathBuf};
use stdx::read_gate;
use vfs::loader;

use crate::loading::{
    is_external_container_dir_name, is_priority_container_dir_name, is_priority_ext_dir_name,
    probe_edt_project_manifest, read_or_defer, resolve_entry_under_appeared_dir, Gated,
};
use crate::{EventPathAction, NotifyActor, LOADED_CHUNK_BYTES, WATCH_ONLY_CHUNK_PATHS};

impl NotifyActor {
    /// On macOS, `notify 9`'s FSEvents backend keys watches by canonical path and reports
    /// events using the last watched spelling for that canonical directory. When two
    /// watched spellings (e.g. `real` and `alias -> real`) share one canonical directory,
    /// fan out each event path across all sibling spellings so exact-file watchers on
    /// earlier spellings still match.
    #[cfg(target_os = "macos")]
    pub(crate) fn expand_macos_canonical_aliases(&self, paths: Vec<PathBuf>) -> Vec<PathBuf> {
        let Some((state, _)) = &self.watcher else { return paths };
        let state = state.borrow();
        if state.canonical_at_watch.len() < 2 {
            return paths;
        }
        let mut expanded = Vec::with_capacity(paths.len());
        for path in paths {
            let mut extra = Vec::new();
            for (watched, canon) in &state.canonical_at_watch {
                let matched = path
                    .strip_prefix(watched)
                    .map(|rel| (rel, true))
                    .or_else(|_| path.strip_prefix(canon).map(|rel| (rel, false)));
                if let Ok((rel, matched_watched)) = matched {
                    for (sibling, sibling_canon) in &state.canonical_at_watch {
                        if sibling_canon == canon && (!matched_watched || sibling != watched) {
                            let aliased = sibling.join(rel);
                            if aliased != path && !extra.contains(&aliased) {
                                extra.push(aliased);
                            }
                        }
                    }
                }
            }
            if !expanded.contains(&path) {
                expanded.push(path);
            }
            for aliased in extra {
                if !expanded.contains(&aliased) {
                    expanded.push(aliased);
                }
            }
        }
        expanded
    }

    /// Turn the paths of one file-system event into loader messages. The single place event
    /// paths are read, so a deferred path re-enters here exactly as a live one does.
    pub(crate) fn process_event_paths(&self, paths: Vec<PathBuf>, appeared: bool) {
        #[cfg(target_os = "macos")]
        let paths = self.expand_macos_canonical_aliases(paths);
        if self.deferred_pending() {
            let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
            if refs.iter().any(|path| !read_gate::is_paused(path))
                && self.deferred_affects(&refs, appeared)
            {
                // A removal held during a pause and a fresh creation under that same path
                // must reach the consumer in the opposite order, or the stale removal would
                // delete the directory that now exists.
                self.flush_deferred();
            }
        }
        let mut changed_files: Vec<(AbsPathBuf, Option<Vec<u8>>)> = Vec::new();
        let mut changed_bytes = 0usize;
        let mut watch_only_files: Vec<AbsPathBuf> = Vec::new();
        let mut removed_recursive: Vec<AbsPathBuf> = Vec::new();
        for path in paths {
            let Some(path) =
                Utf8PathBuf::from_path_buf(path).ok().and_then(|p| AbsPathBuf::try_from(p).ok())
            else {
                continue;
            };
            self.release_watch_if_gone(&path);
            match self.classify_event_path(&path) {
                EventPathAction::WatchDir => {
                    let plain: &Path = path.as_ref();
                    if appeared && read_gate::is_paused(plain) {
                        self.deferred_events.borrow_mut().insert(path.clone());
                        self.deferred_appeared.borrow_mut().insert(path);
                        continue;
                    }
                    if self.takes_dir(&path) {
                        self.watch(path.as_ref());
                    } else {
                        for root in self.include_roots_below(&path) {
                            self.watch(root.as_ref());
                        }
                    }
                    // Only a directory that appeared holds files no
                    // event will name; a chmod or touch on one that
                    // stood there all along must not re-read it.
                    if appeared {
                        self.scan_appeared_dir(&path);
                        // An empty priority extension directory (`cfe`, `Расширения`) created
                        // inside an already-watched include root (e.g. flat EDT `root/src/cfe`
                        // or flat Designer `root/cfe`) emits no file events from `scan_appeared_dir`,
                        // yet switches extension auto-discovery priority.
                        let plain: &Path = path.as_ref();
                        let name = plain.file_name().and_then(|n| n.to_str()).unwrap_or("");
                        let is_root_priority_dir = is_priority_container_dir_name(name)
                            && plain.parent().is_some_and(|parent| {
                                self.watched_dir_entries
                                    .iter()
                                    .any(|d| d.include.iter().any(|inc| inc.as_path() == parent))
                                    || ((name.eq_ignore_ascii_case("cfe")
                                        || is_external_container_dir_name(name))
                                        && parent
                                            .file_name()
                                            .and_then(|n| n.to_str())
                                            .is_some_and(|n| n.eq_ignore_ascii_case("src"))
                                        && parent.parent().is_some_and(|gp| {
                                            self.watched_dir_entries.iter().any(|d| {
                                                d.include.iter().any(|inc| inc.as_path() == gp)
                                            })
                                        }))
                            });
                        if is_root_priority_dir {
                            watch_only_files.push(path);
                        }
                    }
                }
                EventPathAction::LoadContent => match read_or_defer(&path) {
                    Gated::Done(contents) => {
                        changed_bytes += contents.as_ref().map_or(0, Vec::len);
                        changed_files.push((path, contents));
                    }
                    Gated::Deferred => {
                        self.deferred_events.borrow_mut().insert(path);
                    }
                },
                EventPathAction::WatchOnly => {
                    let plain: &Path = path.as_ref();
                    if read_gate::is_paused(plain) {
                        self.deferred_events.borrow_mut().insert(path);
                        continue;
                    }
                    watch_only_files.push(path);
                }
                // Deliver the removal as a deletion (`None`
                // contents) so the consumer can tombstone it. Under a source pause the
                // consumer may rescan metadata synchronously; hold it until resume.
                EventPathAction::Delete => {
                    let plain: &Path = path.as_ref();
                    if read_gate::is_paused(plain) {
                        self.deferred_events.borrow_mut().insert(path);
                        continue;
                    }
                    changed_files.push((path, None));
                }
                EventPathAction::DeleteSubtree => {
                    let plain: &Path = path.as_ref();
                    if read_gate::is_paused(plain) {
                        self.deferred_events.borrow_mut().insert(path.clone());
                        self.deferred_removed_subtrees.borrow_mut().insert(path);
                        continue;
                    }
                    let name = plain.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    let is_root_priority_dir = matches!(name, "cfe" | "Расширения")
                        && plain.parent().is_some_and(|parent| {
                            self.watched_dir_entries
                                .iter()
                                .any(|d| d.include.iter().any(|inc| inc.as_path() == parent))
                                || (name == "cfe"
                                    && parent
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .is_some_and(|n| n.eq_ignore_ascii_case("src"))
                                    && parent.parent().is_some_and(|gp| {
                                        self.watched_dir_entries.iter().any(|d| {
                                            d.include.iter().any(|inc| inc.as_path() == gp)
                                        })
                                    }))
                        });
                    if is_root_priority_dir {
                        watch_only_files.push(path.clone());
                    }
                    removed_recursive.push(path);
                }
                EventPathAction::Ignore => {
                    let plain: &Path = path.as_ref();
                    if appeared && plain.is_dir() {
                        if read_gate::is_paused(plain) {
                            self.deferred_events.borrow_mut().insert(path.clone());
                            self.deferred_appeared.borrow_mut().insert(path);
                            continue;
                        }
                        let mut matched_exact = false;
                        let mut to_watch_and_probe: Vec<PathBuf> = Vec::new();
                        let mut to_add_dynamic: Vec<AbsPathBuf> = Vec::new();
                        let mut paused_target = false;
                        for entry in self
                            .watched_only_file_entries
                            .iter()
                            .chain(self.dynamic_watch_only_entries.borrow().iter())
                        {
                            let entry_path: &Path = entry.as_ref();
                            let Some(target_file) =
                                resolve_entry_under_appeared_dir(entry_path, plain)
                            else {
                                continue;
                            };
                            if self.is_hard_excluded(plain) || self.is_hard_excluded(&target_file) {
                                continue;
                            }
                            matched_exact = true;
                            if read_gate::is_paused(&target_file) {
                                paused_target = true;
                                continue;
                            }
                            if target_file != entry_path {
                                if let Some(abs) = Utf8PathBuf::from_path_buf(target_file.clone())
                                    .ok()
                                    .and_then(|p| AbsPathBuf::try_from(p).ok())
                                {
                                    to_add_dynamic.push(abs);
                                }
                            }
                            to_watch_and_probe.push(target_file);
                        }
                        if paused_target {
                            self.deferred_events.borrow_mut().insert(path.clone());
                            self.deferred_appeared.borrow_mut().insert(path.clone());
                        }
                        if !to_add_dynamic.is_empty() {
                            for abs in to_add_dynamic {
                                self.insert_dynamic_watch_only(abs);
                            }
                        }
                        // Arm watches FIRST, then probe `is_file()` so there is no TOCTOU
                        // window between probing an empty directory and arming its watch.
                        for target_file in to_watch_and_probe {
                            self.watch(&target_file);
                            if target_file.is_file() {
                                if let Some(abs) = Utf8PathBuf::from_path_buf(target_file)
                                    .ok()
                                    .and_then(|p| AbsPathBuf::try_from(p).ok())
                                {
                                    watch_only_files.push(abs);
                                }
                            }
                        }
                        // Priority extension directories (`cfe`, `Расширения`, `src/cfe`)
                        // appearing directly under a `WatchOnlyDirs` parent switch auto-discovery
                        // mode between sibling `Base-Project` and priority `cfe` folders — even
                        // when `[source].exclude` names the priority dir (auto_discover_extensions
                        // checks `root.join(parent).is_dir()` first).
                        let name = plain.file_name().and_then(|n| n.to_str()).unwrap_or("");
                        let parent_is_sibling_search_dir = plain.parent().is_some_and(|parent| {
                            self.watched_only_dirs.iter().any(|d| d.as_path() == parent)
                        });
                        let parent_is_any_watched_only_dir = parent_is_sibling_search_dir
                            || plain.parent().is_some_and(|parent| {
                                self.dynamic_watch_only_dirs
                                    .borrow()
                                    .iter()
                                    .any(|d| d.as_path() == parent)
                            });
                        if parent_is_any_watched_only_dir {
                            let is_priority_dir =
                                parent_is_sibling_search_dir && is_priority_ext_dir_name(name);
                            let is_external_container_dir = is_external_container_dir_name(name);
                            if is_priority_dir {
                                watch_only_files.push(path.clone());
                            } else if is_external_container_dir {
                                // Always notify on creation of a conventional external container
                                // (`epf`, `erf`, `src/epf`, `src/erf`), even when excluded:
                                // `auto_discover_externals` picks the first existing directory in
                                // each family before checking exclusions, so an empty excluded
                                // `src/epf` shadows `epf`. Only arm watches and read children
                                // when the directory itself is not excluded.
                                watch_only_files.push(path.clone());
                                if !self.is_hard_excluded(plain) {
                                    self.dynamic_watch_only_dirs.borrow_mut().insert(path.clone());
                                    self.watch(plain);
                                    if let Ok(entries) = std::fs::read_dir(plain) {
                                        for entry in entries.flatten() {
                                            let child = entry.path();
                                            if !child.is_dir() || self.is_hard_excluded(&child) {
                                                continue;
                                            }
                                            let child_name = child
                                                .file_name()
                                                .and_then(|n| n.to_str())
                                                .unwrap_or("");
                                            let is_service = child_name.is_empty()
                                                || child_name.starts_with('.')
                                                || matches!(
                                                    child_name,
                                                    "target" | "node_modules" | "build"
                                                );
                                            if is_service {
                                                continue;
                                            }
                                            if let Some(abs_child) =
                                                Utf8PathBuf::from_path_buf(child.clone())
                                                    .ok()
                                                    .and_then(|p| AbsPathBuf::try_from(p).ok())
                                            {
                                                self.arm_external_project_dir(
                                                    &child,
                                                    &abs_child,
                                                    &mut watch_only_files,
                                                );
                                            }
                                        }
                                    }
                                }
                            } else if name.eq_ignore_ascii_case("src")
                                && !self.is_hard_excluded(plain)
                            {
                                // Watch newly created `<root>/src` non-recursively so a later
                                // `mkdir <root>/src/cfe`, `src/epf`, `src/erf`, or
                                // `<root>/src/ExternalDataProcessors` is observed; probe after
                                // arming to close creation races.
                                self.dynamic_watch_only_dirs.borrow_mut().insert(path.clone());
                                self.watch(plain);
                                let src_cfe = plain.join("cfe");
                                if let Some(abs_src_cfe) =
                                    Utf8PathBuf::from_path_buf(src_cfe.clone())
                                        .ok()
                                        .and_then(|p| AbsPathBuf::try_from(p).ok())
                                {
                                    self.insert_dynamic_watch_only(abs_src_cfe.clone());
                                    self.watch(&src_cfe);
                                    if src_cfe.is_dir() {
                                        watch_only_files.push(abs_src_cfe);
                                    }
                                }
                                for ext_container in ["epf", "erf"] {
                                    let dir = plain.join(ext_container);
                                    if dir.is_dir() {
                                        if let Some(abs_dir) =
                                            Utf8PathBuf::from_path_buf(dir.clone())
                                                .ok()
                                                .and_then(|p| AbsPathBuf::try_from(p).ok())
                                        {
                                            watch_only_files.push(abs_dir.clone());
                                            if !self.is_hard_excluded(&dir) {
                                                self.dynamic_watch_only_dirs
                                                    .borrow_mut()
                                                    .insert(abs_dir);
                                                self.watch(&dir);
                                            }
                                        }
                                    }
                                }
                                self.arm_edt_external_collections_under(
                                    plain,
                                    &mut watch_only_files,
                                );
                            }
                        }
                        // A brand-new child directory created or moved under a priority extension
                        // container (`cfe`/`Расширения` in `watched_only_dirs`): watch & probe
                        // its configuration descriptors so adding `cfe/New/Configuration.xml` or
                        // `cfe/ExtB/src/Configuration/Configuration.mdo` emits WatchOnly live.
                        let parent_is_priority_container = plain.parent().is_some_and(|parent| {
                            self.watched_only_dirs.iter().any(|d| d.as_path() == parent)
                                && parent
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .is_some_and(|n| matches!(n, "cfe" | "Расширения"))
                        });
                        if parent_is_priority_container && !self.is_hard_excluded(plain) {
                            let is_service_dir = name.is_empty()
                                || name.starts_with('.')
                                || matches!(name, "target" | "node_modules" | "build");
                            if !is_service_dir {
                                let src_dir = bsl_conventions::find_child_ci_in(
                                    &bsl_conventions::RealFs,
                                    plain,
                                    "src",
                                )
                                .unwrap_or_else(|| plain.join("src"));
                                for probe_root in [plain.to_path_buf(), src_dir] {
                                    let xml = bsl_conventions::find_child_ci_in(
                                        &bsl_conventions::RealFs,
                                        &probe_root,
                                        bsl_conventions::ConventionalName::ConfigurationXml
                                            .canonical(),
                                    )
                                    .unwrap_or_else(|| {
                                        probe_root.join(
                                            bsl_conventions::ConventionalName::ConfigurationXml
                                                .canonical(),
                                        )
                                    });
                                    let cfg = bsl_conventions::find_child_ci_in(
                                        &bsl_conventions::RealFs,
                                        &probe_root,
                                        bsl_conventions::ConventionalName::Configuration
                                            .canonical(),
                                    )
                                    .unwrap_or_else(|| {
                                        probe_root.join(
                                            bsl_conventions::ConventionalName::Configuration
                                                .canonical(),
                                        )
                                    });
                                    let mdo = bsl_conventions::find_child_ci_in(
                                        &bsl_conventions::RealFs,
                                        &cfg,
                                        bsl_conventions::ConventionalName::ConfigurationMdo
                                            .canonical(),
                                    )
                                    .unwrap_or_else(|| {
                                        cfg.join(
                                            bsl_conventions::ConventionalName::ConfigurationMdo
                                                .canonical(),
                                        )
                                    });
                                    for marker in [xml, mdo] {
                                        if self.is_hard_excluded(&marker) {
                                            continue;
                                        }
                                        if read_gate::is_paused(&marker) {
                                            self.deferred_events.borrow_mut().insert(path.clone());
                                            self.deferred_appeared
                                                .borrow_mut()
                                                .insert(path.clone());
                                            continue;
                                        }
                                        if let Some(abs) =
                                            Utf8PathBuf::from_path_buf(marker.clone())
                                                .ok()
                                                .and_then(|p| AbsPathBuf::try_from(p).ok())
                                        {
                                            self.insert_dynamic_watch_only(abs.clone());
                                            self.watch(&marker);
                                            if marker.is_file() {
                                                watch_only_files.push(abs);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        // A brand-new external project directory created or moved under a watched
                        // external container (`epf`/`erf` in `watched_only_dirs` or
                        // `dynamic_watch_only_dirs`): watch it and its `src/` + external
                        // collections so moving `epf/P` with
                        // `P/src/ExternalDataProcessors/Tool/Tool.mdo` delivers WatchOnly live.
                        let parent_is_external_container = plain.parent().is_some_and(|parent| {
                            (self.watched_only_dirs.iter().any(|d| d.as_path() == parent)
                                || self
                                    .dynamic_watch_only_dirs
                                    .borrow()
                                    .iter()
                                    .any(|d| d.as_path() == parent))
                                && parent
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .is_some_and(is_external_container_dir_name)
                        });
                        if parent_is_external_container
                            && !self.is_hard_excluded(plain)
                            && !name.is_empty()
                            && !name.starts_with('.')
                        {
                            self.arm_external_project_dir(plain, &path, &mut watch_only_files);
                        }
                        // A brand-new object directory created or moved under a watched EDT
                        // external collection (`ExternalDataProcessors`, `ExternalReports`,
                        // `ВнешниеОбработки`, `ВнешниеОтчеты`): arm a dynamic watch on
                        // `<Obj>/<Obj>.mdo` FIRST and probe immediately to close the race.
                        // Metadata object names like `build`/`target` are legal in 1C.
                        let parent_is_external_collection = plain.parent().is_some_and(|parent| {
                            (self.watched_only_dirs.iter().any(|d| d.as_path() == parent)
                                || self
                                    .dynamic_watch_only_dirs
                                    .borrow()
                                    .iter()
                                    .any(|d| d.as_path() == parent))
                                && parent.file_name().and_then(|n| n.to_str()).is_some_and(|s| {
                                    bsl_metadata::external_collection_kind(s).is_some()
                                })
                        });
                        if parent_is_external_collection
                            && !self.is_hard_excluded(plain)
                            && !name.is_empty()
                            && !name.starts_with('.')
                        {
                            self.arm_edt_external_object_dir(
                                plain,
                                name,
                                &path,
                                &mut watch_only_files,
                            );
                        }
                        // A brand-new object directory (`epf/P/Tool`) appearing beside an
                        // existing Designer `<Name>.xml` (`epf/P/Tool.xml`) inside a watched-only
                        // directory completes a staged Designer external export: emit WatchOnly
                        // for the sibling `.xml` so topology reloads live.
                        if parent_is_any_watched_only_dir
                            && !self.is_hard_excluded(plain)
                            && !name.is_empty()
                            && !name.starts_with('.')
                        {
                            if let Some(parent) = plain.parent() {
                                let names = bsl_conventions::DirTree::child_names(
                                    &bsl_conventions::RealFs,
                                    parent,
                                );
                                if let Some(sibling_xml) =
                                    bsl_conventions::find_listed_child_stem_exact(
                                        parent,
                                        names.iter().map(std::ffi::OsString::as_os_str),
                                        name,
                                        bsl_conventions::XML_EXTENSION,
                                    )
                                {
                                    if sibling_xml.is_file() && !self.is_hard_excluded(&sibling_xml)
                                    {
                                        if let Some(abs_xml) =
                                            Utf8PathBuf::from_path_buf(sibling_xml)
                                                .ok()
                                                .and_then(|p| AbsPathBuf::try_from(p).ok())
                                        {
                                            watch_only_files.push(abs_xml);
                                        }
                                    }
                                }
                            }
                        }
                        // A brand-new EDT external collection directory created under a watched
                        // project/src directory: watch it non-recursively and probe any object
                        // subdirectories that already appeared inside it.
                        if parent_is_any_watched_only_dir
                            && !parent_is_external_collection
                            && bsl_metadata::external_collection_kind(name).is_some()
                            && !self.is_hard_excluded(plain)
                        {
                            self.dynamic_watch_only_dirs.borrow_mut().insert(path.clone());
                            self.watch(plain);
                            self.arm_edt_external_collection_children(plain, &mut watch_only_files);
                        }
                        // A brand-new sibling directory created or moved under an explicitly
                        // declared sibling search parent (`Entry::WatchOnlyDirs`): arm the
                        // watch FIRST, then probe `DT-INF/PROJECT.PMF` so stepwise creation
                        // (`mkdir ext` → `mkdir DT-INF` → `write PROJECT.PMF`) has no race window.
                        if !matched_exact
                            && !parent_is_priority_container
                            && !parent_is_external_container
                            && !parent_is_external_collection
                            && !self.is_hard_excluded(plain)
                        {
                            let is_service_dir = name.is_empty()
                                || name.starts_with('.')
                                || matches!(name, "target" | "node_modules" | "build");
                            let probed_pmf = if parent_is_sibling_search_dir {
                                probe_edt_project_manifest(plain)
                            } else {
                                None
                            };
                            if parent_is_sibling_search_dir
                                && (!is_service_dir || probed_pmf.is_some())
                            {
                                let pmf = probed_pmf.unwrap_or_else(|| {
                                    let dt_inf = bsl_conventions::find_child_ci_in(
                                        &bsl_conventions::RealFs,
                                        plain,
                                        bsl_conventions::ConventionalName::DtInf.canonical(),
                                    )
                                    .unwrap_or_else(|| {
                                        plain.join(
                                            bsl_conventions::ConventionalName::DtInf.canonical(),
                                        )
                                    });
                                    dt_inf.join(
                                        bsl_conventions::ConventionalName::ProjectPmf.canonical(),
                                    )
                                });
                                if !self.is_hard_excluded(&pmf) {
                                    if read_gate::is_paused(&pmf) {
                                        self.deferred_events.borrow_mut().insert(path.clone());
                                        self.deferred_appeared.borrow_mut().insert(path.clone());
                                    } else if let Some(abs) =
                                        Utf8PathBuf::from_path_buf(pmf.clone())
                                            .ok()
                                            .and_then(|p| AbsPathBuf::try_from(p).ok())
                                    {
                                        self.insert_dynamic_watch_only(abs.clone());
                                        self.watch(&pmf);
                                        // Re-probe AFTER arming the watch to close the TOCTOU
                                        // window if DT-INF/PROJECT.PMF was written during arming.
                                        let live_pmf =
                                            probe_edt_project_manifest(plain).unwrap_or(pmf);
                                        if live_pmf.is_file() {
                                            if let Some(live_abs) =
                                                Utf8PathBuf::from_path_buf(live_pmf)
                                                    .ok()
                                                    .and_then(|p| AbsPathBuf::try_from(p).ok())
                                            {
                                                self.insert_dynamic_watch_only(live_abs.clone());
                                                watch_only_files.push(live_abs);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    } else if !plain.exists() {
                        // A removed or renamed-away directory outside watched source roots may
                        // have contained exact `WatchOnlyFiles` (e.g. renaming `ext/DT-INF` to
                        // `ext/old`, deleting `ext/DT-INF`, or removing priority `cfe` dir):
                        // notify the consumer, re-arm the surviving ancestor watch for still-
                        // configured entries, and prune stale dynamic entries.
                        let still_configured: Vec<AbsPathBuf> = self
                            .watched_only_file_entries
                            .iter()
                            .filter(|entry| {
                                let ep: &Path = entry.as_ref();
                                ep.starts_with(plain)
                            })
                            .cloned()
                            .collect();
                        let mut kept_dynamic = Vec::new();
                        let mut pruned_dynamic = Vec::new();
                        self.dynamic_watch_only_dirs.borrow_mut().retain(|entry| {
                            let ep: &Path = entry.as_ref();
                            !ep.starts_with(plain)
                        });
                        self.dynamic_watch_only_entries.borrow_mut().retain(|entry| {
                            let ep: &Path = entry.as_ref();
                            if ep.starts_with(plain) {
                                // If only an intermediate subdir (e.g. `fix/DT-INF`) was removed
                                // while the sibling dir `fix` itself still stands under a
                                // `watched_only_dirs` parent, keep the dynamic PMF entry and
                                // re-arm `fix` so recreating `fix/DT-INF` is still observed.
                                // Never keep deleted EDT external object `.mdo` entries.
                                let is_pmf_entry =
                                    ep.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                                        bsl_conventions::conventional_of(n)
                                            == Some(bsl_conventions::ConventionalName::ProjectPmf)
                                    });
                                let sibling_survives = is_pmf_entry
                                    && plain.parent().is_some_and(|parent| {
                                        parent.is_dir()
                                            && parent.parent().is_some_and(|gp| {
                                                self.watched_only_dirs
                                                    .iter()
                                                    .any(|d| d.as_path() == gp)
                                            })
                                    });
                                if sibling_survives {
                                    kept_dynamic.push(entry.clone());
                                    true
                                } else {
                                    pruned_dynamic.push(entry.clone());
                                    false
                                }
                            } else {
                                true
                            }
                        });
                        if !pruned_dynamic.is_empty() {
                            self.rebuild_dynamic_ci_index();
                        }
                        for entry in still_configured.iter().chain(&kept_dynamic) {
                            self.watch(entry.as_ref());
                        }
                        let mut affected = still_configured;
                        affected.extend(kept_dynamic);
                        affected.extend(pruned_dynamic);
                        let name = plain.file_name().and_then(|n| n.to_str()).unwrap_or("");
                        let is_removed_priority_dir = is_priority_container_dir_name(name)
                            && plain.parent().is_some_and(|parent| {
                                self.watched_only_dirs.iter().any(|d| d.as_path() == parent)
                                    || self
                                        .dynamic_watch_only_dirs
                                        .borrow()
                                        .iter()
                                        .any(|d| d.as_path() == parent)
                            });
                        if is_removed_priority_dir && !affected.contains(&path) {
                            affected.push(path.clone());
                        }
                        if !affected.is_empty() {
                            if read_gate::is_paused(plain) {
                                self.deferred_events.borrow_mut().insert(path);
                            } else {
                                watch_only_files.extend(affected);
                            }
                        }
                    }
                }
            }
            if changed_bytes >= LOADED_CHUNK_BYTES || changed_files.len() >= WATCH_ONLY_CHUNK_PATHS
            {
                self.send(loader::Message::Changed { files: std::mem::take(&mut changed_files) });
                changed_bytes = 0;
            }
            if watch_only_files.len() >= WATCH_ONLY_CHUNK_PATHS {
                self.send(loader::Message::WatchOnly {
                    files: std::mem::take(&mut watch_only_files),
                });
            }
            if removed_recursive.len() >= WATCH_ONLY_CHUNK_PATHS {
                self.send(loader::Message::RemovedRecursive {
                    paths: std::mem::take(&mut removed_recursive),
                });
            }
        }
        if !changed_files.is_empty() {
            self.send(loader::Message::Changed { files: changed_files });
        }
        if !watch_only_files.is_empty() {
            self.send(loader::Message::WatchOnly { files: watch_only_files });
        }
        if !removed_recursive.is_empty() {
            self.send(loader::Message::RemovedRecursive { paths: removed_recursive });
        }
    }
}
