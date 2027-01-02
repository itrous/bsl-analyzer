use std::{
    cell::RefCell,
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        OnceLock,
    },
};

use crossbeam_channel::{bounded, TrySendError};
use paths::{AbsPath, AbsPathBuf, Utf8PathBuf};
use rustc_hash::{FxHashMap, FxHashSet};
use stdx::read_gate::{self, Wait};
use vfs::loader;
use walkdir::WalkDir;

use crate::watch_arm::symlink_might_be_cyclic;
use crate::{EventPathAction, NotifyActor};

/// Env override for the directory-scan reader pool size (see [`reader_count`]).
const READERS_ENV: &str = "BSL_VFS_READERS";

/// Bound on paths queued to the reader pool. A path is a cheap `AbsPathBuf`; a
/// generous queue keeps readers fed past short walk stalls without unbounded
/// memory. The loader drains a result whenever this fills (backpressure).
const READER_PATHS_BOUND: usize = 512;

/// Bound on read results buffered back from the pool. Each is `(path, bytes)`;
/// at ~57 KB average that caps in-flight read memory at ~15 MB plus outliers,
/// on top of the single 64 MB chunk buffer the loader accumulates.
const READER_RESULTS_BOUND: usize = 256;

/// Number of reader threads for a directory scan: `available_parallelism`
/// clamped to `[2, 8]`, overridable via `BSL_VFS_READERS`. These are dedicated
/// `std`/`stdx` threads, never the global rayon pool — a pool thread parked on
/// the bounded loader channel is a work-stealing deadlock window (see the
/// comment in `NotifyActor::run`).
fn reader_count() -> usize {
    static CACHED: OnceLock<usize> = OnceLock::new();
    *CACHED.get_or_init(|| {
        if let Ok(raw) = std::env::var(READERS_ENV) {
            match raw.parse::<usize>() {
                Ok(parsed) => {
                    let clamped = parsed.clamp(1, 32);
                    tracing::info!(readers = clamped, raw = %raw, "Resolved BSL_VFS_READERS");
                    return clamped;
                }
                Err(_) => tracing::warn!(
                    raw = %raw,
                    "BSL_VFS_READERS is not a valid usize; falling back to default",
                ),
            }
        }
        std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).clamp(2, 8)
    })
}

