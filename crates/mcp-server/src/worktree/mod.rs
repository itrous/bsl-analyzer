//! Saved extension views attached to one disk owner. A view has a private
//! catalog, Salsa storage, index and connection lifetime. It owns no disk cache.

mod files;
pub(crate) mod graph;
mod pool;
pub(crate) mod schema;
#[cfg(test)]
mod tests;
mod worker;

use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{sync_channel, SyncSender},
        Arc, Mutex, Weak,
    },
};

use bsl_search::worktree::WorktreeSearchIndex;
use project_model::WorktreeProject;

use crate::{
    diagnostics_state::{lock_recover, DiagnosticsState},
    SharedState, WorkspaceHandle,
};

pub use files::permits_buffer_replay;
use files::permits_document;
pub(crate) use files::SessionFiles;
pub use pool::{Pool, Ticket};

/// Retry a read when the saved generation changes or is not accessible yet.
pub const LOADING: &str = "worktree_loading";

pub(crate) struct SessionIndex {
    pub(crate) session_id: u64,
    pub(crate) generation: u64,
    pub(crate) topology: u64,
    pub(crate) files: SessionFiles,
    pub(crate) graph: graph::SessionGraph,
    pub(crate) search: Arc<WorktreeSearchIndex>,
    pub(crate) shared_search_db: Option<PathBuf>,
    _charge: pool::Reservation,
    vectors: Mutex<Option<pool::Reservation>>,
    embedding: AtomicBool,
}

#[derive(Default)]
struct Publication {
    base: u64,
    generation: u64,
    sequence: u64,
    index: Option<Arc<SessionIndex>>,
    failed: Option<String>,
}

// Overflow coalesces into one rescan. The limit bounds notifications while
// the owner is cold, never the number of sources that can be admitted.
#[derive(Default)]
struct Pending {
    paths: Vec<PathBuf>,
    bytes: usize,
    full: bool,
}

impl Pending {
    fn push(&mut self, path: PathBuf) {
        if self.full {
            return;
        }
        self.bytes = self.bytes.saturating_add(path.as_os_str().len() + size_of::<PathBuf>());
        if path.as_os_str().is_empty() || self.bytes > 1 << 20 {
            self.full = true;
            self.paths.clear();
        } else {
            self.paths.push(path);
        }
    }
}

const LOST_BINDING: &str = "worktree binding lost; reconnect";

/// Canonical no-ops share all ordinary data, including the owner's tool
/// contract. The declared spelling is still a condition of this connection.
pub(crate) struct Alias(Mutex<Option<Ticket>>);

impl Alias {
    pub(crate) fn validate(&self) -> Result<(), String> {
        let mut ticket = lock_recover(&self.0);
        if ticket.as_ref().is_some_and(|ticket| ticket.opener.validate_binding().is_ok()) {
            return Ok(());
        }
        *ticket = None;
        Err(LOST_BINDING.to_owned())
    }
}

struct Control {
    owner: WorkspaceHandle,
    owners: crate::state::OwnerStop,
    view: Arc<WorktreeProject>,
    opener: Weak<dyn base_db::DiskFileOpener>,
    pool: Pool,
    published: Mutex<Publication>,
    pending: Mutex<Pending>,
    events: SyncSender<()>,
    sequence: AtomicU64,
    closed: AtomicBool,
}

impl Control {
    fn send(&self, path: PathBuf) {
        let mut pending = lock_recover(&self.pending);
        self.sequence.fetch_add(1, Ordering::AcqRel);
        pending.push(path);
        let _ = self.events.try_send(());
    }

    fn take_pending(&self) -> (u64, Pending) {
        let mut pending = lock_recover(&self.pending);
        (self.sequence.load(Ordering::Acquire), std::mem::take(&mut *pending))
    }

    fn rescan(&self) {
        self.send(PathBuf::new());
    }

    // Never lock the resident while rejecting a read. Its mutex can already
    // be held by the caller. The writer drops the resident after waking.
    fn reject(&self, message: String) {
        let mut published = lock_recover(&self.published);
        published.failed.get_or_insert(message);
        published.index = None;
        self.closed.store(true, Ordering::Release);
        let _ = self.events.try_send(());
    }

