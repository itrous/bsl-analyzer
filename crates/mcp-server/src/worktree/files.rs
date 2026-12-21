//! Projection between the base index's addresses and the published saved view.

use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Arc,
};

use bsl_search::{FileKey, WorkspaceRoots};
use ide_host_core::{DiskFileState, WorkspaceSnapshot};
use project_model::{ExcludedPaths, WorktreeProject};

use super::pool::Reservation;

/// Revalidate the roots of a tab before replaying its editor-supplied text.
/// A user can open an excluded file as a detached buffer. Only the disk
/// checks below can admit its saved contents.
pub fn permits_buffer_replay(view: &WorktreeProject, path: &Path) -> io::Result<bool> {
    in_scope(view, path, &ExcludedPaths::default())
}

pub(super) fn permits_document(view: &WorktreeProject, path: &Path) -> io::Result<bool> {
    in_scope(view, path, view.project.source_exclusions())
}

/// Keep junctions in the requested spelling until both it and its target
/// have passed the session's ownership and exclusion checks.
pub(super) fn client_path(view: &WorktreeProject, path: &Path) -> PathBuf {
    let path = view.project.root.join(path);
    #[cfg(windows)]
    if let Some(long) = expand_short_names(&path) {
        return long;
    }
    path
}

#[cfg(windows)]
fn expand_short_names(path: &Path) -> Option<PathBuf> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Storage::FileSystem::GetLongPathNameW;

    // Windows TEMP often contains 8.3 names. A missing editor document
    // can itself contain a tilde, so try its existing parents as well.
    if !path.as_os_str().as_encoded_bytes().contains(&b'~') {
        return None;
    }
    let mut output = vec![0u16; 32768];
    for prefix in path
        .ancestors()
        .filter(|p| p.file_name().is_some_and(|s| s.as_encoded_bytes().contains(&b'~')))
    {
        let mut input: Vec<u16> = prefix.as_os_str().encode_wide().collect();
        if input.contains(&0) {
            return None;
        }
        input.push(0);
        // SAFETY: input is NUL terminated. The writable buffer has the given
        // capacity in UTF-16 units. Discard failed and incomplete results.
        let len =
            unsafe { GetLongPathNameW(input.as_ptr(), output.as_mut_ptr(), output.len() as u32) }
                as usize;
        if len == 0 || len >= output.len() {
            continue;
        }
        let mut long = PathBuf::from(std::ffi::OsString::from_wide(&output[..len]));
        long.extend(path.strip_prefix(prefix).ok()?.components());
        return Some(long);
    }
    None
}

// An address in the old extension is not a second alias for a replacement.
fn in_scope(view: &WorktreeProject, path: &Path, exclusions: &ExcludedPaths) -> io::Result<bool> {
    let path = client_path(view, path);
    for root in &view.replacements {
        if root.covers_original(&path) {
            return Ok(false);
        }
        if root.relative_path(&path).is_some() {
            return root.permits_path(&path, exclusions);
        }
    }
    let canonical = crate::change_hub::resolve_as_far_as_it_goes(&path);
    if exclusions.is_excluded_resolved(&path)
        || exclusions.is_excluded_resolved(&canonical)
        || view
            .replacements
            .iter()
            .any(|r| r.covers_original(&canonical) || r.relative_path(&canonical).is_some())
    {
        return Ok(false);
    }
    Ok(view.project.source_roots().iter().any(|root| {
        let resolved = crate::change_hub::resolve_as_far_as_it_goes(root);
        within(&canonical, &resolved) && (within(&path, root) || within(&path, &resolved))
    }))
}

fn within(path: &Path, root: &Path) -> bool {
    #[cfg(windows)]
    let (path, root) = (
        &stdx::path_exclusion::simplify_verbatim(path.to_owned()),
        &stdx::path_exclusion::simplify_verbatim(root.to_owned()),
    );
    stdx::path_exclusion::strip_within(path, root).is_some()
}