impl NotifyActor {
    #[allow(clippy::too_many_arguments, reason = "the loader's channels and flags are independent")]
    pub(crate) fn load_entry(
        mut watch: impl FnMut(&Path),
        entry: loader::Entry,
        do_watch: bool,
        send_message: impl Fn(AbsPathBuf),
        on_file_loaded: impl Fn(),
        send_loaded: impl Fn(Vec<(AbsPathBuf, Option<Vec<u8>>)>),
        chunk_threshold: usize,
        send_watch_only: impl Fn(Vec<AbsPathBuf>),
        watch_chunk_paths: usize,
        shutdown: &AtomicBool,
    ) {
        let mut loaded_buf: Vec<(AbsPathBuf, Option<Vec<u8>>)> = Vec::new();
        let mut loaded_bytes: usize = 0;
        let mut watch_only_buf: Vec<AbsPathBuf> = Vec::new();

        let mut push_loaded = |file: AbsPathBuf, contents: Option<Vec<u8>>| {
            loaded_bytes += contents.as_ref().map(|c| c.len()).unwrap_or(0);
            loaded_buf.push((file, contents));
            if loaded_bytes >= chunk_threshold {
                send_loaded(std::mem::take(&mut loaded_buf));
                loaded_bytes = 0;
            }
        };

        let mut push_watch_only = |file: AbsPathBuf| {
            watch_only_buf.push(file);
            if watch_only_buf.len() >= watch_chunk_paths {
                send_watch_only(std::mem::take(&mut watch_only_buf));
            }
        };

        match entry {
            loader::Entry::Files(files) => {
                for file in files {
                    if shutdown.load(Ordering::Relaxed) {
                        return;
                    }
                    if do_watch {
                        watch(file.as_ref());
                    }
                    let Some(contents) = read_scan(file.as_path(), shutdown) else { return };
                    on_file_loaded();
                    push_loaded(file, contents);
                }
            }
            loader::Entry::WatchOnlyFiles(files) => {
                for file in files {
                    if shutdown.load(Ordering::Relaxed) {
                        return;
                    }
                    if do_watch {
                        watch(file.as_ref());
                    }
                    on_file_loaded();
                    push_watch_only(file);
                }
            }
            loader::Entry::WatchOnlyDirs(dirs) => {
                for dir in dirs {
                    if shutdown.load(Ordering::Relaxed) {
                        return;
                    }
                    if do_watch {
                        watch(dir.as_ref());
                    }
                }
            }
            loader::Entry::Directories(dirs) => {
                // A scan-owned pool of dedicated reader threads turns the
                // sequential per-file `read` into parallel I/O. The walk stays on
                // this loader thread (it warms dentries and the mixed
                // walk+read pipeline is walk-bound); only the `read` syscalls fan
                // out. The pool is created here and joined before this arm
                // returns, so readers never outlive their scan — a repeat
                // `Message::Config` (processed only after this returns) and a
                // shutdown both leave no stragglers.
                let readers = reader_count();
                let (paths_tx, paths_rx) = bounded::<AbsPathBuf>(READER_PATHS_BOUND);
                let (results_tx, results_rx) =
                    bounded::<(AbsPathBuf, Gated<Option<Vec<u8>>>)>(READER_RESULTS_BOUND);
                let mut handles = Vec::with_capacity(readers);
                for i in 0..readers {
                    let paths_rx = paths_rx.clone();
                    let results_tx = results_tx.clone();
                    let handle = stdx::thread::Builder::new(
                        stdx::thread::ThreadIntent::Worker,
                        format!("VfsReader{i}"),
                    )
                    .spawn(move || {
                        // Read until the loader drops `paths_tx` (scan done) or the
                        // results channel disconnects (loader gone). No other
                        // side effects: the reader never touches the loader
                        // channel, only this private results channel.
                        while let Ok(path) = paths_rx.recv() {
                            // Never waits: a reader parked on a pause could not be joined when
                            // the loader shuts down. A refused file comes back as `Deferred`
                            // and the loader, which does see shutdown, waits for it.
                            let contents = read_or_defer(path.as_path());
                            if results_tx.send((path, contents)).is_err() {
                                break;
                            }
                        }
                    })
                    .expect("failed to spawn vfs reader thread");
                    handles.push(handle);
                }
                // The loader keeps only the producing end of `paths` and the
                // consuming end of `results`; dropping the others lets the
                // channels disconnect once the readers exit, terminating the
                // drain loop below.
                drop(paths_rx);
                drop(results_tx);

                let mut submitted: usize = 0;
                let mut delivered: usize = 0;
                let mut held_back: Vec<AbsPathBuf> = Vec::new();

                'walk: for root in &dirs.include {
                    if shutdown.load(Ordering::Relaxed) {
                        break 'walk;
                    }
                    if dirs.is_hard_excluded(root) {
                        continue;
                    }
                    if do_watch {
                        watch(root.as_ref());
                    }

                    send_message(root.clone());
                    let mut resolved = stdx::path_exclusion::ResolvedDirs::default();
                    let walkdir =
                        WalkDir::new(root).follow_links(true).into_iter().filter_entry(|entry| {
                            if shutdown.load(Ordering::Relaxed) {
                                return false;
                            }
                            let path = entry.path();
                            if !entry.file_type().is_dir() {
                                // A file symlink may point into an exclusion.
                                if entry.path_is_symlink() {
                                    return !dirs.hard_exclude.prunes_walked_dir(
                                        path,
                                        true,
                                        &mut resolved,
                                    );
                                }
                                return !dirs
                                    .hard_exclude
                                    .excludes_walked_file(path, &mut resolved);
                            }

                            if entry.path_is_symlink() && symlink_might_be_cyclic(path) {
                                return false;
                            }

                            dirs.exclude.iter().all(|it| it != path)
                                && (root == path || dirs.include.iter().all(|it| it != path))
                                && !dirs.hard_exclude.prunes_walked_dir(
                                    path,
                                    entry.path_is_symlink(),
                                    &mut resolved,
                                )
                        });

                    let files = walkdir.filter_map(|it| it.ok()).filter_map(|entry| {
                        let depth = entry.depth();
                        let is_dir = entry.file_type().is_dir();
                        let is_file = entry.file_type().is_file();
                        let abs_path = AbsPathBuf::try_from(
                            Utf8PathBuf::from_path_buf(entry.into_path()).ok()?,
                        )
                        .ok()?;
                        if depth < 2 && is_dir {
                            send_message(abs_path.clone());
                        }
                        if !is_file {
                            return None;
                        }
                        let ext = abs_path.extension().unwrap_or_default();
                        if dirs.extensions.iter().any(|it| it.eq_ignore_ascii_case(ext)) {
                            return Some((abs_path, loader::LoadMode::LoadContent));
                        }
                        for rule in &dirs.rules {
                            if rule.extensions.iter().any(|it| it.eq_ignore_ascii_case(ext)) {
                                return Some((abs_path, rule.load_mode));
                            }
                        }
                        None
                    });

                    for (file, mode) in files {
                        if shutdown.load(Ordering::Relaxed) {
                            break 'walk;
                        }
                        match mode {
                            loader::LoadMode::LoadContent => {
                                // Hand the path to the pool. On a full queue, the
                                // loader (not a reader) drains one finished read —
                                // this is the only place `push_loaded` runs, so
                                // the blocking loader-channel send always stays on
                                // this thread, and the in-flight memory is bounded.
                                let mut file = file;
                                loop {
                                    match paths_tx.try_send(file) {
                                        Ok(()) => {
                                            submitted += 1;
                                            break;
                                        }
                                        Err(TrySendError::Full(f)) => {
                                            match results_rx.recv() {
                                                Ok((path, contents)) => {
                                                    delivered += 1;
                                                    match contents {
                                                        Gated::Done(contents) => {
                                                            on_file_loaded();
                                                            push_loaded(path, contents);
                                                        }
                                                        Gated::Deferred => held_back.push(path),
                                                    }
                                                }
                                                // Readers vanished — abandon the
                                                // scan; the drain below joins them.
                                                Err(_) => break 'walk,
                                            }
                                            file = f;
                                        }
                                        Err(TrySendError::Disconnected(_)) => break 'walk,
                                    }
                                }
                            }
                            loader::LoadMode::WatchOnly => {
                                on_file_loaded();
                                push_watch_only(file);
                            }
                        }
                    }
                }

                // Stop submitting and drain every in-flight read. Draining to
                // disconnect (not to a submitted==delivered count) keeps a reader
                // blocked on a full results channel from hanging the join on an
                // aborted scan; once `paths_tx` is dropped the readers finish the
                // queue, emit their last results, and exit.
                drop(paths_tx);
                while let Ok((path, contents)) = results_rx.recv() {
                    delivered += 1;
                    match contents {
                        Gated::Done(contents) => {
                            on_file_loaded();
                            push_loaded(path, contents);
                        }
                        Gated::Deferred => held_back.push(path),
                    }
                }
                debug_assert_eq!(submitted, delivered, "every queued read must be delivered once");
                for handle in handles {
                    let () = handle.join();
                }
                // What a pause held back is read once its root opens, so the scan still
                // delivers every file before it reports itself finished.
                for path in held_back {
                    let Some(contents) = read_scan(path.as_path(), shutdown) else { break };
                    on_file_loaded();
                    push_loaded(path, contents);
                }
            }
        }