    fn opener(&self) -> io::Result<Arc<dyn base_db::DiskFileOpener>> {
        self.opener.upgrade().ok_or_else(|| io::Error::other(LOST_BINDING))
    }

    fn validate_binding(&self) -> Result<(), String> {
        if self.opener().and_then(|opener| opener.validate_binding()).is_err() {
            self.reject(LOST_BINDING.to_owned());
            return Err(LOST_BINDING.to_owned());
        }
        Ok(())
    }

    fn stopped(&self) -> bool {
        self.closed.load(Ordering::Acquire) || self.owners.is_stopped()
    }

    fn base_generation(&self) -> Option<u64> {
        if self.owner.disk_gate().is_frozen() {
            return None;
        }
        self.owner.try_ready_generation()
    }

    fn matches_session(&self, published: &Publication) -> bool {
        !self.stopped() && self.sequence.load(Ordering::Acquire) == published.sequence
    }

    fn current(&self, published: &Publication) -> bool {
        self.matches_session(published)
            && !self.owner.disk_gate().is_frozen()
            && self.owner.try_ready_generation() == Some(published.base)
    }
}

/// The connection, never its publishing thread, owns the lifetime of the view.
pub(crate) struct View {
    control: Arc<Control>,
    disk: DiagnosticsState,
}

impl Drop for View {
    fn drop(&mut self) {
        self.control.closed.store(true, Ordering::Release);
        self.control.send(PathBuf::new());
    }
}

/// Memory reserved for a private editor storage or document copy. A retained
/// analysis snapshot holds the reservation for as long as it still needs it.
pub struct EditorReservation(pool::Reservation);

impl EditorReservation {
    /// Reserve the new total before growing the editor state.
    pub fn resize(&mut self, bytes: usize) -> io::Result<()> {
        self.0.resize(bytes)
    }
}

/// Limits expensive editor seeds together with worktree disk builds.
pub struct EditorSeedPermit {
    _permit: pool::Permit,
}

