use std::path::{Path, PathBuf};
use std::sync::Arc;

use base_db::{DiagnosticsConfigInput, SourceDatabase};
use crossbeam_channel::Sender;
use ide::Analysis;
use lsp_server::Message;
use lsp_types::Url;
use project_model::Project;
use rustc_hash::FxHashMap;
use vfs::{FileId, Vfs};

use crate::call_hierarchy_index_state::CallHierarchyIndexState;
use crate::global_state::{CallHierarchyWaitPolicy, Task};
use crate::lsp::to_proto::ClientTags;
use crate::lsp::PositionEncoding;
use crate::mem_docs::FrozenMemDocs;

#[derive(Debug, Clone, Default)]
pub struct FrozenFilePaths {
    forward: Arc<FxHashMap<PathBuf, FileId>>,
    reverse: Arc<FxHashMap<FileId, PathBuf>>,
    open_uris: Arc<FxHashMap<Url, FileId>>,
    open_urls: Arc<FxHashMap<FileId, Url>>,
    open_doc_uris: Arc<FxHashMap<FileId, Url>>,
    /// The project's exclusions, carried only so a lookup that misses can tell its two
    /// causes apart: a path the user took out of the project, and a path that is simply
    /// not there.
    source_exclusions: Arc<project_model::ExcludedPaths>,
}

impl FrozenFilePaths {
    /// Paths of every file the database holds, BSL and metadata XML alike: answers
    /// place metadata objects in their XML, so a snapshot without the metadata root
    /// cannot locate them.
    pub fn freeze_database(db: &ide::RootDatabaseImpl) -> Self {
        let mut forward = FxHashMap::default();
        let mut reverse = FxHashMap::default();
        for id in [base_db::BSL_SOURCE_ROOT, base_db::METADATA_SOURCE_ROOT] {
            let Some(input) = db.try_source_root_input(id) else { continue };
            let root = input.root(db);
            for file_id in root.file_set().iter() {
                let Some(path) = root.file_set().path_for_file(&file_id) else { continue };
                let path = path.as_path().to_path_buf();
                forward.insert(path.clone(), file_id);
                reverse.insert(file_id, path);
            }
        }
        Self { forward: Arc::new(forward), reverse: Arc::new(reverse), ..Self::default() }
    }

    pub fn freeze(vfs: &Vfs) -> Self {
        let n = vfs.num_file_ids();
        let mut forward: FxHashMap<PathBuf, FileId> = FxHashMap::default();
        let mut reverse: FxHashMap<FileId, PathBuf> = FxHashMap::default();
        for i in 0..n {
            let file_id = FileId(i);
            if !vfs.exists(file_id) {
                continue;
            }
            let path = vfs.file_path(file_id).as_path().to_path_buf();
            forward.insert(path.clone(), file_id);
            reverse.insert(file_id, path);
        }
        Self { forward: Arc::new(forward), reverse: Arc::new(reverse), ..Self::default() }
    }

    /// Include closed `BSL_SOURCE_ROOT` entries registered directly in Salsa without VFS
    /// text (e.g. `ProtectedBinary` / `Unreadable` modules) so pull `workspace/diagnostic`
    /// can emit empty reports that clear stale client diagnostics on standalone servers.
    pub fn with_unread_database_bsl(mut self, db: &ide::RootDatabaseImpl) -> Self {
        let Some(input) = db.try_source_root_input(base_db::BSL_SOURCE_ROOT) else {
            return self;
        };
        let root = input.root(db);
        let mut extras: Vec<(FileId, PathBuf)> = Vec::new();
        for file_id in root.file_set().iter() {
            if self.reverse.contains_key(&file_id) || !db.file_is_unread(file_id) {
                continue;
            }
            if let Some(path) = root.file_set().path_for_file(&file_id) {
                extras.push((file_id, path.as_path().to_path_buf()));
            }
        }
        if !extras.is_empty() {
            let forward = Arc::make_mut(&mut self.forward);
            let reverse = Arc::make_mut(&mut self.reverse);
            for (file_id, path) in extras {
                forward.entry(path.clone()).or_insert(file_id);
                reverse.insert(file_id, path);
            }
        }
        self
    }

