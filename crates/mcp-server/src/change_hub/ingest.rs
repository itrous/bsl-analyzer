use super::*;

impl HubInner {
    /// Fold one raw watcher result into the accumulator and return the directories
    /// that must be (re-)watched recursively. The caller (which owns the watcher)
    /// applies the re-watch off the notify callback thread, so `notify::watch` is
    /// never re-entered from inside a notify callback. The accumulator mutex is
    /// never held across filesystem I/O: every path is stat'd (and new subtrees
    /// walked) before the lock is taken.
    #[cfg(test)]
    pub(super) fn ingest_event(&self, res: Result<Event, watch_backend::Error>) -> Vec<PathBuf> {
        self.ingest_event_targets(res).into_iter().filter(|t| t.recursive).map(|t| t.path).collect()
    }

    pub(super) fn ingest_event_targets(
        &self,
        res: Result<Event, watch_backend::Error>,
    ) -> Vec<WatchTarget> {
        let Ok(_disk_read) = self.disk_gate.try_read() else {
            self.defer_disk_classification();
            return Vec::new();
        };
        let event = match res {
            Ok(event) => event,
            Err(error) => {
                tracing::warn!("workspace watch event error: {error}");
                self.lock_acc().enter_rescan(false, DegradeReason::RuntimeError);
                self.notify();
                return Vec::new();
            }
        };

        {
            let mut acc = self.lock_acc();
            acc.events_seen += 1;
        }

        // The scope filter runs BEFORE the branch on event kind, and per PATH
        // rather than per event. Before, because an unknown kind degrades on the
        // spot, and one foreign file would otherwise drag every consumer into a
        // rescan. Per path, because `Modify(Name(Both))` carries the vanished and
        // the arrived path in one event, and a rename out of a scan root puts them
        // on opposite sides of the boundary. An event with NO paths is left alone:
        // an absent path is not evidence that the lost change was out of scope.
        //
        // A rescan notice is handled before any of that: it does not report a change
        // to the path it names, it reports that the stream lapsed and nothing
        // received so far can be trusted. Scope says nothing about what was lost, so
        // neither the filter nor the kind may swallow it — the flag is an attribute
        // in its own right, and nothing in notify's contract ties it to one kind.
        // Inotify raises it without a path; FSEvents attaches one, commonly the
        // workspace directory, which in a nested layout lies outside every scan root.
        let rescan_moved_generation = if event.need_rescan() {
            let mut acc = self.lock_acc();
            let before = acc.generation;
            acc.enter_rescan(false, DegradeReason::UnknownEvent);
            acc.generation != before
        } else {
            false
        };

        let may_have_dir_appeared = matches!(
            event.kind,
            EventKind::Create(_) | EventKind::Modify(watch_backend::event::ModifyKind::Name(_))
        );
        let scope = self.scope();
        for path in event.paths.iter().filter(|path| scope.is_excluded(path)) {
            self.note_excluded(path);
        }
        let mut paths: Vec<PathBuf> =
            event.paths.iter().filter(|path| scope.may_record(path)).cloned().collect();
        let mut rewatch: Vec<WatchTarget> = Vec::new();
        // Sibling EDT directories and their `DT-INF`/`src`/`Configuration` subdirectories
        // created or moved after hub startup: probe immediate marker files (no recursive walk)
        // AND request incidental non-recursive watches so stepwise creation (`mkdir ext` →
        // `mkdir DT-INF` → `write PROJECT.PMF`) is delivered by the live OS watcher.
        if may_have_dir_appeared {
            let push_marker = |candidate: PathBuf, paths: &mut Vec<PathBuf>| {
                if candidate.is_file()
                    && scope.may_record(&candidate)
                    && !paths.contains(&candidate)
                {
                    paths.push(candidate);
                }
            };
            let push_nr = |dir: PathBuf, rewatch: &mut Vec<WatchTarget>| {
                if dir.is_dir()
                    && !scope.is_excluded(&dir)
                    && !scope.may_walk(&dir)
                    && !rewatch.iter().any(|t| t.path == dir)
                {
                    rewatch.push(WatchTarget { path: dir, recursive: false });
                }
            };
            let is_sibling_parent = |p: &Path| scope.sibling_parents.iter().any(|sp| sp.is(p));
            let scan_external_collection =
                |col_dir: &Path, paths: &mut Vec<PathBuf>, rewatch: &mut Vec<WatchTarget>| {
                    push_nr(col_dir.to_path_buf(), rewatch);
                    if let Ok(entries) = std::fs::read_dir(col_dir) {
                        for entry in entries.flatten() {
                            let obj_dir = entry.path();
                            if !obj_dir.is_dir() || scope.is_excluded(&obj_dir) {
                                continue;
                            }
                            let Some(obj_name) = obj_dir.file_name().and_then(|n| n.to_str())
                            else {
                                continue;
                            };
                            if obj_name.is_empty() || obj_name.as_bytes()[0] == b'.' {
                                continue;
                            }
                            push_nr(obj_dir.clone(), rewatch);
                            let names = bsl_conventions::DirTree::child_names(
                                &bsl_conventions::RealFs,
                                &obj_dir,
                            );
                            if let Some(mdo) = bsl_conventions::find_listed_child_stem_exact(
                                &obj_dir,
                                names.iter().map(std::ffi::OsString::as_os_str),
                                obj_name,
                                bsl_conventions::MDO_EXTENSION,
                            ) {
                                push_marker(mdo, paths);
                            }
                        }
                    }
                };
            let scan_external_base =
                |base: &Path, paths: &mut Vec<PathBuf>, rewatch: &mut Vec<WatchTarget>| {
                    if let Ok(entries) = std::fs::read_dir(base) {
                        for entry in entries.flatten() {
                            let child = entry.path();
                            if scope.is_excluded(&child) {
                                continue;
                            }
                            if child.is_file()
                                && bsl_conventions::has_extension(
                                    &child,
                                    bsl_conventions::XML_EXTENSION,
                                )
                            {
                                push_marker(child, paths);
                            } else if child.is_dir()
                                && child
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .and_then(
                                        bsl_metadata::external_object::external_collection_kind,
                                    )
                                    .is_some()
                            {
                                scan_external_collection(&child, paths, rewatch);
                            }
                        }
                    }
                };
            for path in &event.paths {
                if scope.is_excluded(path) || !path.is_dir() {
                    continue;
                }
                let Some(parent) = path.parent() else { continue };
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if is_sibling_parent(parent) {
                    let is_service = name.is_empty()
                        || name.as_bytes().first() == Some(&b'.')
                        || matches!(name, "target" | "node_modules" | "build");
                    let dt_inf = bsl_conventions::find_child_ci_in(
                        &bsl_conventions::RealFs,
                        path,
                        bsl_conventions::ConventionalName::DtInf.canonical(),
                    );
                    if is_service && dt_inf.is_none() {
                        continue;
                    }
                    push_nr(path.clone(), &mut rewatch);
                    if let Some(dt) = dt_inf {
                        push_nr(dt.clone(), &mut rewatch);
                        if let Some(pmf) = bsl_conventions::find_child_ci_in(
                            &bsl_conventions::RealFs,
                            &dt,
                            bsl_conventions::ConventionalName::ProjectPmf.canonical(),
                        ) {
                            push_marker(pmf, &mut paths);
                        }
                    }
                    let src =
                        bsl_conventions::find_child_ci_in(&bsl_conventions::RealFs, path, "src");
                    if let Some(ref s) = src {
                        push_nr(s.clone(), &mut rewatch);
                    }
                    for base in [Some(path.clone()), src].into_iter().flatten() {
                        if let Some(xml) = bsl_conventions::find_child_ci_in(
                            &bsl_conventions::RealFs,
                            &base,
                            bsl_conventions::ConventionalName::ConfigurationXml.canonical(),
                        ) {
                            push_marker(xml, &mut paths);
                        }
                        if let Some(cfg) = bsl_conventions::find_child_ci_in(
                            &bsl_conventions::RealFs,
                            &base,
                            bsl_conventions::ConventionalName::Configuration.canonical(),
                        ) {
                            push_nr(cfg.clone(), &mut rewatch);
                            if let Some(mdo) = bsl_conventions::find_child_ci_in(
                                &bsl_conventions::RealFs,
                                &cfg,
                                bsl_conventions::ConventionalName::ConfigurationMdo.canonical(),
                            ) {
                                push_marker(mdo, &mut paths);
                            }
                        }
                        scan_external_base(&base, &mut paths, &mut rewatch);
                    }
                } else if parent.parent().is_some_and(is_sibling_parent) {
                    // Direct child of a sibling directory: `DT-INF`, `Configuration`, `src`,
                    // or an EDT external collection directory.
                    if bsl_conventions::conventional_of(name)
                        == Some(bsl_conventions::ConventionalName::DtInf)
                    {
                        push_nr(path.clone(), &mut rewatch);
                        if let Some(pmf) = bsl_conventions::find_child_ci_in(
                            &bsl_conventions::RealFs,
                            path,
                            bsl_conventions::ConventionalName::ProjectPmf.canonical(),
                        ) {
                            push_marker(pmf, &mut paths);
                        }
                    } else if bsl_conventions::conventional_of(name)
                        == Some(bsl_conventions::ConventionalName::Configuration)
                    {
                        push_nr(path.clone(), &mut rewatch);
                        if let Some(mdo) = bsl_conventions::find_child_ci_in(
                            &bsl_conventions::RealFs,
                            path,
                            bsl_conventions::ConventionalName::ConfigurationMdo.canonical(),
                        ) {
                            push_marker(mdo, &mut paths);
                        }
                    } else if name.eq_ignore_ascii_case("src") {
                        push_nr(path.clone(), &mut rewatch);
                        if let Some(xml) = bsl_conventions::find_child_ci_in(
                            &bsl_conventions::RealFs,
                            path,
                            bsl_conventions::ConventionalName::ConfigurationXml.canonical(),
                        ) {
                            push_marker(xml, &mut paths);
                        }
                        if let Some(cfg) = bsl_conventions::find_child_ci_in(
                            &bsl_conventions::RealFs,
                            path,
                            bsl_conventions::ConventionalName::Configuration.canonical(),
                        ) {
                            push_nr(cfg.clone(), &mut rewatch);
                            if let Some(mdo) = bsl_conventions::find_child_ci_in(
                                &bsl_conventions::RealFs,
                                &cfg,
                                bsl_conventions::ConventionalName::ConfigurationMdo.canonical(),
                            ) {
                                push_marker(mdo, &mut paths);
                            }
                        }
                        scan_external_base(path, &mut paths, &mut rewatch);
                    } else if bsl_metadata::external_object::external_collection_kind(name)
                        .is_some()
                    {
                        scan_external_collection(path, &mut paths, &mut rewatch);
                    } else if !name.is_empty() && name.as_bytes()[0] != b'.' {
                        // A Designer object directory (`epf/P/Tool`) appearing beside an
                        // existing `<Name>.xml` (`epf/P/Tool.xml`) completes a staged
                        // Designer external export: record the sibling `.xml` so topology
                        // reloads live.
                        let names =
                            bsl_conventions::DirTree::child_names(&bsl_conventions::RealFs, parent);
                        if let Some(sibling_xml) = bsl_conventions::find_listed_child_stem_exact(
                            parent,
                            names.iter().map(std::ffi::OsString::as_os_str),
                            name,
                            bsl_conventions::XML_EXTENSION,
                        ) {
                            push_marker(sibling_xml, &mut paths);
                        }
                    }
                } else if bsl_conventions::conventional_of(name)
                    == Some(bsl_conventions::ConventionalName::Configuration)
                    && parent
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case("src"))
                    && parent.parent().and_then(Path::parent).is_some_and(is_sibling_parent)
                {
                    push_nr(path.clone(), &mut rewatch);
                    if let Some(mdo) = bsl_conventions::find_child_ci_in(
                        &bsl_conventions::RealFs,
                        path,
                        bsl_conventions::ConventionalName::ConfigurationMdo.canonical(),
                    ) {
                        push_marker(mdo, &mut paths);
                    }
                } else if bsl_metadata::external_object::external_collection_kind(name).is_some()
                    && parent
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case("src"))
                    && parent.parent().and_then(Path::parent).is_some_and(is_sibling_parent)
                {
                    scan_external_collection(path, &mut paths, &mut rewatch);
                } else if parent
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(bsl_metadata::external_object::external_collection_kind)
                    .is_some()
                    && !name.is_empty()
                    && name.as_bytes()[0] != b'.'
                {
                    push_nr(path.clone(), &mut rewatch);
                    let names =
                        bsl_conventions::DirTree::child_names(&bsl_conventions::RealFs, path);
                    if let Some(mdo) = bsl_conventions::find_listed_child_stem_exact(
                        path,
                        names.iter().map(std::ffi::OsString::as_os_str),
                        name,
                        bsl_conventions::MDO_EXTENSION,
                    ) {
                        push_marker(mdo, &mut paths);
                    }
                }
            }
        }
        // Creating or removing a priority extension directory (`cfe`, `Расширения`,
        // `src/cfe`) under a workspace config dir switches extension auto-discovery priority
        // even when the directory is empty or named in `[source].exclude`; also arm `<ws>/src`
        // non-recursively when it appears and check whether a moved-in `src` already holds `cfe/`.
        let is_config_dir = |p: &Path| scope.config_dirs.iter().any(|cfg| cfg.is(p));
        let mut priority_dir_changed = false;
        if matches!(
            event.kind,
            EventKind::Create(_)
                | EventKind::Remove(_)
                | EventKind::Modify(watch_backend::event::ModifyKind::Name(_))
        ) {
            for path in &event.paths {
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
                if (matches!(name, "cfe" | "Расширения" | "epf" | "erf")
                    && path.parent().is_some_and(is_config_dir))
                    || (matches!(name, "cfe" | "epf" | "erf")
                        && path.parent().is_some_and(|p| {
                            p.file_name()
                                .and_then(|n| n.to_str())
                                .is_some_and(|n| n.eq_ignore_ascii_case("src"))
                                && p.parent().is_some_and(is_config_dir)
                        }))
                {
                    priority_dir_changed = true;
                } else if name.eq_ignore_ascii_case("src")
                    && path.parent().is_some_and(is_config_dir)
                {
                    if path.join("cfe").is_dir()
                        || path.join("epf").is_dir()
                        || path.join("erf").is_dir()
                    {
                        priority_dir_changed = true;
                    }
                    if may_have_dir_appeared
                        && path.is_dir()
                        && !scope.is_excluded(path)
                        && !scope.may_walk(path)
                        && !rewatch.iter().any(|t| t.path == *path)
                    {
                        rewatch.push(WatchTarget { path: path.clone(), recursive: false });
                    }
                }
            }
        }
        let rescan_moved_generation = if priority_dir_changed {
            let mut acc = self.lock_acc();
            let before = acc.generation;
            acc.enter_rescan(false, DegradeReason::Rearmed);
            rescan_moved_generation || acc.generation != before
        } else {
            rescan_moved_generation
        };
        let soft_excluded_appeared_dirs: Vec<PathBuf> =
            if may_have_dir_appeared && !self.excluded.is_empty() {
                event
                    .paths
                    .iter()
                    .filter(|p| {
                        scope.is_excluded(p)
                            && !scope.paths.exclusions().is_excluded_resolved(p)
                            && p.is_dir()
                    })
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            };
        if !event.paths.is_empty() && paths.is_empty() && soft_excluded_appeared_dirs.is_empty() {
            // Nothing was recorded, so there is nothing for a sink to drain. Waking
            // one anyway is not merely wasteful: a sink that writes into the watched
            // tree on every pass (the cache lease does) turns the wake into the next
            // event, and the two feed each other at syscall speed.
            //
            // "Nothing was recorded" is not the same as "nothing happened", though: a
            // rescan notice moves the generation before this filter runs, and the
            // notice is exactly the case where its path says nothing about what was
            // lost. Staying silent on a moved generation would leave every sink asleep
            // until its own timeout, blind to the whole window.
            if rescan_moved_generation {
                self.notify();
            }
            return rewatch;
        }

        let mut recorded_any = false;
        match event.kind {
            EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) => {
                let mut records: Vec<(PathBuf, PathBuf, ChangeKind)> = Vec::new();
                let mut nested_doors: Vec<PathBuf> = Vec::new();
                let mut pruned_soft_holes: Vec<PathBuf> = soft_excluded_appeared_dirs
                    .iter()
                    .map(|p| where_the_spelling_lies(p))
                    .collect();
                for path in &paths {
                    // A directory that just appeared needs two things bare recursive
                    // watching does not give reliably on Linux: files written into
                    // it before the OS watch arms are lost, and a deep subtree
                    // created in one burst may never be watched. Walking the new
                    // subtree records whatever already exists (stats are truth),
                    // and re-arming a recursive watch covers everything created
                    // afterwards.
                    //
                    // Appearing is not only `Create`: a directory MOVED into the
                    // tree arrives as `Modify(Name(To))`, and the files that rode
                    // along with it fire no events of their own — their path
                    // changed, they did not. `Name` and not any `Modify`, though: a
                    // chmod on a large directory would walk it for nothing.
                    //
                    // Walking is the narrower permission: a config file is in scope
                    // by name, but a DIRECTORY carrying that name is still foreign,
                    // and walking it is the very cost this boundary exists to avoid.
                    let may_have_appeared = matches!(
                        event.kind,
                        EventKind::Create(_)
                            | EventKind::Modify(watch_backend::event::ModifyKind::Name(_))
                    );
                    if may_have_appeared && scope.may_walk(path) {
                        if let Ok(meta) = std::fs::metadata(path) {
                            if meta.is_dir() {
                                let resolved_path = resolve_as_far_as_it_goes(path);
                                if scope.paths.exclusions().is_excluded(path)
                                    || scope.paths.exclusions().is_excluded(&resolved_path)
                                {
                                    continue;
                                }
                                let has_soft_exclusions = !self.excluded.is_empty();
                                // shortcut: soft-hole pruning consults the published `self.scope`
                                // (same single source of truth as point events), so dynamic
                                // retargeting of symlinked soft exclusions takes effect on the
                                // next scope publication rather than per-event disk probes.
                                if has_soft_exclusions && scope.is_excluded(&resolved_path) {
                                    let arrival = where_the_spelling_lies(path);
                                    if !pruned_soft_holes.contains(&arrival) {
                                        pruned_soft_holes.push(arrival);
                                    }
                                } else {
                                    rewatch.push(WatchTarget::recursive(path.clone()));
                                    let ancestors = walked_ancestors_within(&scope, path);
                                    collect_subtree_noting_doors(
                                        path,
                                        &mut records,
                                        None,
                                        Some(&mut nested_doors),
                                        &ancestors,
                                        has_soft_exclusions.then_some((
                                            &scope,
                                            None,
                                            &mut pruned_soft_holes,
                                        )),
                                        scope.paths.exclusions(),
                                    );
                                }
                                continue;
                            }
                        }
                    }
                    if let Some((canonical, kind)) = classify_path(path) {
                        records.push((canonical, path.clone(), kind));
                    }
                }
                if !pruned_soft_holes.is_empty() {
                    // Walk any declared recursive root whose resolution path traverses
                    // (or lands on) a pruned soft cache hole directly with its own cycle
                    // boundary, without walking the cache itself or unrelated roots.
                    let declared = self.accepted_declaration();
                    let mut walked_extra: std::collections::HashSet<PathBuf> =
                        std::collections::HashSet::new();
                    let mut hole_idx = 0usize;
                    while hole_idx < pruned_soft_holes.len() {
                        let hole = pruned_soft_holes[hole_idx].clone();
                        hole_idx += 1;
                        for target in declared.iter().filter(|t| t.recursive) {
                            if !target.path.is_dir()
                                || scope.paths.exclusions().is_excluded_resolved(&target.path)
                            {
                                continue;
                            }
                            if !path_passes_through(&target.path, &hole) {
                                continue;
                            }
                            let resolved_target = resolve_as_far_as_it_goes(&target.path);
                            if !walked_extra.insert(resolved_target.clone()) {
                                continue;
                            }
                            if !rewatch.iter().any(|t| t.path == target.path) {
                                rewatch.push(WatchTarget::recursive(target.path.clone()));
                            }
                            let sub_ancestors = vec![resolved_target.clone()];
                            let carved_root = Spellings::of(&target.path);
                            collect_subtree_noting_doors(
                                &target.path,
                                &mut records,
                                None,
                                Some(&mut nested_doors),
                                &sub_ancestors,
                                Some((&scope, Some(&carved_root), &mut pruned_soft_holes)),
                                scope.paths.exclusions(),
                            );
                        }
                    }
                }
                for door in nested_doors {
                    if !rewatch.iter().any(|t| t.path == door) {
                        rewatch.push(WatchTarget::recursive(door));
                    }
                }
                if !records.is_empty() {
                    recorded_any = true;
                    let mut acc = self.lock_acc();
                    for (canonical, raw, kind) in records {
                        acc.record(canonical, raw, kind);
                    }
                }
            }
            // Reads/opens/closes are understood and irrelevant to drift; ignore
            // them without degrading. Anything else (`Any`/`Other`) is a kind we
            // do not model, so assume the stream may be incomplete and ask
            // consumers to reconcile — the scan then covers whatever was missed.
            EventKind::Access(_) => {}
            _ => {
                recorded_any = true;
                self.lock_acc().enter_rescan(false, DegradeReason::UnknownEvent);
            }
        }

        if !paths.is_empty() || recorded_any || rescan_moved_generation {
            self.notify();
        }
        rewatch
    }

    /// Re-probe an incidental non-recursive EDT sibling directory AFTER its OS watch has
    /// been armed, closing the TOCTOU window where `PROJECT.PMF` or `Configuration.mdo`
    /// (or a child `DT-INF`/`src`/`Configuration` dir) was created between `ingest_event`
    /// and `watcher.arm`. Bounded strictly by EDT directory position (and rejects symlink
    /// cycles pointing back to `dir`) so repeated nested `src`/`Configuration` links never blow up.
    pub(super) fn reprobe_edt_sibling_dir(&self, dir: &Path) -> Vec<WatchTarget> {
        let scope = self.scope();
        if scope.is_excluded(dir) || !dir.is_dir() {
            return Vec::new();
        }
        let dir_canon = std::fs::canonicalize(dir).ok();
        let mut found_files: Vec<PathBuf> = Vec::new();
        let mut child_dirs: Vec<WatchTarget> = Vec::new();
        let mut push_file = |p: PathBuf| {
            if p.is_file() && scope.may_record(&p) && !found_files.contains(&p) {
                found_files.push(p);
            }
        };
        let mut push_dir = |d: PathBuf| {
            if !d.is_dir()
                || scope.is_excluded(&d)
                || scope.may_walk(&d)
                || child_dirs.iter().any(|t| t.path == d)
            {
                return;
            }
            if dir_canon
                .as_ref()
                .is_some_and(|dc| std::fs::canonicalize(&d).ok().as_ref() == Some(dc))
            {
                return;
            }
            child_dirs.push(WatchTarget { path: d, recursive: false });
        };
        let is_sibling_parent = |p: &Path| scope.sibling_parents.iter().any(|sp| sp.is(p));
        let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let parent = dir.parent();
        let probe_direct_xmls_and_ext_cols =
            |base: &Path, push_file: &mut dyn FnMut(PathBuf), push_dir: &mut dyn FnMut(PathBuf)| {
                if let Ok(entries) = std::fs::read_dir(base) {
                    for entry in entries.flatten() {
                        let child = entry.path();
                        if child.is_file()
                            && bsl_conventions::has_extension(
                                &child,
                                bsl_conventions::XML_EXTENSION,
                            )
                        {
                            push_file(child);
                        } else if child.is_dir()
                            && child
                                .file_name()
                                .and_then(|n| n.to_str())
                                .and_then(bsl_metadata::external_object::external_collection_kind)
                                .is_some()
                        {
                            push_dir(child);
                        }
                    }
                }
            };
        if parent.is_some_and(is_sibling_parent) {
            // Level 1: `<sibling_parent>/<sibling>`
            probe_direct_xmls_and_ext_cols(dir, &mut push_file, &mut push_dir);
            for sub in [
                bsl_conventions::ConventionalName::DtInf.canonical(),
                bsl_conventions::ConventionalName::Configuration.canonical(),
                "src",
            ] {
                if let Some(child) =
                    bsl_conventions::find_child_ci_in(&bsl_conventions::RealFs, dir, sub)
                {
                    push_dir(child);
                }
            }
        } else if parent.and_then(Path::parent).is_some_and(is_sibling_parent) {
            // Level 2: `<sibling_parent>/<sibling>/{DT-INF,Configuration,src,<ExternalCollection>}`
            if bsl_conventions::conventional_of(name)
                == Some(bsl_conventions::ConventionalName::DtInf)
            {
                if let Some(pmf) = bsl_conventions::find_child_ci_in(
                    &bsl_conventions::RealFs,
                    dir,
                    bsl_conventions::ConventionalName::ProjectPmf.canonical(),
                ) {
                    push_file(pmf);
                }
            } else if bsl_conventions::conventional_of(name)
                == Some(bsl_conventions::ConventionalName::Configuration)
            {
                if let Some(mdo) = bsl_conventions::find_child_ci_in(
                    &bsl_conventions::RealFs,
                    dir,
                    bsl_conventions::ConventionalName::ConfigurationMdo.canonical(),
                ) {
                    push_file(mdo);
                }
            } else if name.eq_ignore_ascii_case("src") {
                probe_direct_xmls_and_ext_cols(dir, &mut push_file, &mut push_dir);
                if let Some(cfg) = bsl_conventions::find_child_ci_in(
                    &bsl_conventions::RealFs,
                    dir,
                    bsl_conventions::ConventionalName::Configuration.canonical(),
                ) {
                    push_dir(cfg);
                }
            } else if bsl_metadata::external_object::external_collection_kind(name).is_some() {
                if let Ok(entries) = std::fs::read_dir(dir) {
                    for entry in entries.flatten() {
                        let child = entry.path();
                        if child.is_dir() {
                            push_dir(child);
                        }
                    }
                }
            }
        } else if bsl_conventions::conventional_of(name)
            == Some(bsl_conventions::ConventionalName::Configuration)
            && parent
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("src"))
            && parent.and_then(Path::parent).and_then(Path::parent).is_some_and(is_sibling_parent)
        {
            // Level 3: `<sibling_parent>/<sibling>/src/Configuration`
            if let Some(mdo) = bsl_conventions::find_child_ci_in(
                &bsl_conventions::RealFs,
                dir,
                bsl_conventions::ConventionalName::ConfigurationMdo.canonical(),
            ) {
                push_file(mdo);
            }
        } else if bsl_metadata::external_object::external_collection_kind(name).is_some()
            && parent
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("src"))
            && parent.and_then(Path::parent).and_then(Path::parent).is_some_and(is_sibling_parent)
        {
            // Level 3: `<sibling_parent>/<sibling>/src/<ExternalCollection>`
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let child = entry.path();
                    if child.is_dir() {
                        push_dir(child);
                    }
                }
            }
        } else if parent
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .and_then(bsl_metadata::external_object::external_collection_kind)
            .is_some()
            && !name.is_empty()
            && name.as_bytes()[0] != b'.'
        {
            // External object directory: `.../<ExternalCollection>/<Obj>`
            let names = bsl_conventions::DirTree::child_names(&bsl_conventions::RealFs, dir);
            if let Some(mdo) = bsl_conventions::find_listed_child_stem_exact(
                dir,
                names.iter().map(std::ffi::OsString::as_os_str),
                name,
                bsl_conventions::MDO_EXTENSION,
            ) {
                push_file(mdo);
            }
        }
        // If `<workspace_root>/src` just appeared and already carries `cfe/`, `epf/`, or
        // `erf/`, signal rescan after arming so no creation race is lost.
        if name.eq_ignore_ascii_case("src")
            && parent.is_some_and(|p| scope.config_dirs.iter().any(|cfg| cfg.is(p)))
            && (dir.join("cfe").is_dir() || dir.join("epf").is_dir() || dir.join("erf").is_dir())
        {
            self.lock_acc().enter_rescan(false, DegradeReason::Rearmed);
            self.notify();
        }
        if !found_files.is_empty() {
            let mut records = Vec::new();
            for path in found_files {
                if let Some((canonical, kind)) = classify_path(&path) {
                    records.push((canonical, path, kind));
                }
            }
            if !records.is_empty() {
                let mut acc = self.lock_acc();
                for (canonical, raw, kind) in records {
                    acc.record(canonical, raw, kind);
                }
            }
            self.notify();
        }
        child_dirs
    }
}