impl View {
    pub(crate) fn acquire_editor_seed(
        &self,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<EditorSeedPermit> {
        let permit = self.control.pool.acquire(|| self.control.stopped() || cancelled())?;
        Ok(EditorSeedPermit { _permit: permit })
    }

    pub(crate) fn fail_editor_capacity(&self) {
        self.control.reject(pool::EXHAUSTED.to_owned());
    }

    pub(crate) fn reserve_editor(&self, bytes: usize) -> io::Result<EditorReservation> {
        self.control.pool.reserve(bytes).map(EditorReservation)
    }

    // The resident can be busy with an older request. Its asynchronous
    // disposal must not delay the terminal error observed by new readers.
    pub(crate) fn failure(&self) -> Option<String> {
        lock_recover(&self.control.published).failed.clone()
    }

    pub(crate) fn validate_read(&self) -> Result<(), String> {
        let control = &self.control;
        if let Some(message) = self.failure() {
            return Err(message);
        }
        control.validate_binding()?;
        let published = lock_recover(&control.published);
        if let Some(message) = &published.failed {
            return Err(message.clone());
        }
        if published.generation > 0 && !control.current(&published) {
            return Err(LOADING.to_owned());
        }
        Ok(())
    }

    pub(crate) fn project(&self) -> &project_model::Project {
        &self.control.view.project
    }

    pub(crate) fn syntax_gate(&self) -> ide_host_core::WorkspaceDiskGate {
        self.control.owner.disk_gate()
    }

    pub(crate) fn read_syntax(&self, path: &Path) -> io::Result<Option<String>> {
        use std::io::Read;
        if !permits_document(&self.control.view, path)? {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let reader = self.control.opener()?;
        let Some(mut file) = reader.open_unless_paused(path)? else {
            return Ok(None);
        };
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        reader.validate_binding()?;
        Ok(Some(text))
    }

    pub(crate) fn client_path(&self, path: &Path) -> PathBuf {
        files::client_path(&self.control.view, path)
    }

    pub(crate) fn permits_document(&self, path: &Path) -> Result<bool, String> {
        permits_document(&self.control.view, path).map_err(|error| error.to_string())
    }

    pub(crate) fn refresh(
        &self,
        path: &Path,
    ) -> crate::WorkspaceRead<ide_host_core::WorkspaceSnapshot> {
        use crate::WorkspaceRead;
        if let Err(message) = self.validate_read() {
            return if message == LOADING {
                let path = self.client_path(path);
                if self.permits_document(&path).unwrap_or(false) {
                    self.notify(&path);
                }
                WorkspaceRead::Busy
            } else {
                WorkspaceRead::Failed(message)
            };
        }
        let Ok(snapshot) = self.disk.workspace_snapshot() else {
            let path = self.client_path(path);
            if self.permits_document(&path).unwrap_or(false) {
                self.notify(&path);
            }
            return WorkspaceRead::Loading;
        };
        let Some(opener) = snapshot.disk_file_opener() else { return WorkspaceRead::Busy };
        let path = self.client_path(path);
        let path = path.as_path();
        let canonical = crate::change_hub::resolve_as_far_as_it_goes(path);
        if let Some(file) = snapshot.files.iter().find(|f| f.path == canonical) {
            let mut paused = false;
            let current =
                base_db::read_disk_revision_with(|| match opener.open_unless_paused(path)? {
                    Some(file) => Ok(file),
                    None => {
                        paused = true;
                        Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "source paused"))
                    }
                });
            if paused {
                // Record the path for the background worker so a missed watcher event
                // (e.g. via a hard link) still reconciles as soon as the pause ends.
                self.notify(path);
                return WorkspaceRead::Busy;
            }
            let probe_protected = || -> Option<bool> {
                match opener.open_unless_paused(path) {
                    Ok(Some(mut f)) => {
                        let mut h = [0u8; 8];
                        Some(
                            std::io::Read::read_exact(&mut f, &mut h).is_ok()
                                && bsl_metadata::source_layout::is_protected_module_bytes(&h),
                        )
                    }
                    Ok(None) => None,
                    Err(_) => Some(false),
                }
            };
            let unchanged = match (&current, file.state) {
                (Ok((actual, _)), ide_host_core::DiskFileState::Readable { revision }) => {
                    *actual == revision
                }
                (Err(error), ide_host_core::DiskFileState::Unreadable) => {
                    error.kind() != std::io::ErrorKind::NotFound
                        && !(error.kind() == std::io::ErrorKind::InvalidData
                            && probe_protected() != Some(false))
                }
                (Err(error), ide_host_core::DiskFileState::ProtectedBinary) => {
                    error.kind() == std::io::ErrorKind::InvalidData
                        && probe_protected() == Some(true)
                }
                _ => false,
            };
            if !unchanged {
                self.notify(path);
                return WorkspaceRead::Busy;
            }
        } else if path.is_file() && self.permits_document(path).unwrap_or(false) {
            self.notify(path);
            return WorkspaceRead::Busy;
        }
        WorkspaceRead::Ready(snapshot)
    }