    /// Adds the exact URI spellings of open documents without changing their canonical paths.
    pub fn with_open_uri_ids(mut self, bindings: impl IntoIterator<Item = (Url, FileId)>) -> Self {
        let mut open_uris = FxHashMap::default();
        let mut open_urls: FxHashMap<FileId, Option<Url>> = FxHashMap::default();
        for (uri, file_id) in bindings {
            open_uris.insert(uri.clone(), file_id);
            match open_urls.entry(file_id) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(Some(uri));
                }
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    entry.insert(None);
                }
            }
        }
        self.open_uris = Arc::new(open_uris);
        self.open_urls = Arc::new(
            open_urls
                .into_iter()
                .filter_map(|(file_id, uri)| uri.map(|uri| (file_id, uri)))
                .collect(),
        );
        self
    }

    /// Indexes open editor buffers by their resolved `FileId` so handlers can tell whether
    /// a target file is open even when its `didOpen` URI differs in spelling (for example,
    /// percent-encoding in standalone mode) from `Url::from_file_path`.
    pub fn with_open_mem_docs(mut self, mem_docs: &FrozenMemDocs) -> Self {
        let mut open_doc_uris = FxHashMap::default();
        for (uri, _) in mem_docs.iter() {
            if let Ok(file_id) = self.file_id_for_url(uri) {
                open_doc_uris.entry(file_id).or_insert_with(|| uri.clone());
            }
        }
        self.open_doc_uris = Arc::new(open_doc_uris);
        self
    }

    pub(crate) fn open_doc_uri(&self, file_id: FileId) -> Option<&Url> {
        self.open_doc_uris.get(&file_id)
    }

    /// Records the exclusions the server already holds for the current project, so a
    /// miss on an excluded path names the reason instead of reading as an absent file.
    /// Shared rather than re-derived: re-spelling them resolves every source root.
    pub fn with_source_exclusions(mut self, exclusions: Arc<project_model::ExcludedPaths>) -> Self {
        self.source_exclusions = exclusions;
        self
    }

    pub fn file_id_for_url(&self, url: &Url) -> anyhow::Result<FileId> {
        let path = url.to_file_path().map_err(|_| anyhow::anyhow!("Invalid file URL: {}", url))?;
        if !project_model::is_bsl_source_path(&path) {
            return Err(anyhow::anyhow!("File is not BSL, request unsupported: {}", url));
        }
        self.open_uris
            .get(url)
            .or_else(|| self.forward.get(&path))
            .or_else(|| self.forward.get(&crate::workspace::canonicalize_shared_path(&path)))
            .copied()
            .ok_or_else(|| {
                if self.source_exclusions.is_excluded_resolved(&path) {
                    crate::excluded_document::excluded_from_project(url)
                } else {
                    anyhow::anyhow!("File not in frozen VFS snapshot: {}", url)
                }
            })
    }

    pub fn url_for_file_id(&self, file_id: FileId) -> anyhow::Result<Url> {
        if let Some(url) = self.open_urls.get(&file_id) {
            return Ok(url.clone());
        }
        let path = self
            .reverse
            .get(&file_id)
            .ok_or_else(|| anyhow::anyhow!("FileId {} not in frozen VFS snapshot", file_id.0))?;
        Url::from_file_path(path)
            .map_err(|_| anyhow::anyhow!("Failed to convert path to URL: {:?}", path))
    }

    pub fn path_for_file_id(&self, file_id: FileId) -> Option<&Path> {
        self.reverse.get(&file_id).map(PathBuf::as_path)
    }

    pub fn len(&self) -> usize {
        self.reverse.len()
    }

    pub fn is_empty(&self) -> bool {
        self.reverse.is_empty()
    }

    /// All files in the frozen snapshot as `(FileId, path)` pairs. Used by the
    /// `workspace/diagnostic` sweep to enumerate its in-scope file set.
    pub fn iter(&self) -> impl Iterator<Item = (FileId, &std::path::Path)> {
        self.reverse.iter().map(|(&file_id, path)| (file_id, path.as_path()))
    }
}