/// Only session differences retain text. Other modules are read through a
/// bounded candidate lookup and checked against both disk and index revisions.
pub(crate) struct SessionFiles {
    pub(crate) shared: WorkspaceRoots,
    pub(crate) roots: WorkspaceRoots,
    pub(crate) modules: HashMap<FileKey, Arc<str>>,
    pub(crate) metadata: HashSet<FileKey>,
    revisions: HashMap<PathBuf, u64>,
    view: Arc<WorktreeProject>,
    opener: Arc<dyn base_db::DiskFileOpener>,
    unreadable: usize,
}

impl SessionFiles {
    pub(super) fn build(
        view: Arc<WorktreeProject>,
        base: &WorkspaceSnapshot,
        current: &WorkspaceSnapshot,
        shared: WorkspaceRoots,
        roots: WorkspaceRoots,
        charge: &mut Reservation,
        cancelled: &impl Fn() -> bool,
    ) -> io::Result<Self> {
        let opener = current
            .disk_file_opener()
            .ok_or_else(|| io::Error::other("missing worktree disk reader"))?;
        let mut files = Self {
            shared,
            roots,
            view,
            opener,
            unreadable: 0,
            modules: HashMap::new(),
            metadata: HashSet::new(),
            revisions: HashMap::new(),
        };
        let old: HashMap<_, _> = base
            .files
            .iter()
            .filter(|f| f.root_id == base_db::BSL_SOURCE_ROOT)
            .map(|f| (f.path.as_path(), f.state))
            .collect();
        let old_metadata: HashMap<_, _> = base
            .files
            .iter()
            .filter(|f| f.root_id == base_db::METADATA_SOURCE_ROOT)
            .map(|f| (f.path.as_path(), f.state))
            .collect();
        for file in &current.files {
            if cancelled() {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "session closed"));
            }
            if file.root_id == base_db::METADATA_SOURCE_ROOT {
                let Some((i, relative)) = files
                    .view
                    .replacements
                    .iter()
                    .enumerate()
                    .find_map(|(i, root)| root.relative_path(&file.path).map(|rel| (i, rel)))
                else {
                    continue;
                };
                let original = files.view.replacements[i].original_canonical.join(relative);
                if old_metadata.get(original.as_path()) != Some(&file.state) {
                    if let Some(key) = files.roots.root_of(&file.path, &file.path) {
                        if !files.metadata.insert(key) {
                            return Err(io::Error::other(
                                "worktree metadata paths collide in the search address space",
                            ));
                        }
                    }
                }
                continue;
            }
            if file.root_id != base_db::BSL_SOURCE_ROOT {
                continue;
            }
            let DiskFileState::Readable { revision } = file.state else {
                files.unreadable += usize::from(file.state == DiskFileState::Unreadable);
                continue;
            };
            files.revisions.insert(file.path.clone(), revision);
            let Some((i, rel)) = files
                .view
                .replacements
                .iter()
                .enumerate()
                .find_map(|(i, r)| r.relative_path(&file.path).map(|p| (i, p)))
            else {
                continue;
            };
            let root = &files.view.replacements[i];
            let original = root.original_canonical.join(&rel);
            if old.get(original.as_path()) == Some(&file.state) {
                continue;
            }
            let Some(key) = files.roots.root_of(&file.path, &file.path) else {
                return Err(io::Error::other("worktree source has no registered search root"));
            };
            // This entry was readable when the database took its snapshot.
            // If it is gone or unreadable now, let the disk batch classify it.
            // Losing the root itself is terminal, even during a file race.
            let raced = |error| match files.opener.validate_binding() {
                Ok(()) => io::Error::new(io::ErrorKind::Interrupted, error),
                Err(binding) => binding,
            };
            let input = files.opener.open(&file.path).map_err(raced)?;
            let size = input.metadata().map_err(raced)?.len();
            let len = usize::try_from(size).unwrap_or(usize::MAX);
            // Parsing, graph construction, chunking and temporary copies precede
            // the more exact charge available after construction.
            charge
                .grow(charge.bytes.saturating_add(len.saturating_mul(32)).saturating_add(4096))?;
            let text = read_version(input, revision, size).map_err(raced)?;
            if files.modules.contains_key(&key) {
                return Err(io::Error::other(
                    "worktree source paths collide in the search address space",
                ));
            }
            files.modules.insert(key, text);
        }
        Ok(files)
    }

    fn project_shared(&self, key: &FileKey) -> Option<(FileKey, PathBuf)> {
        let original = self.shared.resolve_walked(key)?;
        let mut path = original.clone();
        for root in &self.view.replacements {
            if let Some(rel) =
                stdx::path_exclusion::strip_within(&original, &root.original_canonical)
            {
                path = root.canonical.join(rel);
                break;
            }
        }
        let mapped = self.roots.root_of(&path, &path)?;
        if self.modules.contains_key(&mapped) || !self.revisions.contains_key(&path) {
            return None;
        }
        Some((mapped, path))
    }

    fn read_current(&self, path: &Path) -> io::Result<Arc<str>> {
        let revision =
            self.revisions.get(path).ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        let Some(input) = self.opener.open_unless_paused(path)? else {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "source files are paused"));
        };
        let len = input.metadata()?.len();
        read_version(input, *revision, len)
    }

    pub(super) fn saved_input_matches(&self, key: &FileKey) -> bool {
        let Some(path) = self.roots.resolve_walked(key) else { return false };
        let Some(text) = self.modules.get(key) else { return false };
        base_db::read_disk_revision_with(|| self.opener.open(&path)).is_ok_and(|(revision, len)| {
            len == text.len() && self.revisions.get(&path) == Some(&revision)
        })
    }

    pub(crate) fn add_unreadable(&mut self, count: usize) {
        self.unreadable = self.unreadable.saturating_add(count);
    }

    pub(crate) fn unread_files(&self) -> usize {
        self.unreadable
    }

    pub(crate) fn file_count(&self) -> usize {
        self.revisions.len() + self.unread_files()
    }

    pub(crate) fn session_only(&self) -> bool {
        self.modules.len() == self.file_count()
    }

    pub(crate) fn shared_source(&self, key: &FileKey) -> Option<(FileKey, Arc<str>)> {
        let (mapped, path) = self.project_shared(key)?;
        self.read_current(&path).ok().map(|text| (mapped, text))
    }

    pub(crate) fn shared_match(&self, key: &FileKey, hash: &[u8]) -> Option<FileKey> {
        let (mapped, text) = self.shared_source(key)?;
        (blake3::hash(text.as_bytes()).as_bytes() == hash).then_some(mapped)
    }

    pub(crate) fn read_shared(
        &self,
        key: &FileKey,
        hash: &[u8],
    ) -> io::Result<Option<(FileKey, Arc<str>)>> {
        let Some((mapped, path)) = self.project_shared(key) else { return Ok(None) };
        let text = self.read_current(&path)?;
        Ok((blake3::hash(text.as_bytes()).as_bytes() == hash).then_some((mapped, text)))
    }

    pub(super) fn estimated_bytes(&self) -> usize {
        let entries = self
            .revisions
            .keys()
            .fold(0usize, |n, path| n.saturating_add(96).saturating_add(path.as_os_str().len()));
        self.modules
            .values()
            .fold(entries, |n, text| n.saturating_add(text.len()).saturating_add(256))
            + self.metadata.iter().map(|key| 96usize.saturating_add(key.path.len())).sum::<usize>()
    }
}

fn read_version(file: File, revision: u64, len: u64) -> io::Result<Arc<str>> {
    let mut text = String::new();
    file.take(len.saturating_add(1)).read_to_string(&mut text)?;
    if text.len() as u64 != len || base_db::content_revision(&text) != revision {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "worktree source changed during read",
        ));
    }
    Ok(text.into())
}