    /// Re-read a hole only when its disk classification changed. An unchanged
    /// unreadable file must not invalidate the answer this request is about to render.
    pub(crate) fn retry_unread(&self, path: &Path) -> bool {
        let Ok(snapshot) = self.disk.workspace_snapshot() else { return false };
        let Some(opener) = snapshot.disk_file_opener() else { return false };
        let path = self.client_path(path);
        let canonical = crate::change_hub::resolve_as_far_as_it_goes(&path);
        let Some(file) = snapshot.files.iter().find(|file| file.path == canonical) else {
            return false;
        };
        if !matches!(
            file.state,
            ide_host_core::DiskFileState::Unreadable
                | ide_host_core::DiskFileState::ProtectedBinary
        ) {
            return false;
        }
        let mut paused = false;
        let read = base_db::read_disk_revision_with(|| match opener.open_unless_paused(&path)? {
            Some(file) => Ok(file),
            None => {
                paused = true;
                Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "source paused"))
            }
        });
        if paused {
            return false;
        }
        let was_protected = matches!(file.state, ide_host_core::DiskFileState::ProtectedBinary);
        match read {
            Ok(_) => self.notify(&path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => self.notify(&path),
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                let protected_now = match opener.open_unless_paused(&path) {
                    Ok(Some(mut f)) => {
                        let mut h = [0u8; 8];
                        std::io::Read::read_exact(&mut f, &mut h).is_ok()
                            && bsl_metadata::source_layout::is_protected_module_bytes(&h)
                    }
                    Ok(None) => return false,
                    Err(_) => false,
                };
                if protected_now != was_protected {
                    self.notify(&path)
                } else {
                    false
                }
            }
            Err(_) => was_protected && self.notify(&path),
        }
    }

    pub(crate) fn notify(&self, path: &Path) -> bool {
        let path = self.client_path(path);
        for root in &self.control.view.replacements {
            if let Some(suffix) = root.relative_path(&path) {
                self.control.send(root.canonical.join(suffix));
                return true;
            }
            if root.covers_original(&path) {
                return false;
            }
        }
        self.control.owner.notify_changed_path_nonblocking(&path)
    }

    pub(crate) fn rescan(&self) {
        self.control.rescan();
    }
}

impl SharedState {
    /// A disk-only adapter. Activation of the shared graph, search or provider
    /// stays with MCP, including when LSP is the first adapter on a cold broker.
    pub fn worktree_handle(&self, ticket: Ticket) -> WorkspaceHandle {
        WorkspaceHandle::new(self.start_worktree(ticket, false))
    }

    pub(crate) fn start_worktree(&self, ticket: Ticket, mcp: bool) -> DiagnosticsState {
        if ticket.view.replacements.is_empty() {
            let mut disk = self.diagnostics().clone();
            disk.worktree_alias = Some(Arc::new(Alias(Mutex::new(Some(ticket)))));
            return disk;
        }
        let project = &ticket.view.project;
        let mut disk = DiagnosticsState::for_workspace(project.root.clone())
            .with_project(project.clone())
            .with_excluded(ticket.cache.exclusions(&project.root));
        disk.catalog = ticket.catalog.clone();
        disk.take_worktree_backend();
        let (events, rx) = sync_channel(1);
        let control = Arc::new(Control {
            owner: self.workspace_handle(),
            owners: self.worktree_owners(),
            view: ticket.view.clone(),
            opener: Arc::downgrade(&ticket.opener),
            pool: ticket.storage.pool.clone(),
            published: Mutex::default(),
            sequence: AtomicU64::new(0),
            pending: Mutex::default(),
            closed: AtomicBool::new(false),
            events,
        });
        let view = Arc::new(View { control: control.clone(), disk: disk.clone() });
        let target = disk.clone();
        let owner = self.clone();
        let live = control.owners.enter();
        let result = std::thread::Builder::new().name("bsl-worktree".into()).spawn(move || {
            let _live = live;
            let mut ticket = ticket;
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                worker::run(&control, &target, &mut ticket, owner, mcp, rx)
            }))
            .unwrap_or_else(|_| Err(io::Error::other("worktree worker stopped; reconnect")));
            if let Err(error) = result {
                control.reject(failure_message(error));
            }
            let failure = lock_recover(&control.published).failed.clone();
            if let Some(message) = failure {
                target.fail_worktree(message);
            }
            // Drop table, source handles and pending paths before returning
            // the reservation, even when the failed client remains connected.
            target.catalog.retire_worktree();
            *lock_recover(&control.pending) = Pending::default();
        });
        if let Err(error) = result {
            let message = failure_message(error);
            view.control.reject(message.clone());
            disk.fail_worktree(message);
            disk.catalog.retire_worktree();
        }
        disk.worktree = Some(view);
        disk
    }

    pub(crate) fn worktree_index(&self) -> Result<Option<Arc<SessionIndex>>, String> {
        let Some(view) = &self.diagnostics().worktree else { return Ok(None) };
        view.validate_read()?;
        let published = lock_recover(&view.control.published);
        if !view.control.current(&published) {
            return Err(LOADING.to_owned());
        }
        published.index.clone().map(Some).ok_or_else(|| LOADING.to_owned())
    }
}