pub struct LatencyRequestContext {
    pub analysis: Analysis,
    pub disk_read: ide_host_core::WorkspaceDiskRead,
    pub workspace_root: Option<PathBuf>,
    pub project: Option<Project>,
    pub diagnostics_baseline: Arc<ide_host_core::diagnostics_baseline::DiagnosticsBaselineSnapshot>,
    pub diagnostics_config: DiagnosticsConfigInput,
    pub position_encoding: PositionEncoding,
    /// Whether the client advertised support for `Diagnostic.codeDescription`, so the
    /// standard behind a rule may be attached as a property rather than only as the
    /// message suffix every client can render.
    pub supports_code_description: bool,
    /// Tags the client is willing to receive in `Diagnostic.tags`
    /// (`publishDiagnostics.tagSupport`), negotiated at `initialize`; `None`-like
    /// `ClientTags::NONE` means the property is not published at all.
    pub supports_diagnostic_tags: ClientTags,
    /// Whether the client advertised support for `InsertTextMode::ADJUST_INDENTATION`,
    /// so the completion handler may ask it to indent snippet continuation lines
    /// to the cursor column.
    pub supports_insert_text_mode_adjust_indentation: bool,
    /// Whether the client honors versioned `WorkspaceEdit.documentChanges`, so the
    /// rename handler can attach open-document versions to its edits.
    pub supports_workspace_edit_document_changes: bool,
    /// The client's `rangeLimit` for folding ranges, if it named one; an
    /// over-long `textDocument/foldingRange` response is truncated to it.
    pub folding_range_limit: Option<u32>,
    pub task_sender: Sender<Task>,
    pub call_hierarchy_index: CallHierarchyIndexState,
    pub call_hierarchy_wait_policy: CallHierarchyWaitPolicy,
    /// Direct channel to the client, so a long-running handler (the `workspace/diagnostic`
    /// sweep) can stream `$/progress` notifications — partial results and work-done progress —
    /// while it runs, instead of only returning one final response.
    pub client_sender: Sender<Message>,
    pub mem_docs: FrozenMemDocs,
    pub file_paths: FrozenFilePaths,
    /// Open documents edited since their last save; under a vendor-diff scope
    /// they count as whole-file in scope (the disk diff no longer matches).
    pub scope_dirty_docs: std::collections::HashSet<Url>,
}

impl LatencyRequestContext {
    pub fn file_id_for_url(&self, url: &Url) -> anyhow::Result<FileId> {
        self.file_paths.file_id_for_url(url)
    }

    pub fn url_for_file_id(&self, file_id: FileId) -> anyhow::Result<Url> {
        self.file_paths.url_for_file_id(file_id)
    }

    /// Look up the open client buffer for `(file_id, uri)`, tolerating URI spelling
    /// differences between the client's `didOpen` URI and a reconstructed path URI.
    pub fn open_doc_for_file(
        &self,
        file_id: FileId,
        uri: &Url,
    ) -> Option<&crate::mem_docs::FrozenDocument> {
        self.mem_docs.get(uri).or_else(|| {
            self.file_paths.open_doc_uri(file_id).and_then(|open_uri| self.mem_docs.get(open_uri))
        })
    }

