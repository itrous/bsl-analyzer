//! Background-built semantic call graph for the workspace MCP profile.
//!
//! The whole-config call graph is built into an on-disk SQLite store (the
//! in-memory graph does not fit in RAM on large configs) and served read-only from
//! there. The build runs off-thread in RAM-bounded batches: tools observe
//! [`GraphStatus`] and degrade gracefully while it indexes.
//!
//! Freshness is **pull-on-request**: each `graph` call cheaply checks whether the
//! workspace drifted on disk since the snapshot it served and, on drift, kicks an
//! async reload while still serving the current (stale) snapshot. The agent-facing
//! freshness token is a monotonic *generation*, recorded in the built file's `meta`
//! so a served response's revision always describes the exact build it serves.

pub(crate) mod build;
pub(crate) mod byte_budget;
pub(crate) mod content_hash;
mod debt;
pub(crate) mod input;
pub(crate) mod mdo_files;
pub(crate) mod scan;
mod snapshot;
#[cfg(test)]
pub(crate) use snapshot::{BackgroundSnapshotFailure, SNAPSHOT_POOL_CAP};
#[cfg(test)]
mod portable_workspace_graph_tests;
mod state;
#[cfg(test)]
pub(crate) mod test_support;
mod types;
pub(crate) mod universe;
pub(crate) mod watcher;

#[cfg(test)]
pub(crate) use input::db_for_files;
#[allow(
    unused_imports,
    reason = "the stable graph facade preserves crate::graph helper paths while leaf consumers import directly"
)]
pub(crate) use input::{build_source_root, db_for_files_lazy, ProjectSnapshot, GRAPH_SOURCE_ROOT};
#[allow(
    unused_imports,
    reason = "the stable graph facade preserves crate::graph scan paths while leaf consumers import directly"
)]
pub(crate) use scan::{classify_changes, FileStat, WorkspaceDiff};
#[allow(
    unused_imports,
    reason = "the stable graph facade preserves crate::graph snapshot paths while implementation stays private"
)]
pub(crate) use snapshot::{
    BackgroundSnapshotError, GraphReadError, GraphSnapshot, GraphStore, OptionalGraphSnapshot,
    PooledGraphDb, BACKGROUND_READ_WAIT,
};
pub(crate) use state::{GraphState, OwedContextMarks};
#[allow(
    unused_imports,
    reason = "the stable graph facade preserves crate::graph lifecycle paths"
)]
pub(crate) use types::{
    Freshness, FusedStartup, GraphPublishOutcome, GraphPublishSignal, GraphStatus,
    GraphStatusReport, SUPERSEDED_GRAPH_ERROR,
};

impl GraphState {
    /// In-memory lifecycle facts without consulting the disk lease.
    fn local_facts(&self) -> debt::Facts {
        let terminal = self.lease_is_terminal();
        let (status, reload) = {
            let inner = self.inner.lock().unwrap_or_else(|poison| poison.into_inner());
            (inner.status.clone(), inner.published.as_ref().map(|p| p.reload.clone()))
        };
        debt::Facts {
            ready: matches!(status, GraphStatus::Ready { .. }),
            failed: matches!(status, GraphStatus::Failed(_)),
            idle: matches!(status, GraphStatus::Idle),
            in_flight: matches!(status, GraphStatus::Loading)
                || matches!(reload, Some(state::ReloadState::Running)),
            owns: !terminal,
            terminal,
            stopping: self.stop.is_stopped(),
        }
    }

    /// Why a graph with no usable snapshot is not building right now: ownership was lost,
    /// the cache directory is refused or held by another live server, or the last build/reload
    /// failed with no automatic build scheduled. Purely in-memory — never asks the disk lease.
    pub(crate) fn non_building_failure(&self) -> Option<String> {
        if self.superseded_latched() {
            return Some(SUPERSEDED_GRAPH_ERROR.to_owned());
        }
        if let Some(reason) = self.ownership_refusal() {
            return Some(reason);
        }
        if self.has_scheduled_build() {
            return None;
        }
        match self.status() {
            GraphStatus::Failed(error) => Some(error),
            _ => self.store.unusable_reason(),
        }
    }

    /// Whether the scheduler already has a build running or owed (retry, forced reload,
    /// marks, fresh change, or a held-ownership recheck) without consulting the disk lease.
    fn has_scheduled_build(&self) -> bool {
        let facts = self.local_facts();
        if facts.terminal || facts.stopping {
            return false;
        }
        if facts.in_flight {
            return true;
        }
        let now = self.now();
        let debt = self.debt.lock().unwrap_or_else(|poison| poison.into_inner());
        let standing = debt.standing(now, facts);
        debt::is_live(standing.failed)
            || debt::is_live(standing.forced)
            || debt::is_live(standing.marks)
            || debt::is_live(standing.change)
            || debt.held_until(now).is_some()
    }
}