fn failure_message(error: io::Error) -> String {
    if error.kind() == io::ErrorKind::OutOfMemory {
        pool::EXHAUSTED.to_owned()
    } else {
        format!("worktree unavailable; reconnect: {error}")
    }
}

/// Pin the publication before dispatch. A generation may expire while a slow
/// request is waiting for its CPU or transport slot.
pub(crate) enum RequestView {
    Alias(Arc<Alias>),
    Saved { view: Arc<View>, index: Option<Arc<SessionIndex>>, tool: String, graph_status: bool },
}

pub(crate) fn refusal(message: String) -> rmcp::ErrorData {
    let retry = message == LOADING;
    let code = if retry {
        LOADING
    } else if message == pool::EXHAUSTED {
        "worktree_resource_exhausted"
    } else {
        "worktree_unavailable"
    };
    rmcp::ErrorData::internal_error(message, Some(serde_json::json!({"code":code, "retry":retry})))
}

pub(crate) fn request_view(
    state: &SharedState,
    request: &rmcp::model::CallToolRequestParams,
) -> Result<Option<RequestView>, rmcp::ErrorData> {
    if let Some(alias) = &state.diagnostics().worktree_alias {
        alias.validate().map_err(refusal)?;
        return Ok(Some(RequestView::Alias(alias.clone())));
    }
    let Some(view) = &state.diagnostics().worktree else { return Ok(None) };
    let tool = request.name.as_ref();
    let args = request.arguments.as_ref();
    let string = |key| args.and_then(|m| m.get(key)).and_then(serde_json::Value::as_str);
    let action = string("action").unwrap_or_default();
    match tool {
        "graph" if action == "schema" => return Ok(None),
        "query" if action == "validate" => {}
        "search" if !matches!(action, "search_code" | "status") => return Ok(None),
        "metadata"
            if string("mode") == Some("infobase")
                || (string("mode") != Some("source") && string("connection").is_some()) =>
        {
            return Ok(None)
        }
        "metadata" | "diagnostics" | "outline" | "graph" | "symbol_info" | "references"
        | "search" => {}
        _ => return Ok(None),
    }
    let graph_status = tool == "graph" && action == "status";
    if let Err(message) = view.validate_read() {
        if !graph_status || message != LOADING {
            return Err(refusal(message));
        }
    }
    let index = lock_recover(&view.control.published).index.clone();
    if index.is_none() && tool == "search" && action == "status" {
        return Err(refusal(LOADING.to_owned()));
    }
    Ok(Some(RequestView::Saved { view: view.clone(), index, tool: tool.to_owned(), graph_status }))
}

impl RequestView {
    pub(crate) fn finish(
        self,
        mut response: Result<rmcp::model::CallToolResponse, rmcp::ErrorData>,
    ) -> Result<rmcp::model::CallToolResponse, rmcp::ErrorData> {
        let (view, index, tool, graph_status) = match self {
            Self::Alias(alias) => {
                alias.validate().map_err(refusal)?;
                return response;
            }
            Self::Saved { view, index, tool, graph_status } => (view, index, tool, graph_status),
        };
        let validation = view.validate_read().and_then(|_| {
            let p = lock_recover(&view.control.published);
            let current = match (&index, &p.index) {
                (Some(old), Some(new)) => {
                    view.control.current(&p)
                        && old.session_id == new.session_id
                        && Arc::ptr_eq(old, new)
                }
                (None, None) => true,
                // Syntax-only outline never consults a semantic publication.
                (None, Some(_)) => tool == "outline",
                _ => false,
            };
            current.then_some(()).ok_or_else(|| LOADING.to_owned())
        });
        if let Err(message) = validation {
            if graph_status && message == LOADING && response.is_ok() {
                return Ok(graph::loading_status().into());
            }
            return Err(refusal(message));
        }
        if let Ok(rmcp::model::CallToolResponse::Complete(result)) = &mut response {
            schema::stamp(&tool, result);
        }
        response
    }
}