        let aborted = shutdown.load(Ordering::Relaxed);
        if !loaded_buf.is_empty() && !aborted {
            send_loaded(loaded_buf);
        }
        if !watch_only_buf.is_empty() && !aborted {
            send_watch_only(watch_only_buf);
        }
    }

    /// Decide what a single changed path should produce, tolerating removals.
    /// Existing paths are routed by their on-disk type; a path that no longer
    /// exists (a removal) is classified by path alone — a watched content file
    /// becomes a [`EventPathAction::Delete`] (so the consumer tombstones it)
    /// rather than being dropped because `fs::metadata` failed.
    ///
    /// Known limitation: a *coalesced* directory removal (where a watch backend
    /// reports only the directory path, not each child) classifies as `Ignore` —
    /// the directory has no extension, so its descendants are not individually
    /// tombstoned. On inotify (Linux) each child file under a recursive watch
    /// emits its own removal event, which IS handled, so this only affects
    /// backends that collapse a subtree delete into one directory event.
    pub(crate) fn insert_dynamic_watch_only(&self, abs: AbsPathBuf) {
        if self.dynamic_watch_only_entries.borrow_mut().insert(abs.clone()) {
            insert_ci_parent_index(&mut self.dynamic_watch_only_ci_by_parent.borrow_mut(), &abs);
        }
    }

    pub(crate) fn arm_external_project_dir(
        &self,
        proj_dir: &Path,
        abs_proj: &AbsPathBuf,
        watch_only_files: &mut Vec<AbsPathBuf>,
    ) {
        self.dynamic_watch_only_dirs.borrow_mut().insert(abs_proj.clone());
        self.watch(proj_dir);
        self.arm_blocking_configuration_dir(proj_dir);
        self.arm_edt_external_collections_under(proj_dir, watch_only_files);
        let probe_direct_xmls = |dir: &Path, out: &mut Vec<AbsPathBuf>| {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let child = entry.path();
                    if bsl_conventions::has_extension(&child, bsl_conventions::XML_EXTENSION)
                        && child.is_file()
                        && !self.is_hard_excluded(&child)
                    {
                        if let Some(abs) = Utf8PathBuf::from_path_buf(child)
                            .ok()
                            .and_then(|p| AbsPathBuf::try_from(p).ok())
                        {
                            out.push(abs);
                        }
                    }
                }
            }
        };
        probe_direct_xmls(proj_dir, watch_only_files);
        if let Some(src_dir) =
            bsl_conventions::find_child_ci_in(&bsl_conventions::RealFs, proj_dir, "src")
                .filter(|p| p.is_dir() && !self.is_hard_excluded(p))
        {
            if let Some(abs_src) = Utf8PathBuf::from_path_buf(src_dir.clone())
                .ok()
                .and_then(|p| AbsPathBuf::try_from(p).ok())
            {
                self.dynamic_watch_only_dirs.borrow_mut().insert(abs_src);
            }
            self.watch(&src_dir);
            self.arm_blocking_configuration_dir(&src_dir);
            self.arm_edt_external_collections_under(&src_dir, watch_only_files);
            probe_direct_xmls(&src_dir, watch_only_files);
        }
    }

    fn arm_blocking_configuration_dir(&self, dir: &Path) {
        let Some(cfg_dir) = bsl_conventions::find_child_ci_in(
            &bsl_conventions::RealFs,
            dir,
            bsl_conventions::ConventionalName::Configuration.canonical(),
        )
        .filter(|p| p.is_dir() && !self.is_hard_excluded(p)) else {
            return;
        };
        if let Some(abs_cfg) = Utf8PathBuf::from_path_buf(cfg_dir.clone())
            .ok()
            .and_then(|p| AbsPathBuf::try_from(p).ok())
        {
            self.dynamic_watch_only_dirs.borrow_mut().insert(abs_cfg);
        }
        self.watch(&cfg_dir);
        let marker = bsl_conventions::find_child_ci_in(
            &bsl_conventions::RealFs,
            &cfg_dir,
            bsl_conventions::ConventionalName::ConfigurationMdo.canonical(),
        )
        .unwrap_or_else(|| {
            cfg_dir.join(bsl_conventions::ConventionalName::ConfigurationMdo.canonical())
        });
        if !self.is_hard_excluded(&marker) {
            if let Some(abs_marker) = Utf8PathBuf::from_path_buf(marker.clone())
                .ok()
                .and_then(|p| AbsPathBuf::try_from(p).ok())
            {
                self.insert_dynamic_watch_only(abs_marker);
                self.watch(&marker);
            }
        }
    }

    pub(crate) fn arm_edt_external_object_dir(
        &self,
        obj_dir: &Path,
        obj_name: &str,
        defer_path: &AbsPathBuf,
        watch_only_files: &mut Vec<AbsPathBuf>,
    ) {
        let names = bsl_conventions::DirTree::child_names(&bsl_conventions::RealFs, obj_dir);
        let marker = bsl_conventions::find_listed_child_stem_exact(
            obj_dir,
            names.iter().map(std::ffi::OsString::as_os_str),
            obj_name,
            bsl_conventions::MDO_EXTENSION,
        )
        .unwrap_or_else(|| obj_dir.join(format!("{obj_name}.{}", bsl_conventions::MDO_EXTENSION)));
        if self.is_hard_excluded(&marker) {
            return;
        }
        if read_gate::is_paused(&marker) {
            self.deferred_events.borrow_mut().insert(defer_path.clone());
            self.deferred_appeared.borrow_mut().insert(defer_path.clone());
            return;
        }
        if let Some(abs) = Utf8PathBuf::from_path_buf(marker.clone())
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

    pub(crate) fn arm_edt_external_collection_children(
        &self,
        col_dir: &Path,
        watch_only_files: &mut Vec<AbsPathBuf>,
    ) {
        let Ok(entries) = std::fs::read_dir(col_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let obj_dir = entry.path();
            if !obj_dir.is_dir() || self.is_hard_excluded(&obj_dir) {
                continue;
            }
            let Some(obj_name) = obj_dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(abs_obj) = Utf8PathBuf::from_path_buf(obj_dir.clone())
                .ok()
                .and_then(|p| AbsPathBuf::try_from(p).ok())
            else {
                continue;
            };
            self.arm_edt_external_object_dir(&obj_dir, obj_name, &abs_obj, watch_only_files);
        }
    }

    pub(crate) fn arm_edt_external_collections_under(
        &self,
        root_dir: &Path,
        watch_only_files: &mut Vec<AbsPathBuf>,
    ) {
        let Ok(entries) = std::fs::read_dir(root_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let col_dir = entry.path();
            if !col_dir.is_dir() || self.is_hard_excluded(&col_dir) {
                continue;
            }
            let Some(col_name) = col_dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if bsl_metadata::external_collection_kind(col_name).is_none() {
                continue;
            }
            if let Some(abs_col) = Utf8PathBuf::from_path_buf(col_dir.clone())
                .ok()
                .and_then(|p| AbsPathBuf::try_from(p).ok())
            {
                self.dynamic_watch_only_dirs.borrow_mut().insert(abs_col);
            }
            self.watch(&col_dir);
            self.arm_edt_external_collection_children(&col_dir, watch_only_files);
        }
    }

    pub(crate) fn rebuild_dynamic_ci_index(&self) {
        let mut idx = self.dynamic_watch_only_ci_by_parent.borrow_mut();
        idx.clear();
        for entry in self.dynamic_watch_only_entries.borrow().iter() {
            insert_ci_parent_index(&mut idx, entry);
        }
    }

    pub(crate) fn is_watched_only_file(&self, path: &AbsPathBuf) -> bool {
        if self.watched_only_file_entries.contains(path)
            || self.dynamic_watch_only_entries.borrow().contains(path)
        {
            return true;
        }
        // On case-sensitive filesystems, accept case variants of watched exact files
        // inside the same parent directory in O(1) with zero allocation on miss.
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return false;
        };
        let parent_path: &Path = parent.as_ref();
        if let Some(names) = self.watched_only_ci_by_parent.get(parent_path) {
            if names.iter().any(|n| n.eq_ignore_ascii_case(name)) {
                return true;
            }
        }
        self.dynamic_watch_only_ci_by_parent
            .borrow()
            .get(parent_path)
            .is_some_and(|names| names.iter().any(|n| n.eq_ignore_ascii_case(name)))
    }

    pub(crate) fn classify_event_path(&self, path: &AbsPathBuf) -> EventPathAction {
        if self.is_watched_only_file(path) {
            return EventPathAction::WatchOnly;
        }
        // Symlinks are followed here, as the initial scan follows them (`follow_links`):
        // a `.bsl` reached through a link is loaded at startup, so its later edits must
        // arrive too. Baseline files, the reason the type is inspected at all, are
        // answered by the exact-match check above and never reach this point.
        match fs::metadata(path).or_else(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                Err(error)
            } else {
                fs::symlink_metadata(path)
            }
        }) {
            Ok(meta) => {
                if meta.file_type().is_dir() {
                    // A directory the configuration does not take can still hold an include
                    // root of its own — a source root under a legacy exclude — which the
                    // load walks separately and which must not be lost when the tree
                    // around it appears.
                    if self.takes_dir(path) || !self.include_roots_below(path).is_empty() {
                        return EventPathAction::WatchDir;
                    }
                    return EventPathAction::Ignore;
                }
                if !meta.file_type().is_file() {
                    return EventPathAction::Ignore;
                }
                // A link created under a watched directory may lead into an exclusion.
                let is_link = fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink());
                if is_link && self.is_hard_excluded(path.as_ref()) {
                    return EventPathAction::Ignore;
                }
                match self.classify_watched_path(path) {
                    Some(loader::LoadMode::LoadContent) => EventPathAction::LoadContent,
                    Some(loader::LoadMode::WatchOnly) => EventPathAction::WatchOnly,
                    None => EventPathAction::Ignore,
                }
            }
            // Only an actual absence (`NotFound`) is a removal. A transient stat
            // error (permissions, interrupted, a momentary race) must NOT tombstone
            // an existing file, so anything else is ignored and left as-is.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                match self.classify_watched_path(path) {
                    Some(loader::LoadMode::LoadContent) => EventPathAction::Delete,
                    Some(loader::LoadMode::WatchOnly) => EventPathAction::WatchOnly,
                    // An extension-less path under a watched root that is gone is
                    // most likely a removed directory; hand it to the consumer to
                    // expand into its loaded descendants. (Removed unwatched FILES
                    // have an extension and are ignored — nothing tracks them.)
                    None if path.extension().is_none() && self.within_watched_root(path) => {
                        EventPathAction::DeleteSubtree
                    }
                    None => EventPathAction::Ignore,
                }
            }
            Err(_) => EventPathAction::Ignore,
        }
    }

    /// Whether `path` lies under one of the watched directory roots (used to
    /// recognize a removed directory, which has no extension to classify by).
    fn within_watched_root(&self, path: &AbsPathBuf) -> bool {
        self.watched_dir_entries.iter().any(|dir| dir.contains_dir(path))
    }

    pub(crate) fn classify_watched_path(&self, path: &AbsPathBuf) -> Option<loader::LoadMode> {
        if self.watched_file_entries.contains(path) {
            return Some(loader::LoadMode::LoadContent);
        }
        if self.is_watched_only_file(path) {
            return Some(loader::LoadMode::WatchOnly);
        }
        // A direct `.xml` appearing or disappearing inside a watched-only directory
        // (e.g. a competing `Old.xml` created directly under `epf/P` above normalized
        // `epf/P/src`) must be delivered as `WatchOnly` so topology checks run live.
        let plain: &Path = path.as_ref();
        if bsl_conventions::has_extension(plain, bsl_conventions::XML_EXTENSION)
            && !self.is_hard_excluded(plain)
            && plain.parent().is_some_and(|parent| {
                self.watched_only_dirs.iter().any(|d| d.as_path() == parent)
                    || self.dynamic_watch_only_dirs.borrow().iter().any(|d| d.as_path() == parent)
            })
        {
            return Some(loader::LoadMode::WatchOnly);
        }
        let mut found: Option<loader::LoadMode> = None;
        for dir in &self.watched_dir_entries {
            if let Some(m) = dir.classify_file(path) {
                match m {
                    loader::LoadMode::LoadContent => {
                        return Some(loader::LoadMode::LoadContent);
                    }
                    loader::LoadMode::WatchOnly => {
                        found.get_or_insert(loader::LoadMode::WatchOnly);
                    }
                }
            }
        }
        found
    }

    pub(crate) fn count_files_in_entry(entry: &loader::Entry, cancel: &AtomicBool) -> usize {
        match entry {
            loader::Entry::Files(files) | loader::Entry::WatchOnlyFiles(files) => files.len(),
            loader::Entry::WatchOnlyDirs(_) => 0,
            loader::Entry::Directories(dirs) => {
                let roots: Vec<&std::path::Path> =
                    dirs.include.iter().map(|p| p.as_path().as_ref()).collect();
                let excludes: Vec<&std::path::Path> =
                    dirs.exclude.iter().map(|p| p.as_path().as_ref()).collect();
                let mut extensions: Vec<&str> =
                    dirs.extensions.iter().map(|s| s.as_str()).collect();
                for rule in &dirs.rules {
                    for ext in &rule.extensions {
                        let s = ext.as_str();
                        if !extensions.contains(&s) {
                            extensions.push(s);
                        }
                    }
                }

                stdx::fs::parallel_count_cancellable(
                    &roots,
                    &stdx::fs::WalkConfig {
                        extensions: &extensions,
                        excludes: &excludes,
                        excluded: Some(&dirs.hard_exclude),
                        follow_links: true,
                    },
                    Some(cancel),
                )
            }
        }
    }
}

