//! The session worker is the sole writer. It publishes only a completed
//! backend, including the path table used by every resident tool.

use std::{collections::HashMap, time::Instant};

use ide_host_core::{DiskFileState, WorkspaceBackend, WorkspaceSnapshot};

use super::{lifecycle::lock_inner, resident::HoleOrigin, DiagnosticsState, DiagnosticsStatus};

/// Snapshot and journal are read under one resident lock. A journal gap
/// already returns a snapshot, so no second copy is needed in that case.
pub(crate) struct BasePublication {
    pub(crate) snapshot: WorkspaceSnapshot,
    pub(crate) changes: Option<Vec<ide_host_core::PublishedChange>>,
    pub(crate) holes: Vec<String>,
    pub(crate) project: project_model::Project,
}

impl DiagnosticsState {
    /// Checking a cached result on an async request must never queue behind
    /// a base file analysis. Contention is a reason to retry that request.
    pub(crate) fn try_ready_generation(&self) -> Option<u64> {
        let inner = self.inner.try_lock()?;
        matches!(inner.status, DiagnosticsStatus::Ready { .. }).then_some(inner.generation)
    }

    pub(crate) fn worktree_reconcile_interval(&self) -> std::time::Duration {
        self.reconcile_interval
    }

    pub(crate) fn try_invalid_configuration(&self) -> Option<(u64, String)> {
        let inner = self.inner.try_lock()?;
        inner.invalid_configuration.clone()
    }

    pub(crate) fn worktree_generation(&self) -> std::io::Result<Option<u64>> {
        if self.disk_gate.recovery_required() {
            return Err(std::io::Error::other(super::DISK_RECOVERY_REQUIRED));
        }
        let Some(inner) = self.inner.try_lock() else { return Ok(None) };
        match &inner.status {
            DiagnosticsStatus::Ready { .. } if inner.invalid_configuration.is_none() => {
                Ok(Some(inner.generation))
            }
            DiagnosticsStatus::Failed(error) => Err(std::io::Error::other(error.clone())),
            DiagnosticsStatus::Disabled => Err(std::io::Error::other("disk owner disabled")),
            _ => Ok(None),
        }
    }

    pub(crate) fn try_worktree_publication(&self, since: u64) -> Option<BasePublication> {
        use ide_host_core::CatchUp;
        let inner = self.inner.try_lock()?;
        if inner.invalid_configuration.is_some()
            || !matches!(inner.status, DiagnosticsStatus::Ready { .. })
        {
            return None;
        }
        let resident = inner.resident.as_ref()?;
        let (snapshot, changes) = match resident.db.changes_since(since) {
            CatchUp::Current => (resident.db.snapshot(), Some(Vec::new())),
            CatchUp::Changes(deltas) => (resident.db.snapshot(), Some(deltas)),
            CatchUp::Reseed(snapshot) => (*snapshot, None),
        };
        Some(BasePublication {
            snapshot,
            changes,
            holes: resident.holes.keys().cloned().collect(),
            project: resident.project().clone(),
        })
    }

    pub(crate) fn take_worktree_backend(&self) -> Option<WorkspaceBackend> {
        let mut inner = lock_inner(&self.inner);
        inner.status = DiagnosticsStatus::Loading;
        inner.loading_since = Some(Instant::now());
        inner.resident.take().map(|resident| resident.db)
    }

    pub(crate) fn publish_worktree(
        &self,
        db: WorkspaceBackend,
        snapshot: &WorkspaceSnapshot,
        roots: bsl_search::WorkspaceRoots,
        project: project_model::Project,
        shared_holes: Vec<String>,
    ) {
        let mut by_path = HashMap::new();
        let mut holes = HashMap::new();
        for file in &snapshot.files {
            if file.root_id != base_db::BSL_SOURCE_ROOT {
                continue;
            }
            // The snapshot already contains absolute walked paths. Re-resolving every
            // owner's path here would repeat the workspace traversal on each edit.
            let key = file.path.to_string_lossy().into_owned();
            match file.state {
                DiskFileState::Readable { .. } => {
                    by_path.insert(key, file.file_id);
                }
                DiskFileState::Unreadable | DiskFileState::ProtectedBinary => {
                    holes.insert(key, HoleOrigin::Admitted);
                }
                DiskFileState::Deleted => {}
            }
        }
        for path in shared_holes {
            holes.entry(path).or_insert(HoleOrigin::Admitted);
        }
        let resident = Self::resident_from_backend(project, roots, None, db, by_path, holes);
        let mut inner = lock_inner(&self.inner);
        inner.generation = snapshot.generation;
        inner.topology = crate::graph::scan::topology_u64(&snapshot.configs);
        inner.status = DiagnosticsStatus::Ready { files: resident.file_count() };
        inner.resident = Some(resident);
        inner.loading_since = None;
    }

    pub(crate) fn fail_worktree(&self, error: String) {
        let mut inner = lock_inner(&self.inner);
        inner.resident = None;
        inner.loading_since = None;
        inner.status = DiagnosticsStatus::Failed(error);
        crate::workspace_handle::notify_generation(self, inner.generation);
    }

    /// Drive the same drain-on-read as a base MCP call even for an LSP-only owner.
    pub(crate) fn sync_worktree_owner(&self) {
        self.poll_drift();
    }
}
