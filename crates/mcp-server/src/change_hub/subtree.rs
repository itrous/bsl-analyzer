use super::*;

// Thread-local on purpose: tests run in parallel and a process-global counter
// would let one case observe another's walks.
#[cfg(test)]
thread_local! {
    pub(super) static SUBTREE_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Walk a freshly-created directory and record every file already inside it, resolving
/// once per containing directory rather than once per file.
///
/// The key is the CONTAINING directory resolved, plus the file's own name — and a file
/// that is ITSELF a link is resolved in full, because only then does its directory's
/// prefix stop being the whole answer. That is `project_model::workspace_walk`'s rule, and
/// it has to be the same one: the scan keys its universe that way, and a key the scan
/// never produces reads to a consumer as drift the hub failed to deliver. Resolving only
/// the walked ROOT and joining the tail is not the same rule — a linked SUBdirectory
/// inside it leaves the tail unresolved — which is exactly the shape a door has.
///
/// The cache is keyed by the WALKED directory, not the resolved one, for the same reason
/// it is there: two links to one tree are two ways to reach the same files, and each file
/// keeps the spelling the walk actually used to get to it.
#[cfg(all(test, unix))]
pub(super) fn collect_subtree(dir: &Path, records: &mut Vec<(PathBuf, PathBuf, ChangeKind)>) {
    collect_subtree_noting(dir, records, None, &ExcludedPaths::default());
}

/// [`collect_subtree`], naming in `unreadable` every path the walk could not read for another
/// reason than absence.
pub(super) fn collect_subtree_noting(
    dir: &Path,
    records: &mut Vec<(PathBuf, PathBuf, ChangeKind)>,
    unreadable: Option<&mut Vec<PathBuf>>,
    user_excluded: &ExcludedPaths,
) {
    collect_subtree_noting_doors(dir, records, unreadable, None, &[], None, user_excluded);
}

/// Whether resolving `path` step-by-step traverses or lands on `hole`, checking
/// each step before following a symlink at that step so arriving directories,
/// arriving symlink hops, and aliases ending directly at `hole` all match.
pub(super) fn path_passes_through(path: &Path, hole: &Path) -> bool {
    enum Step {
        Prefix(std::ffi::OsString),
        Root,
        Parent,
        Normal(std::ffi::OsString),
    }
    fn push_steps(path: &Path, queue: &mut std::collections::VecDeque<Step>, front: bool) {
        let iter = path.components().filter_map(|component| match component {
            std::path::Component::Prefix(prefix) => {
                Some(Step::Prefix(prefix.as_os_str().to_os_string()))
            }
            std::path::Component::RootDir => Some(Step::Root),
            std::path::Component::CurDir => None,
            std::path::Component::ParentDir => Some(Step::Parent),
            std::path::Component::Normal(name) => Some(Step::Normal(name.to_os_string())),
        });
        if front {
            let steps: Vec<Step> = iter.collect();
            for step in steps.into_iter().rev() {
                queue.push_front(step);
            }
        } else {
            queue.extend(iter);
        }
    }

    let mut queue = std::collections::VecDeque::new();
    push_steps(path, &mut queue, false);
    let mut current = PathBuf::new();
    let mut hops = 0u8;
    while let Some(step) = queue.pop_front() {
        match step {
            Step::Prefix(prefix) => current.push(prefix),
            Step::Root => current.push(std::path::MAIN_SEPARATOR_STR),
            Step::Parent => {
                current.pop();
            }
            Step::Normal(name) => current.push(name),
        }
        if stdx::path_exclusion::same_path_ignoring_windows_verbatim(&current, hole) {
            return true;
        }
        if std::fs::symlink_metadata(&current).is_ok_and(|meta| meta.file_type().is_symlink()) {
            hops = hops.saturating_add(1);
            if hops > 40 {
                return false;
            }
            let Ok(target) = std::fs::read_link(&current) else {
                return false;
            };
            if target.is_absolute() {
                current.clear();
            } else {
                current.pop();
            }
            push_steps(&target, &mut queue, true);
        }
    }
    false
}

/// [`collect_subtree_noting`], optionally recording any symlink-to-directory doors entered
/// below `dir` so callers can arm them explicitly when `notify` does not follow symlinks.
/// `ancestor_targets` holds resolved directories already traversed from the enclosing
/// declared scan root down to `dir`, so back-links into those ancestors are pruned as
/// cycles instead of re-entered or armed. When `soft_holes` is supplied, entries whose
/// raw or resolved path lies in a soft excluded hole are pruned before entry (outside an
/// optional carved-out root target) and directory arrival paths are collected so callers
/// can walk carved-out declared roots behind them independently.
pub(super) fn collect_subtree_noting_doors(
    dir: &Path,
    records: &mut Vec<(PathBuf, PathBuf, ChangeKind)>,
    mut unreadable: Option<&mut Vec<PathBuf>>,
    mut doors: Option<&mut Vec<PathBuf>>,
    ancestor_targets: &[PathBuf],
    mut soft_holes: Option<(&Scope, Option<&Spellings>, &mut Vec<PathBuf>)>,
    user_excluded: &ExcludedPaths,
) {
    #[cfg(test)]
    SUBTREE_WALKS.with(|walks| walks.set(walks.get() + 1));
    let resolved_dirs = std::cell::RefCell::new(HashMap::<PathBuf, PathBuf>::new());
    let resolve_parent_file = |path: &Path| match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => resolved_dirs
            .borrow_mut()
            .entry(parent.to_path_buf())
            .or_insert_with(|| resolve_as_far_as_it_goes(parent))
            .join(name),
        _ => resolve_as_far_as_it_goes(path),
    };
    // The user's exclusions are pruned before the walk enters them — a directory arriving
    // already full of files must not be read inside an exclusion, under any spelling.
    let mut pruned = project_model::ResolvedDirs::default();
    let walk = WalkDir::new(dir).follow_links(true).into_iter().filter_entry(|entry| {
        let is_dir = entry.file_type().is_dir();
        let is_symlink = entry.path_is_symlink();
        if is_dir || entry.depth() == 0 || is_symlink {
            if user_excluded.prunes_walked_dir(entry.path(), is_symlink, &mut pruned) {
                return false;
            }
        } else if user_excluded.excludes_walked_file(entry.path(), &mut pruned) {
            return false;
        }
        if entry.depth() > 0 && (!ancestor_targets.is_empty() || soft_holes.is_some()) {
            let need_cycle = is_symlink && is_dir && !ancestor_targets.is_empty();
            if need_cycle || soft_holes.is_some() {
                let resolved = if is_dir || is_symlink {
                    let resolved = resolve_as_far_as_it_goes(entry.path());
                    if (is_dir && !is_symlink) || (is_symlink && !is_dir) {
                        resolved_dirs
                            .borrow_mut()
                            .insert(entry.path().to_path_buf(), resolved.clone());
                    }
                    resolved
                } else {
                    resolve_parent_file(entry.path())
                };
                let under_carved = soft_holes
                    .as_ref()
                    .and_then(|(_, carved, _)| *carved)
                    .is_some_and(|root| root.covers(&resolved));
                let prune_soft_hole = |scope: &Scope, holes: &mut Vec<PathBuf>| {
                    if is_dir && !scope.paths.exclusions().is_excluded(&resolved) {
                        let arrival = where_the_spelling_lies(entry.path());
                        if !holes.contains(&arrival) {
                            holes.push(arrival);
                        }
                    }
                };
                if let Some((scope, _, holes)) = soft_holes.as_mut() {
                    if !under_carved && scope.is_excluded(entry.path()) {
                        prune_soft_hole(scope, holes);
                        return false;
                    }
                }
                if need_cycle && ancestor_targets.contains(&resolved) {
                    return false;
                }
                if let Some((scope, _, holes)) = soft_holes.as_mut() {
                    if !under_carved && scope.is_excluded(&resolved) {
                        prune_soft_hole(scope, holes);
                        return false;
                    }
                }
            }
        }
        true
    });
    for entry in walk {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                let absent =
                    error.io_error().is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound);
                if let (Some(unreadable), Some(path), false) =
                    (unreadable.as_deref_mut(), error.path(), absent)
                {
                    unreadable.push(path.to_path_buf());
                }
                continue;
            }
        };
        if entry.depth() > 0 && entry.path_is_symlink() && entry.file_type().is_dir() {
            if let Some(doors) = doors.as_deref_mut() {
                doors.push(entry.path().to_path_buf());
            }
        }
        if !entry.file_type().is_file() || is_pause_signal_file(entry.path()) {
            continue;
        }
        let file = entry.path();
        let canonical = if entry.path_is_symlink() {
            let resolved = resolved_dirs
                .borrow_mut()
                .remove(file)
                .unwrap_or_else(|| resolve_as_far_as_it_goes(file));
            // The role has to hold for BOTH spellings — the second half of the walk's rule,
            // and inseparable from the first. A link named `Alias.txt` onto a `Target.bsl`
            // resolves to a key the walk of the TARGET's root does list, but this walk was
            // never entitled to reach it, and handing it over would register a file from
            // outside the workspace as drift inside it.
            if project_model::file_role(&resolved) != project_model::file_role(file) {
                continue;
            }
            resolved
        } else {
            resolve_parent_file(file)
        };
        records.push((canonical, file.to_path_buf(), ChangeKind::MaybeChanged));
    }
}