/// Probe `<dir>/DT-INF/PROJECT.PMF` case-insensitively without walking any other entry.
pub(crate) fn insert_ci_parent_index(
    index: &mut FxHashMap<PathBuf, Vec<String>>,
    file: &AbsPathBuf,
) {
    if let (Some(parent), Some(name)) = (file.parent(), file.file_name()) {
        let entry = index.entry(AsRef::<Path>::as_ref(parent).to_path_buf()).or_default();
        if !entry.iter().any(|existing| existing.eq_ignore_ascii_case(name)) {
            entry.push(name.to_owned());
        }
    }
}

pub(crate) fn is_external_container_dir_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("epf") || name.eq_ignore_ascii_case("erf")
}

pub(crate) fn is_priority_ext_dir_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("cfe") || stdx::case::eq_ignore_case(name, "Расширения")
}

pub(crate) fn is_priority_container_dir_name(name: &str) -> bool {
    is_priority_ext_dir_name(name) || is_external_container_dir_name(name)
}

pub(crate) fn probe_edt_project_manifest(dir: &Path) -> Option<PathBuf> {
    let dt_inf = bsl_conventions::find_child_ci_in(
        &bsl_conventions::RealFs,
        dir,
        bsl_conventions::ConventionalName::DtInf.canonical(),
    )?;
    if !dt_inf.is_dir() {
        return None;
    }
    let pmf = bsl_conventions::find_child_ci_in(
        &bsl_conventions::RealFs,
        &dt_inf,
        bsl_conventions::ConventionalName::ProjectPmf.canonical(),
    )?;
    pmf.is_file().then_some(pmf)
}

