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
    /// Why a graph with no usable snapshot is not building right now: ownership was lost,
    /// the cache directory is refused or held by another live server, or the last build
    /// failed with no automatic retry scheduled. Retrying failures and pending replacements
    /// return `None` so callers keep reporting an active build.
    pub(crate) fn non_building_failure(&self) -> Option<String> {
        if self.superseded_latched() {
            return Some(SUPERSEDED_GRAPH_ERROR.to_owned());
        }
        if let Some(reason) = self.ownership_refusal() {
            return Some(reason);
        }
        match self.status() {
            GraphStatus::Failed(error) if !debt::is_live(self.debt_standing(self.now()).failed) => {
                Some(error)
            }
            _ => None,
        }
    }
}