/// The pause signal file itself is service state, not source drift; other files
/// (including sources) under a `.bsl-analyzer` directory remain observable.
pub(super) fn is_pause_signal_file(path: &Path) -> bool {
    path.file_name() == Some(std::ffi::OsStr::new(stdx::read_gate::SIGNAL_FILE))
        && path.parent().and_then(Path::file_name)
            == Some(std::ffi::OsStr::new(stdx::read_gate::SIGNAL_DIR))
}

/// Re-derive what happened to `path` from its current on-disk state. Returns the
/// canonical key and the change kind, or `None` for events that carry no drift
/// (a bare directory whose children arrive as their own events, a transient stat
/// error that must not be mistaken for a removal).
pub(super) fn classify_path(path: &Path) -> Option<(PathBuf, ChangeKind)> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_dir() => None,
        Ok(meta) if meta.is_file() => {
            let resolved = resolve_as_far_as_it_goes(path);
            // The role has to hold for BOTH spellings, exactly as the walk requires and as
            // the subtree walk here already does. A link named `Alias.txt` onto a
            // `Target.bsl` resolves to a key the scan of the TARGET's root does list, but
            // no walk of THIS root ever produces it — so handing it over would report a
            // file from outside the workspace as drift inside it, and the point stream and
            // the walk would describe two different file universes.
            if project_model::file_role(&resolved) != project_model::file_role(path) {
                return None;
            }
            Some((resolved, ChangeKind::MaybeChanged))
        }
        Ok(_) => None,
        // Only an actual absence is a removal. Any other stat error (permissions,
        // interruption, a momentary race) must not tombstone a live file.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // A path that is gone cannot canonicalize, so it is keyed by the same rule
            // every other placement here uses: the longest ancestor that still resolves,
            // plus the rest as spelled. This is what lets a create — keyed by the file's
            // own resolution — coalesce with its later removal under a symlinked root, and
            // it keeps answering when the PARENT went in the same burst, where a rule that
            // resolved only the parent would fall back to the raw spelling and leave the
            // hub naming a removal in a language the scan does not read.
            let canonical = resolve_as_far_as_it_goes(path);
            // A project input is known to be a file whatever its name looks like:
            // `.env` carries no extension, and the extension-less heuristic below
            // would read its removal as a vanished directory and force a full
            // rescan instead of a tombstone.
            let named_like_a_file = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(project_model::is_project_input_file_name);
            if path.extension().is_none() && !named_like_a_file {
                Some((canonical, ChangeKind::SubtreeRemoved))
            } else {
                Some((canonical, ChangeKind::MaybeRemoved))
            }
        }
        Err(_) => None,
    }
}