/// If `entry` lies beneath the newly appeared directory `plain` (matching either
/// exact prefix or an ASCII-case-insensitive component at `plain`'s depth, e.g.
/// `ext/SRC` matching `ext/src/Configuration/Configuration.mdo`), walk the remaining
/// suffix components case-insensitively on disk and return the resolved path.
pub(crate) fn resolve_entry_under_appeared_dir(entry: &Path, plain: &Path) -> Option<PathBuf> {
    let tail = if let Ok(rel) = entry.strip_prefix(plain) {
        rel.components().collect::<Vec<_>>()
    } else {
        let plain_parent = plain.parent()?;
        let plain_name = plain.file_name()?.to_str()?;
        let rel = entry.strip_prefix(plain_parent).ok()?;
        let mut comps = rel.components();
        let first = comps.next()?;
        if !first.as_os_str().to_str().is_some_and(|s| s.eq_ignore_ascii_case(plain_name)) {
            return None;
        }
        comps.collect::<Vec<_>>()
    };
    let mut current = plain.to_path_buf();
    for comp in tail {
        let name = comp.as_os_str();
        if current.is_dir() {
            if let Some(name_str) = name.to_str() {
                current =
                    bsl_conventions::find_child_ci_in(&bsl_conventions::RealFs, &current, name_str)
                        .unwrap_or_else(|| current.join(name));
            } else {
                current = current.join(name);
            }
        } else {
            current = current.join(name);
        }
    }
    Some(current)
}