    /// Emit a `$/progress` notification carrying an arbitrary payload (a work-done progress
    /// value or a partial-result literal) under the given client-supplied token.
    pub fn send_progress(&self, token: &lsp_types::ProgressToken, value: serde_json::Value) {
        let params = serde_json::json!({ "token": token, "value": value });
        let notification = lsp_server::Notification::new("$/progress".to_string(), params);
        self.client_sender.send(notification.into()).ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vfs::VfsPath;

    #[test]
    fn frozen_file_paths_roundtrip() {
        let mut vfs = Vfs::new();
        let path = crate::test_uri::file_path("tmp/test.bsl");
        vfs.set_file_contents(VfsPath::new(path.clone()), Some(Arc::from("content")));
        let file_id = vfs.file_id(&VfsPath::new(path.clone())).unwrap();

        let frozen = FrozenFilePaths::freeze(&vfs);

        let url = Url::from_file_path(&path).unwrap();
        assert_eq!(frozen.file_id_for_url(&url).unwrap(), file_id);
        assert_eq!(frozen.url_for_file_id(file_id).unwrap(), url);
        assert_eq!(frozen.len(), 1);
    }

    #[test]
    fn frozen_file_paths_survive_later_mutation() {
        let mut vfs = Vfs::new();
        let path_a = crate::test_uri::file_path("tmp/a.bsl");
        vfs.set_file_contents(VfsPath::new(path_a.clone()), Some(Arc::from("a")));
        let frozen = FrozenFilePaths::freeze(&vfs);

        let path_b = crate::test_uri::file_path("tmp/b.bsl");
        vfs.set_file_contents(VfsPath::new(path_b.clone()), Some(Arc::from("b")));

        let url_b = Url::from_file_path(&path_b).unwrap();
        assert!(
            frozen.file_id_for_url(&url_b).is_err(),
            "frozen snapshot must not see later-added files"
        );
        assert_eq!(frozen.len(), 1);
    }

    #[test]
    fn frozen_file_paths_excludes_deleted() {
        let mut vfs = Vfs::new();
        let path = crate::test_uri::file_path("tmp/gone.bsl");
        vfs.set_file_contents(VfsPath::new(path.clone()), Some(Arc::from("x")));
        vfs.set_file_contents(VfsPath::new(path.clone()), None);

        let frozen = FrozenFilePaths::freeze(&vfs);
        assert!(frozen.is_empty());
    }

    #[test]
    fn shared_paths_include_disk_members_without_a_session_vfs_copy() {
        let mut db = ide::RootDatabaseImpl::new();
        let disk_path = crate::test_uri::file_path("tmp/closed.bsl");
        let open_path = crate::test_uri::file_path("tmp/open.bsl");
        let mut files = vfs::file_set::FileSet::new();
        files.insert(FileId(4), VfsPath::new(disk_path.clone()));
        files.insert(FileId(9), VfsPath::new(open_path.clone()));
        db.set_source_root(base_db::BSL_SOURCE_ROOT, base_db::SourceRoot::new_local(files));
        let frozen = FrozenFilePaths::freeze_database(&db);
        assert_eq!(frozen.len(), 2);
        let uri = Url::from_file_path(&disk_path).unwrap();
        assert_eq!(frozen.file_id_for_url(&uri).unwrap(), FileId(4));
        assert_eq!(frozen.url_for_file_id(FileId(4)).unwrap(), uri);
        db.set_source_root(
            base_db::BSL_SOURCE_ROOT,
            base_db::SourceRoot::new_local(Default::default()),
        );
        assert_eq!(frozen.file_id_for_url(&uri).unwrap(), FileId(4));
        assert!(FrozenFilePaths::freeze_database(&db).is_empty());
    }

    #[test]
    fn shared_admission_open_uri_alias_resolves_to_canonical_file_id_and_path() {
        let mut vfs = Vfs::new();
        let path = crate::test_uri::file_path("tmp/Canonical/Module.bsl");
        vfs.set_file_contents(VfsPath::new(path.clone()), Some(Arc::from("content")));
        let file_id = vfs.file_id(&VfsPath::new(path.clone())).unwrap();
        let alias_path = path.parent().unwrap().parent().unwrap().join("cANONICAL/mODULE.bSL");
        let alias_uri = Url::from_file_path(alias_path).unwrap();

        let frozen = FrozenFilePaths::freeze(&vfs);
        assert!(frozen.file_id_for_url(&alias_uri).is_err());
        let frozen = frozen.with_open_uri_ids([(alias_uri.clone(), file_id)]);
        assert_eq!(frozen.file_id_for_url(&alias_uri).unwrap(), file_id);
        assert_eq!(frozen.url_for_file_id(file_id).unwrap(), alias_uri);
        assert_eq!(frozen.path_for_file_id(file_id), Some(path.as_path()));

        let canonical_uri = Url::from_file_path(&path).unwrap();
        let ambiguous = frozen
            .with_open_uri_ids([(alias_uri.clone(), file_id), (canonical_uri.clone(), file_id)]);
        assert_eq!(ambiguous.file_id_for_url(&alias_uri).unwrap(), file_id);
        assert_eq!(ambiguous.url_for_file_id(file_id).unwrap(), canonical_uri);
        assert_eq!(ambiguous.path_for_file_id(file_id), Some(path.as_path()));
    }

    #[test]
    fn a_miss_names_the_exclusion_only_for_an_excluded_document() {
        let root = stdx::test_temp::tempdir().unwrap();
        let source = root.path().join("src");
        std::fs::create_dir_all(source.join("excluded")).unwrap();
        std::fs::write(
            root.path().join("bsl-analyzer.toml"),
            "[source]\nroot = \"src\"\nexclude = [\"src/excluded\"]\nexclude_globs = [\"**/Generated.bsl\"]\n",
        )
        .unwrap();
        let project = Project::new(root.path()).unwrap();
        let exclusions =
            Arc::new(project.source_exclusions().respelled_under(&project.source_roots()));
        let frozen = FrozenFilePaths::default().with_source_exclusions(exclusions);
        let url = |name: &str| Url::from_file_path(source.join(name)).unwrap();

        // One excluded by a directory, one by a pattern: both keys lead to the same text.
        for excluded in [url("excluded/Module.bsl"), url("Generated.bsl")] {
            assert_eq!(
                frozen.file_id_for_url(&excluded).unwrap_err().to_string(),
                crate::excluded_document::excluded_from_project(&excluded).to_string(),
            );
            // Without the exclusions the same document is an ordinary miss.
            assert_eq!(
                FrozenFilePaths::default().file_id_for_url(&excluded).unwrap_err().to_string(),
                format!("File not in frozen VFS snapshot: {excluded}"),
            );
        }
        let absent = url("Absent.bsl");
        assert_eq!(
            frozen.file_id_for_url(&absent).unwrap_err().to_string(),
            format!("File not in frozen VFS snapshot: {absent}"),
            "a document no exclusion covers keeps the old message byte for byte"
        );
    }
}