/// What the one content read found.
enum Read {
    /// The content, absent for a file that cannot be read.
    Content(Option<Vec<u8>>),
    /// A pause began after the gate's cached answer was taken, and the file was given back
    /// before anything was read: the caller defers or waits, like for any paused path.
    Paused,
}

/// The only place a file's CONTENT is read from disk. Nothing else in this crate may call it:
/// go through [`read_or_defer`], [`read_blocking`] or [`read_scan`], so that every read honours
/// the pause gate (`stdx::read_gate`). It re-checks the pause right after the open, so a read that
/// starts after the signal never holds the file against the writer. A test keeps count of its
/// callers.
fn read_checked(path: &AbsPath) -> Read {
    let plain: &Path = path.as_ref();
    match read_gate::read_unless_paused(plain) {
        Ok(Some(bytes)) => Read::Content(Some(bytes)),
        Ok(None) => Read::Paused,
        Err(_) => Read::Content(None),
    }
}

/// The outcome of a read that the pause gate may refuse.
#[derive(Debug)]
pub(crate) enum Gated<T> {
    Done(T),
    /// The pause is in force for this path; nothing was read.
    Deferred,
}

/// Run `read` unless the pause gate covers `path`. `read` is a parameter so a test can prove
/// that a refused read never reaches the file system.
pub(crate) fn read_through_gate<T>(path: &AbsPath, read: impl FnOnce(&AbsPath) -> T) -> Gated<T> {
    let plain: &Path = path.as_ref();
    if read_gate::is_paused(plain) {
        Gated::Deferred
    } else {
        Gated::Done(read(path))
    }
}

/// For a reader that can record the path and come back to it.
pub(crate) fn read_or_defer(path: &AbsPath) -> Gated<Option<Vec<u8>>> {
    match read_through_gate(path, read_checked) {
        Gated::Done(Read::Content(content)) => Gated::Done(content),
        Gated::Done(Read::Paused) | Gated::Deferred => Gated::Deferred,
    }
}

/// For a reader that cannot defer: waits (bounded by the pause lease) until the path may be
/// read. `None` when `cancelled` fired first, as for an unreadable file.
pub(crate) fn read_blocking(path: &AbsPath, cancelled: &dyn Fn() -> bool) -> Option<Vec<u8>> {
    let plain: &Path = path.as_ref();
    loop {
        if read_gate::wait_until_open(plain, cancelled) == Wait::Cancelled {
            return None;
        }
        if let Read::Content(content) = read_checked(path) {
            return content;
        }
    }
}

/// [`read_blocking`] for a scan: `None` means the loader is shutting down, `Some` carries the
/// content (itself absent for an unreadable file).
fn read_scan(path: &AbsPath, shutdown: &AtomicBool) -> Option<Option<Vec<u8>>> {
    let cancelled = || shutdown.load(Ordering::Relaxed);
    let plain: &Path = path.as_ref();
    loop {
        if read_gate::wait_until_open(plain, &cancelled) == Wait::Cancelled {
            return None;
        }
        if let Read::Content(content) = read_checked(path) {
            return Some(content);
        }
    }
}

/// Remove and return the paths of `set` whose root is not paused any more.
pub(crate) fn abs_as_path(path: &AbsPath) -> &Path {
    <AbsPath as AsRef<Path>>::as_ref(path)
}

pub(crate) fn take_open(set: &RefCell<FxHashSet<AbsPathBuf>>) -> Vec<AbsPathBuf> {
    let mut set = set.borrow_mut();
    let open: Vec<AbsPathBuf> = set
        .iter()
        .filter(|path| {
            let plain: &Path = path.as_ref();
            !read_gate::is_paused(plain)
        })
        .cloned()
        .collect();
    for path in &open {
        set.remove(path);
    }
    open
}
